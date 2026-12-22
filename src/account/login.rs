//! A login request owns one bounded, cancellable sign-in monitor and catalog refresh per account.
use super::persist_probe;
use crate::{
    agent::CancelToken,
    domain::*,
    provider::{Provider, ProviderContext},
    service::BrowserManager,
    store::Store,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct Watch {
    generation: String,
    cancel: CancelToken,
}

/// Independent per-account login monitors (1 Account = 1 Chrome Profile = 1 Port).
#[derive(Default)]
pub(crate) struct Monitors {
    active: Mutex<HashMap<String, Watch>>,
    workers: Mutex<Vec<std::thread::JoinHandle<()>>>,
    stopping: AtomicBool,
}

impl Monitors {
    pub fn recover(store: &Store) -> Result<()> {
        for account in store.list::<Account>("local", "account")? {
            if super::account_login_status(store, &account.id)
                .is_some_and(|status| matches!(status.state.as_str(), "waiting" | "refreshing"))
            {
                store.put(
                    "local",
                    "account_login",
                    &account.id,
                    &LoginStatus {
                        state: "failed".into(),
                        error: "Login monitoring stopped when the browser host exited. Open login again or run /model refresh after signing in.".into(),
                    },
                )?;
            }
        }
        Ok(())
    }

    pub fn has_active(&self, account_id: &str) -> bool {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active
            .get(account_id)
            .is_some_and(|watch| !watch.cancel.is_cancelled())
    }

    pub fn cancel(&self, store: &Store, account_id: &str) -> Result<bool> {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let cancelled = if let Some(watch) = active.remove(account_id) {
            watch.cancel.cancel();
            true
        } else {
            false
        };
        store.put(
            "local",
            "account_login",
            account_id,
            &Option::<LoginStatus>::None,
        )?;
        Ok(cancelled)
    }

    pub fn cancel_all(&self, store: &Store) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            for (account_id, watch) in active.drain() {
                watch.cancel.cancel();
                let _ = store.put(
                    "local",
                    "account_login",
                    &account_id,
                    &Option::<LoginStatus>::None,
                );
            }
        }
        for worker in workers.drain(..) {
            let _ = worker.join();
        }
    }

    fn begin(&self, store: &Store, account_id: &str) -> Result<Watch> {
        let watch = Watch {
            generation: id("login"),
            cancel: CancelToken::new(),
        };
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if self.stopping.load(Ordering::SeqCst) {
            return Err(ServiceError::new(
                ErrorCode::Cancelled,
                "login",
                "browser host is shutting down",
            ));
        }
        if let Some(previous) = active.remove(account_id) {
            previous.cancel.cancel();
        }
        store.put(
            "local",
            "account_login",
            account_id,
            &LoginStatus {
                state: "waiting".into(),
                error: String::new(),
            },
        )?;
        active.insert(account_id.to_owned(), watch.clone());
        Ok(watch)
    }

    pub fn start(
        self: &Arc<Self>,
        store: Store,
        account_id: String,
        browser: AccountBrowser,
        provider: Arc<dyn Provider>,
        browser_manager: Arc<BrowserManager>,
        tab_pool: Arc<crate::tab_pool::TabPool>,
    ) -> Result<()> {
        let ready_provider = provider.clone();
        let refresh_provider = provider;
        let refresh_store = store.clone();
        self.start_with(
            store,
            account_id,
            browser,
            browser_manager,
            move |b, cancel| {
                let Some(web) = ready_provider.as_web() else {
                    return Ok((false, None));
                };
                web.is_login_ready_with_identity(b, cancel)
            },
            move |_b, acct, cancel| {
                refresh_provider.discover_models(
                    &ProviderContext::with_store(&refresh_store).with_tab_pool(&tab_pool),
                    acct,
                    cancel,
                )
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_with(
        self: &Arc<Self>,
        store: Store,
        account_id: String,
        browser: AccountBrowser,
        browser_manager: Arc<BrowserManager>,
        ready: impl FnMut(&AccountBrowser, CancelToken) -> Result<(bool, Option<String>)>
            + Send
            + 'static,
        refresh: impl FnMut(&AccountBrowser, &Account, CancelToken) -> Result<ModelCatalogRecord>
            + Send
            + 'static,
    ) -> Result<()> {
        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        for index in (0..workers.len()).rev() {
            if workers[index].is_finished() {
                let _ = workers.swap_remove(index).join();
            }
        }
        let watch = self.begin(&store, &account_id)?;
        let monitors = self.clone();
        let failed_store = store.clone();
        let failed_account = account_id.clone();
        let failed_watch = watch.clone();
        let worker = std::thread::Builder::new()
            .name("login-models".into())
            .spawn(move || {
                monitors.run_with(
                    &store,
                    &account_id,
                    &browser,
                    &watch,
                    browser_manager,
                    WAIT,
                    POLL,
                    ready,
                    refresh,
                );
            })
            .map_err(|error| {
                self.finish(
                    &failed_store,
                    &failed_account,
                    &failed_watch,
                    "failed",
                    "Could not start login monitoring. Run /model refresh after signing in.",
                );
                ServiceError::storage(error)
            })?;
        workers.push(worker);
        Ok(())
    }

    fn current(active: &HashMap<String, Watch>, account_id: &str, watch: &Watch) -> bool {
        !watch.cancel.is_cancelled()
            && active
                .get(account_id)
                .is_some_and(|value| value.generation == watch.generation)
    }

    fn finish(&self, store: &Store, account_id: &str, watch: &Watch, state: &str, error: &str) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if Self::current(&active, account_id, watch) {
            let _ = store.put(
                "local",
                "account_login",
                account_id,
                &LoginStatus {
                    state: state.into(),
                    error: error.into(),
                },
            );
            active.remove(account_id);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn run_with(
        &self,
        store: &Store,
        account_id: &str,
        expected: &AccountBrowser,
        watch: &Watch,
        browser_manager: Arc<BrowserManager>,
        timeout: Duration,
        interval: Duration,
        mut ready: impl FnMut(&AccountBrowser, CancelToken) -> Result<(bool, Option<String>)>,
        mut refresh: impl FnMut(&AccountBrowser, &Account, CancelToken) -> Result<ModelCatalogRecord>,
    ) {
        let deadline = Instant::now() + timeout;
        let browser_gate = browser_manager.gate(account_id);
        while !watch.cancel.is_cancelled() && Instant::now() < deadline {
            let Ok(acct) = store.get::<Account>("local", "account", account_id) else {
                break;
            };
            let Some(browser) = acct.browser.clone() else {
                break;
            };
            if &browser != expected {
                break;
            }
            if let Ok((true, observed_identity)) = ready(&browser, watch.cancel.clone()) {
                if let Ok(_permit) = browser_gate.try_write_owned() {
                    let mut latest_acct = {
                        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                        if !Self::current(&active, account_id, watch) {
                            return;
                        }
                        let Ok(latest_acct) = store.get::<Account>("local", "account", account_id)
                        else {
                            return;
                        };
                        if latest_acct.browser.as_ref() != Some(expected) {
                            return;
                        }
                        if store
                            .put(
                                "local",
                                "account_login",
                                account_id,
                                &LoginStatus {
                                    state: "refreshing".into(),
                                    error: String::new(),
                                },
                            )
                            .is_err()
                        {
                            return;
                        }
                        latest_acct
                    };

                    let first_error = if latest_acct.state == "disabled" {
                        None
                    } else if let Err(error) = super::verify_single_identity(
                        Some(store),
                        &latest_acct,
                        observed_identity.as_deref(),
                    ) {
                        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                        if !Self::current(&active, account_id, watch) {
                            return;
                        }
                        if latest_acct.state != "auth_required" {
                            latest_acct.state = "auth_required".into();
                            let _ = store.put("local", "account", &latest_acct.id, &latest_acct);
                        }
                        Some(error)
                    } else if has_cached_models(store, account_id) && latest_acct.identity.is_some()
                    {
                        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                        if !Self::current(&active, account_id, watch) {
                            return;
                        }
                        if latest_acct.state != "ready" {
                            latest_acct.state = "ready".into();
                            store
                                .put("local", "account", &latest_acct.id, &latest_acct)
                                .err()
                        } else {
                            None
                        }
                    } else {
                        let result = refresh(&browser, &latest_acct, watch.cancel.clone());
                        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                        if !Self::current(&active, account_id, watch) {
                            return;
                        }
                        let persisted =
                            persist_probe(store, &mut latest_acct, ProviderTransport::Web, &result);
                        result.err().or(persisted.err())
                    };

                    let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
                    if !Self::current(&active, account_id, watch) {
                        return;
                    }
                    let status = match first_error {
                        None => LoginStatus {
                            state: "ready".into(),
                            error: String::new(),
                        },
                        Some(error) => LoginStatus {
                            state: "failed".into(),
                            error: refresh_failure(&error),
                        },
                    };
                    let _ = store.put("local", "account_login", account_id, &status);
                    active.remove(account_id);
                    return;
                }
            }
            if watch.cancel.sleep_or_cancelled(
                interval.min(deadline.saturating_duration_since(Instant::now())),
            ) {
                return;
            }
        }
        self.finish(
            store,
            account_id,
            watch,
            "timed_out",
            "Sign-in was not confirmed within 10 minutes. Open login again or run /model refresh after signing in.",
        );
    }
}

fn refresh_failure(error: &ServiceError) -> String {
    let detail = if matches!(
        error.code,
        ErrorCode::UiContractChanged | ErrorCode::DeadlineExceeded
    ) || (error.code == ErrorCode::AuthRequired && error.stage == "identity")
    {
        let mut characters = error.message.chars().filter(|c| !c.is_control());
        let mut message: String = characters.by_ref().take(512).collect();
        if characters.next().is_some() {
            message.push('…');
        }
        let message = message.trim().trim_end_matches('.');
        if message.is_empty() {
            String::new()
        } else {
            format!(": {message}")
        }
    } else {
        String::new()
    };
    format!(
        "Automatic model refresh failed ({:?} at {}){detail}. Retry with /model refresh.",
        error.code, error.stage
    )
}

fn has_cached_models(store: &Store, account_id: &str) -> bool {
    store
        .model_catalog_record(account_id)
        .map(|catalog| !catalog.models.is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> (
        tempfile::TempDir,
        Store,
        AccountBrowser,
        Account,
        Arc<Monitors>,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let browser = AccountBrowser {
            port: crate::browser_host::DEFAULT_CDP_PORT,
            user_data_dir: directory.path().join("profiles/fixture"),
            profile_directory: None,
            managed: true,
            driver: BrowserDriverMode::Cdp,
        };
        let account = Account {
            id: "fixture".into(),
            provider: default_provider(),
            state: "awaiting_human".into(),
            identity: Some("alice@example.com".into()),
            label: Some("alice@example.com".into()),
            browser: Some(browser.clone()),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();
        store
            .put(
                &account.id,
                "catalog",
                "models",
                &json!({"models":[{"label":"cached"}]}),
            )
            .unwrap();
        (
            directory,
            store,
            browser,
            account,
            Arc::new(Monitors::default()),
        )
    }

    fn empty_catalog(store: &Store, account_id: &str) {
        store
            .put(
                account_id,
                "catalog",
                "models",
                &json!({"models":[],"thinking":[],"model_thinking":{}}),
            )
            .unwrap();
    }

    fn test_catalog(label: &str) -> ModelCatalogRecord {
        ModelCatalogRecord {
            models: vec![ModelOption {
                label: label.into(),
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn login_only_refreshes_once_after_authenticated_page_is_ready() {
        let (_dir, store, browser, account, monitors) = fixture();
        empty_catalog(&store, &account.id);
        let watch = monitors.begin(&store, &account.id).unwrap();
        let mut checks = 0;
        let mut refreshes = 0;
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| {
                checks += 1;
                Ok((checks == 3, Some("alice@example.com".into())))
            },
            |_, _, _| {
                refreshes += 1;
                Ok(test_catalog("fresh"))
            },
        );
        assert_eq!((checks, refreshes), (3, 1));
        assert_eq!(
            store.model_catalog_record(&account.id).unwrap().models[0].label,
            "fresh"
        );
        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "ready"
        );
    }

    #[test]
    fn login_skips_automatic_refresh_when_models_and_identity_are_already_cached() {
        let (_dir, store, browser, account, monitors) = fixture();
        let watch = monitors.begin(&store, &account.id).unwrap();
        let mut refreshes = 0;
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| Ok((true, Some("alice@example.com".into()))),
            |_, _, _| {
                refreshes += 1;
                Ok(test_catalog("fresh"))
            },
        );
        assert_eq!(refreshes, 0);
        assert_eq!(
            store
                .get::<Account>("local", "account", &account.id)
                .unwrap()
                .state,
            "ready"
        );
        assert_eq!(
            store.model_catalog_record(&account.id).unwrap().models[0].label,
            "cached"
        );
        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "ready"
        );
    }

    #[test]
    fn relogin_with_cached_models_rejects_mismatched_identity() {
        let (_dir, store, browser, account, monitors) = fixture();
        let watch = monitors.begin(&store, &account.id).unwrap();
        let mut refreshes = 0;
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| Ok((true, Some("bob@example.com".into()))),
            |_, _, _| {
                refreshes += 1;
                Ok(test_catalog("fresh"))
            },
        );
        assert_eq!(refreshes, 0);
        assert_eq!(
            store
                .get::<Account>("local", "account", &account.id)
                .unwrap()
                .state,
            "auth_required"
        );
        let status = super::super::account_login_status(&store, &account.id).unwrap();
        assert_eq!(status.state, "failed");
        assert!(status.error.contains("AuthRequired at identity"));
        assert!(status.error.contains("bob@example.com"));
        assert!(status.error.contains("alice@example.com"));
    }

    #[test]
    fn signed_in_without_model_controls_starts_refresh_and_reports_preparation_failure() {
        let (_dir, store, browser, account, monitors) = fixture();
        empty_catalog(&store, &account.id);
        let watch = monitors.begin(&store, &account.id).unwrap();
        let page = json!({"url":"https://gemini.google.com/app", "signed_in":true,"editor":true,"models":false,"verification":false});
        let mut refreshes = 0;
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| Ok((crate::provider::gemini::authenticated(&page), None)),
            |_, _, _| {
                refreshes += 1;
                assert_eq!(
                    super::super::account_login_status(&store, &account.id)
                        .unwrap()
                        .state,
                    "refreshing"
                );
                Err(crate::provider::gemini::model_discovery_error(
                    "deadline exceeded".into(),
                    "prepare",
                    Instant::now(),
                ))
            },
        );
        assert_eq!(refreshes, 1);
        let status = super::super::account_login_status(&store, &account.id).unwrap();
        assert_eq!(status.state, "failed");
        assert!(status.error.contains("DeadlineExceeded at prepare"));
        assert!(status
            .error
            .contains("editor/model controls were not ready within 120 seconds"));
        assert!(store
            .model_catalog_record(&account.id)
            .unwrap()
            .models
            .is_empty());
    }

    #[test]
    fn cancelled_or_superseded_refresh_cannot_replace_the_catalog() {
        let (_dir, store, browser, account, monitors) = fixture();
        empty_catalog(&store, &account.id);
        let watch = monitors.begin(&store, &account.id).unwrap();
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| Ok((true, None)),
            |_, _, cancel| {
                monitors.begin(&store, &account.id).unwrap();
                assert!(cancel.is_cancelled());
                Ok(test_catalog("obsolete"))
            },
        );
        assert!(store
            .model_catalog_record(&account.id)
            .unwrap()
            .models
            .is_empty());
        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "waiting"
        );
        monitors.cancel(&store, &account.id).unwrap();
        assert!(super::super::account_login_status(&store, &account.id).is_none());
    }

    #[test]
    fn refresh_failure_and_login_timeout_keep_the_existing_catalog() {
        let (_dir, store, browser, account, monitors) = fixture();
        empty_catalog(&store, &account.id);
        let watch = monitors.begin(&store, &account.id).unwrap();
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| Ok((true, None)),
            |_, _, _| {
                Err(ServiceError::new(
                    ErrorCode::UiContractChanged,
                    "models",
                    "UI contract changed: empty thinking menu.",
                ))
            },
        );
        let status = super::super::account_login_status(&store, &account.id).unwrap();
        assert_eq!(status.state, "failed");
        assert_eq!(
            status.error,
            "Automatic model refresh failed (UiContractChanged at models): UI contract changed: empty thinking menu. Retry with /model refresh."
        );
        assert!(store
            .model_catalog_record(&account.id)
            .unwrap()
            .models
            .is_empty());
        store
            .put(&account.id, "catalog", "models", &test_catalog("cached"))
            .unwrap();
        let watch = monitors.begin(&store, &account.id).unwrap();
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::ZERO,
            Duration::ZERO,
            |_, _| panic!("expired watcher must not inspect Chrome"),
            |_, _, _| panic!("expired watcher must not refresh"),
        );
        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "timed_out"
        );
    }

    #[test]
    fn automatic_failure_status_does_not_copy_non_ui_error_details() {
        for (code, message) in [
            (
                ErrorCode::TransportDisconnected,
                "https://person@example.invalid/?token=private-token",
            ),
            (ErrorCode::StorageFailure, "/private/account/path"),
            (
                ErrorCode::AuthRequired,
                "Sign in for account person@example.invalid",
            ),
        ] {
            let error = ServiceError::new(code, "models", message);
            let status = refresh_failure(&error);
            assert!(!status.contains(message));
            assert!(!status.contains("person@"));
            assert!(!status.contains("private"));
            assert!(status.ends_with("Retry with /model refresh."));
        }
    }

    #[test]
    fn automatic_failure_status_preserves_bounded_ui_diagnostics_without_controls() {
        let error = ServiceError::new(
            ErrorCode::UiContractChanged,
            "models",
            "New model menu diagnostic\r\n\u{1b}.",
        );
        let status = refresh_failure(&error);
        assert!(status.contains(": New model menu diagnostic. Retry"));
        assert!(!status.chars().any(char::is_control));
        assert!(!status.contains(".."));

        let long = ServiceError::new(
            ErrorCode::UiContractChanged,
            "models",
            "\u{20ac}".repeat(1024),
        );
        let status = refresh_failure(&long);
        assert_eq!(status.chars().filter(|c| *c == '\u{20ac}').count(), 512);
        assert!(status.contains("…. Retry with /model refresh."));

        let deadline = ServiceError::new(
            ErrorCode::DeadlineExceeded,
            "prepare",
            "Browser editor/model controls were not ready within 120 seconds: deadline exceeded",
        );
        let status = refresh_failure(&deadline);
        assert!(status.contains("DeadlineExceeded at prepare"));
        assert!(status.contains("editor/model controls were not ready within 120 seconds"));
    }

    #[test]
    fn shutdown_cancels_waiting_work_without_inspecting_or_refreshing() {
        let (_dir, store, browser, account, monitors) = fixture();
        let watch = monitors.begin(&store, &account.id).unwrap();
        monitors.cancel_all(&store);
        monitors.run_with(
            &store,
            &account.id,
            &browser,
            &watch,
            Arc::new(BrowserManager::default()),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_, _| panic!("cancelled watcher must not inspect Chrome"),
            |_, _, _| panic!("cancelled watcher must not refresh"),
        );
        assert!(super::super::account_login_status(&store, &account.id).is_none());
        assert!(monitors.begin(&store, &account.id).is_err());
    }

    #[test]
    fn shutdown_joins_login_and_nested_workers_before_returning() {
        let (_dir, store, browser, account, monitors) = fixture();
        let worker_exited = Arc::new(AtomicBool::new(false));
        let nested_exited = Arc::new(AtomicBool::new(false));
        let finished = worker_exited.clone();
        let nested_finished = nested_exited.clone();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        monitors
            .start_with(
                store.clone(),
                account.id.clone(),
                browser.clone(),
                Arc::new(BrowserManager::default()),
                move |_, cancel| {
                    let inner_cancel = cancel.clone();
                    let inner_finished = nested_finished.clone();
                    let inner = std::thread::spawn(move || {
                        inner_cancel.sleep_or_cancelled(Duration::from_secs(5));
                        inner_finished.store(true, Ordering::SeqCst);
                    });
                    started_tx.send(()).unwrap();
                    cancel.sleep_or_cancelled(Duration::from_secs(5));
                    inner.join().unwrap();
                    cancelled_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    finished.store(true, Ordering::SeqCst);
                    Ok((false, None))
                },
                |_, _, _| panic!("cancelled login must not refresh"),
            )
            .unwrap();
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let shutdown_monitors = monitors.clone();
        let shutdown_store = store.clone();
        let (stopped_tx, stopped_rx) = std::sync::mpsc::sync_channel(1);
        let shutdown = std::thread::spawn(move || {
            shutdown_monitors.cancel_all(&shutdown_store);
            stopped_tx.send(()).unwrap();
        });
        cancelled_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            stopped_rx.recv_timeout(Duration::from_millis(25)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        release_tx.send(()).unwrap();
        stopped_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        shutdown.join().unwrap();
        assert!(worker_exited.load(Ordering::SeqCst));
        assert!(nested_exited.load(Ordering::SeqCst));
        assert!(monitors.workers.lock().unwrap().is_empty());
        assert!(monitors
            .start_with(
                store.clone(),
                account.id,
                browser,
                Arc::new(BrowserManager::default()),
                |_, _| panic!("shutdown must prevent new workers"),
                |_, _, _| unreachable!()
            )
            .is_err());
        assert!(monitors.workers.lock().unwrap().is_empty());
    }

    #[test]
    fn a_new_login_reaps_completed_worker_handles() {
        let (_dir, store, browser, account, monitors) = fixture();
        monitors
            .start_with(
                store.clone(),
                account.id.clone(),
                browser.clone(),
                Arc::new(BrowserManager::default()),
                |_, _| Ok((true, Some("alice@example.com".into()))),
                |_, _, _| Ok(ModelCatalogRecord::default()),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while !monitors.workers.lock().unwrap()[0].is_finished() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        monitors
            .start_with(
                store.clone(),
                account.id,
                browser,
                Arc::new(BrowserManager::default()),
                |_, _| Ok((false, None)),
                |_, _, _| unreachable!(),
            )
            .unwrap();
        assert_eq!(monitors.workers.lock().unwrap().len(), 1);
        monitors.cancel_all(&store);
    }

    #[test]
    fn restart_reports_interrupted_monitor_without_starting_work() {
        let (_dir, store, _browser, account, monitors) = fixture();
        monitors.begin(&store, &account.id).unwrap();
        Monitors::recover(&store).unwrap();
        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "failed"
        );
        assert_eq!(
            store.model_catalog_record(&account.id).unwrap().models[0].label,
            "cached"
        );
    }

    #[test]
    fn login_monitors_run_independently_per_account() {
        let (_dir, store, _browser, account, monitors) = fixture();
        let mut second = account.clone();
        second.id = "second".into();
        second.browser = Some(AccountBrowser::managed("second", 9223));
        store.put("local", "account", &second.id, &second).unwrap();

        assert!(!monitors.has_active(&account.id));
        let _w1 = monitors.begin(&store, &account.id).unwrap();
        let _w2 = monitors.begin(&store, &second.id).unwrap();
        assert!(monitors.has_active(&account.id));
        assert!(monitors.has_active(&second.id));

        assert_eq!(
            super::super::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "waiting"
        );
        assert_eq!(
            super::super::account_login_status(&store, &second.id)
                .unwrap()
                .state,
            "waiting"
        );

        // Cancelling the first account does not cancel the second account's login monitor.
        assert!(monitors.cancel(&store, &account.id).unwrap());
        assert!(!monitors.has_active(&account.id));
        assert!(monitors.has_active(&second.id));
        assert!(super::super::account_login_status(&store, &account.id).is_none());
        assert_eq!(
            super::super::account_login_status(&store, &second.id)
                .unwrap()
                .state,
            "waiting"
        );
    }
}
