use crate::{
    agent::CancelToken,
    browser_host as browser,
    cdp::CdpClient,
    domain::{
        Account, AccountBrowser, ErrorCode, Result, ServiceError, Session, SessionMode,
        SessionState,
    },
    provider::AccountRoute,
};
use serde_json::json;
use std::time::{Duration, Instant};

fn recorded_url(session: &Session) -> Result<crate::url_lite::Url> {
    let raw = session.remote_url.as_deref().ok_or_else(|| {
        ServiceError::new(
            ErrorCode::NotFound,
            "chat_cleanup_identity",
            "web cleanup has no recorded conversation URL",
        )
    })?;
    super::url::parse_gemini_chat_url(raw).map_err(|err| {
        ServiceError::invalid(if err == "invalid recorded conversation URL" {
            "invalid recorded conversation URL"
        } else {
            "web cleanup requires an exact recorded Gemini conversation URL"
        })
    })
}

fn account_route() -> AccountRoute {
    AccountRoute {
        entry_url: browser::GEMINI_APP_URL.into(),
        usage_url: Some("https://gemini.google.com/usage".into()),
    }
}

fn verify_target_identity(
    store: Option<&crate::store::Store>,
    port: u16,
    target: &browser::TargetInfo,
    account: &Account,
    cancel: &CancelToken,
) -> Result<()> {
    let mut cdp = CdpClient::connect(
        port,
        &browser::ws_path_from_url(&target.ws_url).map_err(ServiceError::storage)?,
    )
    .map_err(|e| ServiceError::backend(e, false))?;
    cdp.set_control(cancel.clone(), Instant::now() + Duration::from_secs(5));
    let script = crate::adapter::script("driver.js").map_err(ServiceError::storage)?;
    let result = cdp
        .call(
            "Runtime.evaluate",
            json!({
                "expression": format!("({script})({})", json!({"op": "probe"})),
                "returnByValue": true,
                "awaitPromise": true
            }),
        )
        .map_err(|e| ServiceError::backend(e, false))?;
    if result.get("exceptionDetails").is_some() {
        return Ok(());
    }
    let probe = &result["result"]["value"];
    crate::account::verify_single_identity(store, account, probe["identity"].as_str())
}

const DIAG_KEYS: &[&str] = &[
    "variant",
    "phase",
    "innerWidth",
    "rowTag",
    "triggerTag",
    "triggerConnected",
    "ariaControls",
    "visibleMenusCount",
    "visibleDialogsCount",
    "rowCount",
    "visibleRowCount",
    "matchingRowCount",
    "hasMobileRow",
    "controlledFound",
    "controlledVisible",
    "dialogTag",
    "deleteCandidateCount",
    "confirmCandidateCount",
    "triggerRetries",
];

fn safe_diag_token(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        .then_some(trimmed)
}

fn format_diagnostics(diag: Option<&serde_json::Value>) -> String {
    let Some(obj) = diag.and_then(serde_json::Value::as_object) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for key in DIAG_KEYS {
        let Some(value) = obj.get(*key) else {
            continue;
        };
        let rendered = match value {
            serde_json::Value::String(s) => safe_diag_token(s).map(str::to_owned),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        if let Some(rendered) = rendered {
            parts.push(format!("{key}={rendered}"));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [diag: {}]", parts.join(" "))
    }
}

fn verify_absence(url: &crate::url_lite::Url, remaining: &[String]) -> Result<()> {
    let conversation = url.path_segments().and_then(|mut s| s.next_back());
    if remaining.iter().any(|raw| {
        crate::url_lite::Url::parse(raw).ok().is_some_and(|other| {
            other.path_segments().and_then(|mut s| s.next_back()) == conversation
        })
    }) {
        return Err(ServiceError::backend(
            "the conversation still exists after the delete action; web deletion was not confirmed"
                .into(),
            false,
        ));
    }
    Ok(())
}

/// Snapshot the complete account history before deletion, then independently
/// enumerate it again. Never call an incomplete sidebar view "all deleted".
pub fn clear_web_history(
    browser_cfg: &AccountBrowser,
    account: &Account,
    cancel: CancelToken,
    progress: &mut dyn FnMut(&str, u32) -> Result<()>,
) -> Result<u32> {
    clear_web_history_with_store(None, None, browser_cfg, account, cancel, progress)
}

/// Snapshot and delete all account web conversations inside one serialized
/// system Gemini tab when `store` provides an unowned target.
pub fn clear_web_history_with_store(
    store: Option<&crate::store::Store>,
    tab_pool: Option<&std::sync::Arc<crate::tab_pool::TabPool>>,
    browser_cfg: &AccountBrowser,
    account: &Account,
    cancel: CancelToken,
    progress: &mut dyn FnMut(&str, u32) -> Result<()>,
) -> Result<u32> {
    cancel
        .check()
        .map_err(|e| ServiceError::backend(e, false))?;
    let route = account_route();
    let host = browser::ensure_browser(&browser::LaunchOptions::headless_browser(
        browser_cfg,
        &route.entry_url,
    ))
    .map_err(|e| ServiceError::backend(e, false))?;
    let tab = super::SystemGeminiTab::acquire_for_route(
        store,
        tab_pool,
        &account.id,
        host.port,
        &route,
        "about:blank",
    )
    .map_err(|e| ServiceError::backend(e, false))?;
    let urls = super::history::list_web_conversations_in_target(
        host.port,
        &tab.target,
        cancel.clone(),
        &route.entry_url,
    )?;
    verify_target_identity(store, host.port, &tab.target, account, &cancel)?;
    let mut deleted = 0;
    for (index, url) in urls.into_iter().enumerate() {
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        if index > 0
            && cancel.sleep_or_cancelled(Duration::from_millis(super::jitter_u64(400, 900)))
        {
            return Err(ServiceError::backend("cancelled".into(), false));
        }
        let session = Session {
            id: "explicit-history-cleanup".into(),
            provider: account.provider.clone(),
            account_id: account.id.clone(),
            transport: crate::domain::ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: Some(url.clone()),
            remote_session_id: None,
            history: Vec::new(),
            state: SessionState::Closed,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: crate::domain::now_ms(),
            reuse_scope: None,
        };
        delete_web_conversation_in_target(
            store,
            account,
            host.port,
            &tab.target,
            &session,
            cancel.clone(),
        )?;
        deleted += 1;
        progress(&url, deleted)?;
    }
    let remaining = super::history::list_web_conversations_in_target(
        host.port,
        &tab.target,
        cancel,
        &route.entry_url,
    )?;
    if !remaining.is_empty() {
        return Err(ServiceError::backend(format!(
            "web history verification found {} remaining conversations after {deleted} confirmed deletions; retry explicitly to remove them", remaining.len()
        ), false));
    }
    Ok(deleted)
}

/// Delete only the recorded web conversation.
/// The caller serializes this operation through the account gate.
pub fn delete_web_conversation(
    browser_cfg: &AccountBrowser,
    account: &Account,
    session: &Session,
    cancel: CancelToken,
) -> Result<()> {
    delete_web_conversation_with_store(None, None, browser_cfg, account, session, cancel)
}

/// Delete the recorded web conversation inside an existing unowned Gemini tab
/// when available, avoiding repeated Chrome tab open/close churn.
pub fn delete_web_conversation_with_store(
    store: Option<&crate::store::Store>,
    tab_pool: Option<&std::sync::Arc<crate::tab_pool::TabPool>>,
    browser_cfg: &AccountBrowser,
    account: &Account,
    session: &Session,
    cancel: CancelToken,
) -> Result<()> {
    if account.id != session.account_id {
        return Err(ServiceError::invalid(
            "web cleanup account does not match the recorded session",
        ));
    }
    if session.mode == SessionMode::Temporary
        || (session.remote_url.is_none() && session.remote_turns == 0)
    {
        return Ok(());
    }
    let url = recorded_url(session)?;
    let mut home = url.clone();
    home.set_path(url.path().rsplit_once('/').unwrap().0);
    home.set_fragment(None);
    cancel
        .check()
        .map_err(|e| ServiceError::backend(e, false))?;
    let route = account_route();
    let host = browser::ensure_browser(&browser::LaunchOptions::headless_browser(
        browser_cfg,
        home.as_str(),
    ))
    .map_err(|e| ServiceError::backend(e, false))?;
    let tab = super::SystemGeminiTab::acquire_for_route(
        store,
        tab_pool,
        &account.id,
        host.port,
        &route,
        "about:blank",
    )
    .map_err(|e| ServiceError::backend(e, false))?;
    delete_web_conversation_in_target(store, account, host.port, &tab.target, session, cancel)
}

fn delete_web_conversation_in_target(
    store: Option<&crate::store::Store>,
    account: &Account,
    host_port: u16,
    target: &browser::TargetInfo,
    session: &Session,
    cancel: CancelToken,
) -> Result<()> {
    if account.id != session.account_id {
        return Err(ServiceError::invalid(
            "web cleanup account does not match the recorded session",
        ));
    }
    if session.mode == SessionMode::Temporary
        || (session.remote_url.is_none() && session.remote_turns == 0)
    {
        return Ok(());
    }
    let url = recorded_url(session)?;
    cancel
        .check()
        .map_err(|e| ServiceError::backend(e, false))?;
    let mut base = url.clone();
    base.set_path(url.path().rsplit_once('/').unwrap().0);
    base.set_fragment(None);
    super::history::prepare_web_history_in_target(
        host_port,
        target,
        cancel.clone(),
        base.as_str(),
    )?;
    verify_target_identity(store, host_port, target, account, &cancel)?;
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut cdp = CdpClient::connect(
        host_port,
        &browser::ws_path_from_url(&target.ws_url).map_err(ServiceError::storage)?,
    )
    .map_err(|e| ServiceError::backend(e, false))?;
    cdp.set_control(cancel.clone(), deadline);
    let script = crate::adapter::script("delete-conversation.js").map_err(ServiceError::storage)?;
    let expression = format!("({script})({})", json!({"url":url.as_str()}));
    let mut step = "conversation page".to_owned();
    let mut last_diag: Option<serde_json::Value> = None;
    while Instant::now() < deadline {
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        let result = cdp
            .call(
                "Runtime.evaluate",
                json!({"expression":expression,"returnByValue":true}),
            )
            .map_err(|e| ServiceError::backend(e, false))?;
        if result.get("exceptionDetails").is_some() {
            return Err(ServiceError::backend(
                "web cleanup adapter failed to inspect the page".into(),
                false,
            ));
        }
        let value = &result["result"]["value"];
        if value.get("diag").is_some_and(serde_json::Value::is_object) {
            last_diag = Some(value["diag"].clone());
        }
        match value["state"].as_str() {
            Some("deleted") | Some("missing_on_page") => {
                // The web UI can optimistically hide a row even if its request
                // fails, or redirect away from an already-deleted chat ID to /app.
                // Confirm absence with a fresh complete server-backed history read
                // before committing any irreversible progress.
                drop(cdp);
                for attempt in 0..4 {
                    let remaining = super::history::list_web_conversations_in_target(
                        host_port,
                        target,
                        cancel.clone(),
                        base.as_str(),
                    )?;
                    match verify_absence(&url, &remaining) {
                        Ok(()) => return Ok(()),
                        Err(error) if attempt == 3 => return Err(error),
                        Err(_) => {
                            cancel.sleep_or_cancelled(Duration::from_millis(500 << attempt));
                        }
                    }
                }
                unreachable!();
            }
            Some("auth_required") => {
                return Err(ServiceError::new(
                    ErrorCode::AuthRequired,
                    "web_cleanup",
                    "sign in to the recorded account before retrying web cleanup",
                ))
            }
            Some("verification_required") => {
                return Err(ServiceError::new(
                    ErrorCode::VerificationRequired,
                    "web_cleanup",
                    "complete Google's human verification in Chrome, then retry web cleanup",
                ));
            }
            Some("error") => {
                let message = value["error"]
                    .as_str()
                    .unwrap_or("web cleanup could not identify the expected controls");
                let suffix = format_diagnostics(value.get("diag").or(last_diag.as_ref()));
                return Err(ServiceError::backend(format!("{message}{suffix}"), false));
            }
            _ => {
                if let Some(next) = value["step"].as_str() {
                    step = next.into();
                }
            }
        }
        cancel.sleep_or_cancelled(Duration::from_millis(super::jitter_u64(130, 210)));
    }
    let suffix = format_diagnostics(last_diag.as_ref());
    Err(ServiceError::new(
        ErrorCode::DeadlineExceeded,
        "web_cleanup",
        format!("web deletion was not confirmed while waiting for {step}{suffix}; inspect the chat before retrying"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "deletes only explicitly supplied live test-chat URLs in a selected maintenance tab"]
    fn live_delete_test_chats_reuses_document_and_preserves_other_history() {
        let port = std::env::var("VOLVOXCODE_LIVE_PORT")
            .unwrap()
            .parse()
            .unwrap();
        let target_id = std::env::var("VOLVOXCODE_LIVE_TARGET").unwrap();
        let urls: Vec<String> =
            serde_json::from_str(&std::env::var("VOLVOXCODE_LIVE_DELETE_URLS").unwrap()).unwrap();
        assert!(!urls.is_empty());
        let target = browser::list_targets(port)
            .unwrap()
            .into_iter()
            .find(|t| t.id == target_id)
            .unwrap();
        let store = crate::store::Store::open(&crate::cli::root()).unwrap();
        let account: Account = store.get("local", "account", "default").unwrap();
        let cancel = CancelToken::new();
        let before = super::super::history::list_web_conversations_in_target(
            port,
            &target,
            cancel.clone(),
            browser::GEMINI_APP_URL,
        )
        .unwrap();
        let mut cdp =
            CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
        cdp.call(
            "Runtime.evaluate",
            json!({"expression":"window.__volvoxcodeLiveDeleteDocument = true"}),
        )
        .unwrap();
        drop(cdp);
        for url in &urls {
            assert!(before.contains(url), "test chat must exist before deletion");
            let session: Session = serde_json::from_value(json!({"id":"explicit-live-test","provider":"gemini-web","account_id":"default","mode":"chat","remote_url":url,"state":"closed","history":[],"tool_digest":""})).unwrap();
            delete_web_conversation_in_target(
                Some(&store),
                &account,
                port,
                &target,
                &session,
                cancel.clone(),
            )
            .unwrap();
        }
        let after = super::super::history::list_web_conversations_in_target(
            port,
            &target,
            cancel,
            browser::GEMINI_APP_URL,
        )
        .unwrap();
        let expected: std::collections::BTreeSet<_> = before
            .into_iter()
            .filter(|url| !urls.contains(url))
            .collect();
        assert_eq!(
            after.into_iter().collect::<std::collections::BTreeSet<_>>(),
            expected
        );
        let mut cdp =
            CdpClient::connect(port, &browser::ws_path_from_url(&target.ws_url).unwrap()).unwrap();
        let result = cdp.call("Runtime.evaluate", json!({"expression":"window.__volvoxcodeLiveDeleteDocument === true","returnByValue":true})).unwrap();
        assert_eq!(
            result["result"]["value"], true,
            "deletion must not reload the maintenance document"
        );
        eprintln!(
            "LIVE Gemini: {} test chats deleted; same document retained; all other chats preserved",
            urls.len()
        );
    }
    #[test]
    fn optimistic_ui_removal_is_rejected_when_fresh_history_still_contains_the_chat() {
        let url = crate::url_lite::Url::parse("https://gemini.google.com/app/target").unwrap();
        let remaining = vec!["https://gemini.google.com/u/0/app/target".into()];
        assert!(verify_absence(&url, &remaining)
            .unwrap_err()
            .message
            .contains("not confirmed"));
        assert!(verify_absence(&url, &["https://gemini.google.com/app/other".into()]).is_ok());
        assert!(verify_absence(&url, &[]).is_ok());
    }
    #[test]
    fn format_diagnostics_keeps_only_safe_structural_metadata() {
        let diag = json!({
            "variant": "angular-lm",
            "phase": "menu",
            "innerWidth": 1280,
            "rowTag": "gem-nav-list-item",
            "triggerTag": "button",
            "triggerConnected": false,
            "ariaControls": "mat-menu-panel-7",
            "visibleMenusCount": 1,
            "hasMobileRow": true,
            "controlledFound": true,
            "controlledVisible": false,
            "triggerRetries": 2,
            "title": "Secret chat title",
            "body": "Sensitive message content",
            "url": "https://gemini.google.com/app/secret",
            "dialogTag": "bad value with spaces"
        });
        let rendered = format_diagnostics(Some(&diag));
        assert!(rendered.contains("variant=angular-lm"));
        assert!(rendered.contains("phase=menu"));
        assert!(rendered.contains("innerWidth=1280"));
        assert!(rendered.contains("rowTag=gem-nav-list-item"));
        assert!(rendered.contains("triggerTag=button"));
        assert!(rendered.contains("triggerConnected=false"));
        assert!(rendered.contains("ariaControls=mat-menu-panel-7"));
        assert!(rendered.contains("visibleMenusCount=1"));
        assert!(rendered.contains("hasMobileRow=true"));
        assert!(rendered.contains("controlledFound=true"));
        assert!(rendered.contains("controlledVisible=false"));
        assert!(rendered.contains("triggerRetries=2"));
        assert!(!rendered.contains("Secret"));
        assert!(!rendered.contains("Sensitive"));
        assert!(!rendered.contains("gemini.google.com"));
        assert!(!rendered.contains("dialogTag="));
        assert_eq!(format_diagnostics(None), "");
    }

    #[test]
    fn deletion_url_requires_exact_gemini_chat_and_never_accepts_other_origins() {
        for (url, valid) in [
            ("https://gemini.google.com/app/abc123", true),
            ("https://gemini.google.com/u/1/app/abc123", true),
            ("https://gemini.google.com/app", false),
            ("https://gemini.google.com/usage", false),
            ("https://gemini.google.com.evil.test/app/abc", false),
            ("http://gemini.google.com/app/abc", false),
            ("https://user:secret@gemini.google.com/app/abc", false),
            ("https://gemini.google.com/app/a%2Fb", false),
        ] {
            let session: Session = serde_json::from_value(json!({"id":"s","provider":"gemini-web","account_id":"a","mode":"chat","target_id":null,"remote_url":url,"history":[],"state":"closed","model":null,"thinking":null,"tool_digest":""})).unwrap();
            assert_eq!(recorded_url(&session).is_ok(), valid, "{url}");
        }
    }
}
