//! Local live E2E tests for web providers (`chatgpt-web`, `claude-web`, `gemini-web`).
//!
//! These tests are marked `#[ignore]` so CI never hits external web providers, while
//! developers can run them locally in two modes:
//!
//! 1. **Zero-login anonymous E2E** (isolated temp Chrome profile, no credentials needed):
//!    ```sh
//!    cargo test --test web_e2e_live live_anonymous_web_provider_e2e -- --ignored --nocapture
//!    # Optional: VOLVOXCODE_E2E_PROVIDER=gemini-web (defaults to chatgpt-web,gemini-web)
//!    ```
//!
//! 2. **Signed-in profile full-cycle E2E** (discover -> stream -> attach -> restart/resume -> delete):
//!    ```sh
//!    VOLVOXCODE_E2E_PROVIDER=claude-web VOLVOXCODE_E2E_PORT=9224 \
//!      cargo test --test web_e2e_live live_profile_web_provider_full_cycle_e2e -- --ignored --nocapture
//!    # Or launch a managed Chrome from an existing profile directory:
//!    VOLVOXCODE_E2E_PROVIDER=chatgpt-web VOLVOXCODE_E2E_USER_DATA_DIR=/path/to/profile \
//!      cargo test --test web_e2e_live live_profile_web_provider_full_cycle_e2e -- --ignored --nocapture
//!    ```
//!
//! No personal data, account names, or emails are stored in this file.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use volvoxcode::account::probe_with_input_lock;
use volvoxcode::browser_host as browser;
use volvoxcode::domain::{
    Account, AccountBrowser, ErrorCode, ModelCatalogRecord, ProviderTransport, Result,
    ServiceError, Session, SessionMode, SessionRetention, SessionState, TurnRequest, TurnResult,
};
use volvoxcode::provider::registry::ProviderRegistry;
use volvoxcode::service::{Service, WebBackend};
use volvoxcode::store::Store;
use volvoxcode::tab_pool;

struct BrowserGuard {
    port: u16,
    close_host_on_drop: bool,
    cleanup_profile_dir: Option<PathBuf>,
    original_tabs: HashSet<String>,
}

impl Drop for BrowserGuard {
    fn drop(&mut self) {
        if self.close_host_on_drop {
            let _ = browser::close_browser_port(self.port);
            if let Some(dir) = &self.cleanup_profile_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            return;
        }
        if let Ok(targets) = browser::list_targets(self.port) {
            for t in targets {
                if !self.original_tabs.contains(&t.id) {
                    let _ = browser::close_tab(self.port, &t.id);
                }
            }
        }
    }
}

fn free_loopback_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").map_err(ServiceError::storage)?;
    Ok(listener.local_addr().map_err(ServiceError::storage)?.port())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

async fn run_turn(
    service: &Arc<Service>,
    store: &Store,
    request: TurnRequest,
    label: &str,
) -> Result<(String, TurnResult)> {
    let started = Instant::now();
    let budget = Duration::from_secs(120);
    let run_id = service.submit(request)?;
    let run = match tokio::time::timeout(budget, service.wait(&run_id)).await {
        Ok(res) => res?,
        Err(_) => {
            let _ = service.cancel(&run_id);
            let _ = tokio::time::timeout(Duration::from_secs(10), service.wait(&run_id)).await;
            return Err(ServiceError::new(
                ErrorCode::DeadlineExceeded,
                "e2e",
                format!("{label} timed out after {}s", budget.as_secs()),
            ));
        }
    };
    eprintln!(
        "E2E [{label}] state={} elapsed_ms={}",
        run.state,
        started.elapsed().as_millis()
    );
    if let Some(err) = run.error {
        return Err(err);
    }
    let _ = store;
    let deltas = service
        .events_by_kinds(&run_id, &["text_delta"])
        .unwrap_or_default();
    if deltas.is_empty() {
        return Err(ServiceError::invalid(format!(
            "{label} completed without any text_delta streaming events"
        )));
    }
    let result = run
        .result
        .ok_or_else(|| ServiceError::invalid(format!("{label} missing terminal result")))?;
    Ok((run_id, result))
}

fn build_request(
    account_id: &str,
    prompt: &str,
    session_id: Option<String>,
    mode: SessionMode,
) -> TurnRequest {
    let mut req = TurnRequest::text(prompt);
    req.account_id = account_id.into();
    req.session_id = session_id;
    req.mode = mode;
    req.retention = SessionRetention::Retain;
    req.timeout_secs = 120;
    req.model = std::env::var("VOLVOXCODE_E2E_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty());
    req.thinking = std::env::var("VOLVOXCODE_E2E_THINKING")
        .ok()
        .filter(|s| !s.trim().is_empty());
    req
}

fn verify_catalog(catalog: &ModelCatalogRecord, provider_id: &str) -> Result<()> {
    if catalog.models.is_empty() {
        return Err(ServiceError::invalid(format!(
            "{provider_id} discover_models returned empty models"
        )));
    }
    for m in &catalog.models {
        if m.label.trim().is_empty() {
            return Err(ServiceError::invalid(format!(
                "{provider_id} model '{}' has empty label",
                m.mode_id
            )));
        }
    }
    let tier = if catalog.signed_in == Some(true) {
        if catalog.models.len() > 1 {
            "signed_in_multi_model"
        } else if !catalog.thinking.is_empty() {
            "signed_in_toggle"
        } else {
            "signed_in_single"
        }
    } else {
        "anonymous"
    };
    eprintln!(
        "E2E [{provider_id}] catalog tier={tier} models={} thinking={}",
        catalog.models.len(),
        catalog.thinking.len()
    );
    Ok(())
}

async fn run_anonymous_provider(provider_id: &str) -> Result<()> {
    let store_dir = tempfile::tempdir().map_err(ServiceError::storage)?;
    let store = Store::open(store_dir.path())?;
    let port = free_loopback_port()?;
    let account_id = format!("e2e-anon-{}-{}", provider_id, std::process::id());
    let browser_cfg = AccountBrowser::managed(&account_id, port);
    let managed_profile_dir = browser_cfg.user_data_dir.clone();
    let mut account = Account {
        id: account_id.clone(),
        provider: provider_id.into(),
        state: "ready".into(),
        identity: None,
        label: None,
        browser: Some(browser_cfg),
        api_key_env: None,
        user_field: None,
        header_names: Vec::new(),
        credentials_configured: false,
    };
    store.put("local", "account", &account_id, &account)?;
    tab_pool::set_worker_tabs(Some(&store), 1);

    let _guard = BrowserGuard {
        port,
        close_host_on_drop: true,
        cleanup_profile_dir: Some(managed_profile_dir),
        original_tabs: HashSet::new(),
    };

    let registry = ProviderRegistry::with_builtins();
    let provider = registry
        .get(provider_id)
        .ok_or_else(|| ServiceError::invalid(format!("unknown provider: {provider_id}")))?;
    let catalog = probe_with_input_lock(&store, None, None, &mut account, provider.as_ref())?;
    verify_catalog(&catalog, provider_id)?;

    let service = Service::new(store.clone(), Arc::new(WebBackend::new(store.clone())))?;

    // Turn 1: basic prompt + streaming check
    let marker = format!(
        "E2E_ANON_{}_{}",
        provider_id.replace('-', "_"),
        std::process::id()
    );
    let (_, t1) = run_turn(
        &service,
        &store,
        build_request(
            &account_id,
            &format!("Remember the exact token {marker}. Reply with that token only."),
            None,
            SessionMode::Chat,
        ),
        &format!("{provider_id}:anon_turn1"),
    )
    .await?;
    if !t1.text.contains(&marker) {
        return Err(ServiceError::invalid(format!(
            "{provider_id} turn1 missing marker {marker}: {}",
            t1.text
        )));
    }

    // Turn 2: context follow-up check (anonymous tiers do not allow file uploads on all providers)
    let r2 = build_request(
        &account_id,
        "What exact token did I ask you to remember in the previous message? Reply with that token only.",
        Some(t1.session_id.clone()),
        SessionMode::Chat,
    );
    let (_, t2) = run_turn(
        &service,
        &store,
        r2,
        &format!("{provider_id}:anon_turn2_followup"),
    )
    .await?;
    if !t2.text.contains(&marker) {
        return Err(ServiceError::invalid(format!(
            "{provider_id} turn2 missing context marker {marker}: {}",
            t2.text
        )));
    }

    let _ = service.close_session(&t1.session_id).await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "launches temporary Chrome instances against allow_anonymous web providers"]
async fn live_anonymous_web_provider_e2e() {
    let providers: Vec<String> = match std::env::var("VOLVOXCODE_E2E_PROVIDER") {
        Ok(val) if !val.trim().is_empty() => val
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => vec!["chatgpt-web".into(), "gemini-web".into()],
    };
    for provider_id in providers {
        if let Err(err) = run_anonymous_provider(&provider_id).await {
            panic!("anonymous E2E failed for {provider_id}: {err:?}");
        }
        println!("PASS anonymous_web_e2e provider={provider_id}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "uses a local Chrome profile/CDP endpoint to test full lifecycle (refresh, stream, attach, resume, delete)"]
async fn live_profile_web_provider_full_cycle_e2e() {
    let provider_id = std::env::var("VOLVOXCODE_E2E_PROVIDER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .expect("set VOLVOXCODE_E2E_PROVIDER (e.g. chatgpt-web, claude-web, gemini-web)");

    let store_dir = tempfile::tempdir().expect("temp store");
    let store = Store::open(store_dir.path()).expect("open store");

    let (browser_cfg, guard, existing_tabs) =
        if let Ok(port_str) = std::env::var("VOLVOXCODE_E2E_PORT") {
            let port: u16 = port_str.parse().expect("VOLVOXCODE_E2E_PORT must be a u16");
            let meta = browser::inspect_running_cdp(port)
                .expect("no running Chrome CDP found on VOLVOXCODE_E2E_PORT");
            let existing = browser::list_targets(port).expect("list CDP targets");
            let original_tabs: HashSet<String> = existing.iter().map(|t| t.id.clone()).collect();
            (
                AccountBrowser::external(
                    port,
                    PathBuf::from(meta.user_data_dir),
                    Some(meta.profile_dir),
                ),
                BrowserGuard {
                    port,
                    close_host_on_drop: false,
                    cleanup_profile_dir: None,
                    original_tabs,
                },
                existing,
            )
        } else {
            let user_data_dir = PathBuf::from(
                std::env::var("VOLVOXCODE_E2E_USER_DATA_DIR")
                    .expect("set VOLVOXCODE_E2E_PORT or VOLVOXCODE_E2E_USER_DATA_DIR"),
            );
            let port = free_loopback_port().expect("free port");
            (
                AccountBrowser {
                    port,
                    user_data_dir,
                    profile_directory: None,
                    managed: true,
                    driver: volvoxcode::domain::BrowserDriverMode::Cdp,
                },
                BrowserGuard {
                    port,
                    close_host_on_drop: true,
                    cleanup_profile_dir: None,
                    original_tabs: HashSet::new(),
                },
                Vec::new(),
            )
        };
    let _guard = guard;

    let mut account = Account {
        id: "e2e".into(),
        provider: provider_id.clone(),
        state: "ready".into(),
        identity: None,
        label: None,
        browser: Some(browser_cfg),
        api_key_env: None,
        user_field: None,
        header_names: Vec::new(),
        credentials_configured: false,
    };
    store
        .put("local", "account", "e2e", &account)
        .expect("store account");
    tab_pool::set_worker_tabs(Some(&store), 2);

    // Protect any pre-existing tabs on an external CDP port from being adopted as worker/master tabs.
    for (i, t) in existing_tabs.iter().enumerate() {
        let sentinel = Session {
            id: format!("sentinel-{i}"),
            provider: provider_id.clone(),
            account_id: "e2e".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: Some(t.id.clone()),
            remote_url: Some(t.url.clone()),
            remote_session_id: None,
            history: Vec::new(),
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: now_ms(),
            reuse_scope: None,
        };
        store
            .put("local", "session", &sentinel.id, &sentinel)
            .expect("store sentinel");
    }

    // 1. Model discovery (/model refresh)
    let registry = ProviderRegistry::with_builtins();
    let provider = registry.get(&provider_id).expect("provider registered");
    let catalog = probe_with_input_lock(&store, None, None, &mut account, provider.as_ref())
        .expect("discover_models");
    verify_catalog(&catalog, &provider_id).expect("verify catalog");

    let session_id = {
        let service =
            Service::new(store.clone(), Arc::new(WebBackend::new(store.clone()))).expect("service");

        // 2. Turn 1: prompt + streaming
        let marker = format!("E2E_LIVE_{}", std::process::id());
        let (_, t1) = run_turn(
            &service,
            &store,
            build_request(
                "e2e",
                &format!("Remember the exact token {marker}. Reply with that token only."),
                None,
                SessionMode::Chat,
            ),
            &format!("{provider_id}:turn1"),
        )
        .await
        .expect("turn1");
        assert!(
            t1.text.contains(&marker),
            "turn1 response missing marker: {}",
            t1.text
        );

        // 3. Turn 2: attachment + follow-up
        let file_token = format!("E2E_ATTACH_{}", std::process::id());
        let artifact = store
            .artifact(
                "e2e",
                "e2e-attach.md",
                "text/markdown",
                format!("ATTACHED_TOKEN: {file_token}\n").as_bytes(),
                "e2e",
            )
            .expect("artifact");
        let mut r2 = build_request(
            "e2e",
            "Reply with the exact ATTACHED_TOKEN from the attached file only.",
            Some(t1.session_id.clone()),
            SessionMode::Chat,
        );
        r2.artifacts.push(artifact.id);
        let (_, t2) = run_turn(&service, &store, r2, &format!("{provider_id}:turn2_attach"))
            .await
            .expect("turn2");
        assert!(
            t2.text.contains(&file_token),
            "turn2 response missing attached token: {}",
            t2.text
        );

        let sid = t1.session_id.clone();
        service.close_session(&sid).await.expect("close session");
        sid
    };

    // 4. Simulated restart + /resume continuation
    let resumed_service = Service::new(store.clone(), Arc::new(WebBackend::new(store.clone())))
        .expect("reopen service");
    let (_, t3) = run_turn(
        &resumed_service,
        &store,
        build_request(
            "e2e",
            "What exact token did I ask you to remember in my very first message? Reply with that token only.",
            Some(session_id.clone()),
            SessionMode::Chat,
        ),
        &format!("{provider_id}:resume_turn3"),
    )
    .await
    .expect("resume turn3");
    let marker = format!("E2E_LIVE_{}", std::process::id());
    assert!(
        t3.text.contains(&marker),
        "resumed turn3 lost initial context: {}",
        t3.text
    );

    // 5. Delete the test conversation on both local store and web provider
    resumed_service
        .delete_conversation(&session_id)
        .await
        .expect("delete_conversation");
    let deleted: Session = store
        .get("local", "session", &session_id)
        .expect("load deleted session");
    assert_eq!(deleted.state, SessionState::Deleted);
    println!("PASS full_cycle_web_e2e provider={provider_id}");
}
