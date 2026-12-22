use super::{
    AccountRoute, Provider, ProviderCapabilities, ProviderContext, ProviderInfo, WebProvider,
    DEFAULT_PROVIDER_ID,
};
use crate::{
    account::{MODEL_DISCOVERY_TIMEOUT, WEB_USAGE_TIMEOUT},
    agent::CancelToken,
    browser_host as browser,
    cdp::CdpClient,
    domain::*,
    gemini::{ChatSessionMode, GeminiTab},
    service::{Emit, TempDirGuard},
    store::Store,
};
use serde_json::{json, Value};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub const DEFAULT_MODEL_ID: &str = "gemini-web-default";

pub struct GeminiWebProvider {
    pub inline_prompt_chars: u32,
    pub allow_anonymous: bool,
    pub(crate) source: &'static str,
}

impl Default for GeminiWebProvider {
    fn default() -> Self {
        Self {
            inline_prompt_chars: super::DEFAULT_INLINE_PROMPT_CHARS,
            allow_anonymous: true,
            source: "builtin",
        }
    }
}

impl GeminiWebProvider {
    fn provider_info(&self) -> ProviderInfo {
        ProviderInfo {
            id: DEFAULT_PROVIDER_ID.into(),
            name: "Gemini Web".into(),
            version: "v1".into(),
            transport: ProviderTransport::Web,
            kind: "builtin_web".into(),
            endpoint: Some(browser::GEMINI_APP_URL.into()),
            default_model: DEFAULT_MODEL_ID.into(),
            source: self.source.into(),
            auth_mode: AuthMode::Browser,
            preset: None,
            context_window: None,
            warnings: Vec::new(),
            inline_prompt_chars: self.inline_prompt_chars,
            allow_anonymous: self.allow_anonymous,
            first_byte_timeout_secs: None,
            capabilities: ProviderCapabilities {
                browser_auth: true,
                temporary_sessions: true,
                file_uploads: true,
                image_generation: true,
                web_usage: true,
                web_history_cleanup: true,
                native_tools: false,
                streaming: true,
                vision: true,
                reasoning: false,
                prompt_file_transport: true,
                inline_first_turn_prompt: true,
            },
        }
    }
}

impl super::RecoverableWebTab for GeminiTab {
    fn initial_probe(&self) -> &serde_json::Value {
        GeminiTab::initial_probe(self)
    }
    fn read_tab_health(&mut self) -> crate::tab_pool::TabHealthSnapshot {
        GeminiTab::read_tab_health(self)
    }
    fn reload_and_wait_ready(
        &mut self,
        mode: ChatSessionMode,
        on_stage: &mut dyn FnMut(&str, &str),
    ) -> std::result::Result<serde_json::Value, String> {
        GeminiTab::reload_and_wait_ready(self, mode, on_stage)
    }
    fn check_auth_status_expecting(
        &mut self,
        expect_signed_in: bool,
    ) -> std::result::Result<bool, String> {
        GeminiTab::check_auth_status_expecting(self, expect_signed_in).map(|a| a.signed_in)
    }
    fn verify_owned_turns(&mut self, expected: u64) -> std::result::Result<(), String> {
        GeminiTab::verify_owned_turns(self, expected)
    }
}

impl Provider for GeminiWebProvider {
    fn info(&self) -> ProviderInfo {
        self.provider_info()
    }

    fn as_web(&self) -> Option<&dyn WebProvider> {
        Some(self)
    }

    fn discover_models(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<ModelCatalogRecord> {
        let browser_profile = ctx.browser_for_account(account)?;
        let browser_profile = &browser_profile;
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        let route = self.account_route(account);
        let opts = browser::LaunchOptions::headless_browser(browser_profile, &route.entry_url);
        let host = browser::ensure_browser(&opts).map_err(|e| ServiceError::backend(e, false))?;
        let pool = ctx.tab_pool_or_ephemeral();
        let reused_target = ctx.store.and_then(|s| {
            pool.find_system_gemini_target_for_route(s, &account.id, host.port, &route)
        });
        let (target, mode, created_new) = if let Some(target) = reused_target {
            (target, ChatSessionMode::Continue, false)
        } else {
            (
                browser::create_tab(host.port, &route.entry_url)
                    .map_err(|e| ServiceError::backend(e, false))?,
                ChatSessionMode::NewChat,
                true,
            )
        };
        let _system_lease =
            crate::tab_pool::SystemTabLease::acquire(Some(&pool), target.id.clone());
        let keep_in_pool = ctx
            .store
            .is_some_and(|s| pool.record_system_tab_id(s, &account.id, host.port, &target.id));
        let id = target.id.clone();
        // A cold page can expose the editor well before its model controls. Page
        // preparation and the full model scan share this budget without restarting it.
        let deadline = Instant::now() + MODEL_DISCOVERY_TIMEOUT;
        if !created_new {
            crate::gemini::navigate_tab_commit(
                host.port,
                &target,
                &route.entry_url,
                &cancel,
                deadline,
            )
            .map_err(|e| model_discovery_error(e, "prepare", deadline))?;
        }
        let result = (|| {
            let mut tab = GeminiTab::attach_with_home_url(
                host.port,
                target,
                &route.entry_url,
                mode,
                cancel.clone(),
                deadline,
                false,
            )
            .map_err(|e| model_discovery_error(e, "prepare", deadline))?;
            tab.set_input_lock(ctx.input_lock.cloned());
            verify_probe_identity(ctx.store, account, tab.initial_probe())?;
            let initial_probe = tab.initial_probe().clone();
            let signed_in = super::ensure_web_auth(
                &initial_probe,
                self.allow_anonymous,
                account.identity.is_some(),
                "probe",
                || {
                    "Sign in with /account login or `vxc account login`. Model choices load automatically after sign-in.".into()
                },
                || {
                    tab.check_auth_status_expecting(account.identity.is_some())
                        .map(|a| a.signed_in)
                },
            )?;
            let default_anonymous_catalog = || ModelCatalogRecord {
                provider: Some(DEFAULT_PROVIDER_ID.into()),
                adapter: Some(self.adapter_id()),
                account_id: None,
                server_id: None,
                checked_at: Some(now_ms()),
                signed_in: Some(false),
                chat: Some("probed".into()),
                temporary: Some("verify_on_use".into()),
                uploads: Some("verify_on_use".into()),
                images: Some("verify_on_use".into()),
                notebooks: Some("exported_sources_only".into()),
                token_usage: Some("unavailable".into()),
                native_tools: Some(false),
                models: vec![ModelOption {
                    index: 0,
                    mode_id: DEFAULT_MODEL_ID.into(),
                    label: "Gemini Web".into(),
                    sublabel: "Gemini Web (Free, signed out)".into(),
                    selected: true,
                    locked: false,
                    rate_limit_reset: None,
                }],
                ..Default::default()
            };
            if !signed_in && initial_probe["models"] != true {
                cancel
                    .check()
                    .map_err(|e| ServiceError::backend(e, false))?;
                let _ = tab.into_target();
                return Ok(default_anonymous_catalog());
            }
            let catalog = match tab.model_catalog() {
                Ok(catalog) if !catalog.models.is_empty() => catalog,
                Ok(_) if !signed_in && self.allow_anonymous => {
                    cancel
                        .check()
                        .map_err(|e| ServiceError::backend(e, false))?;
                    let _ = tab.into_target();
                    return Ok(default_anonymous_catalog());
                }
                Ok(catalog) => catalog,
                Err(_) if !signed_in && self.allow_anonymous && !cancel.is_cancelled() => {
                    let _ = tab.into_target();
                    return Ok(default_anonymous_catalog());
                }
                Err(e) => return Err(model_discovery_error(e, "models", deadline)),
            };
            let capabilities = ModelCatalogRecord {
                provider: Some(DEFAULT_PROVIDER_ID.into()),
                adapter: Some(self.adapter_id()),
                account_id: None,
                server_id: None,
                checked_at: Some(now_ms()),
                signed_in: Some(signed_in),
                chat: Some("probed".into()),
                temporary: Some("verify_on_use".into()),
                uploads: Some("verify_on_use".into()),
                images: Some("verify_on_use".into()),
                notebooks: Some("exported_sources_only".into()),
                token_usage: Some("unavailable".into()),
                native_tools: Some(false),
                models: catalog.models,
                thinking: catalog.thinking,
                model_thinking: catalog.model_thinking,
            };
            cancel
                .check()
                .map_err(|e| ServiceError::backend(e, false))?;
            let _ = tab.into_target();
            Ok(capabilities)
        })();
        if created_new && !keep_in_pool {
            if ctx.store.is_some() {
                let _ = browser::close_tab(host.port, &id);
            } else if let Ok(targets) = browser::list_targets(host.port) {
                let gemini_count = targets
                    .iter()
                    .filter(|t| {
                        t.target_type == "page" && crate::gemini::is_reusable_gemini_url(&t.url)
                    })
                    .count();
                if gemini_count > 1 {
                    let _ = browser::close_tab(host.port, &id);
                }
            }
        }
        result
    }

    fn generate(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        session: &mut Session,
        request: &TurnRequest,
        cancel: CancelToken,
        emit: Emit<'_>,
    ) -> Result<TurnResult> {
        let store = require_store(ctx)?;
        let browser_profile = ctx.browser_for_account(account)?;
        let browser_profile = &browser_profile;
        let route = self.account_route(account);
        let start = Instant::now();
        let effective_timeout_secs = if request.timeout_secs == 0 {
            7200
        } else {
            request.timeout_secs
        };
        let deadline = start + Duration::from_secs(effective_timeout_secs);
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        let pool = ctx.tab_pool_or_ephemeral();
        let pace = crate::gemini::load_human_pace(Some(store));
        let mut tab = super::acquire_and_prepare_web_tab(
            store,
            &pool,
            account,
            session,
            self.allow_anonymous,
            emit,
            |sess, emit| {
                let (mut t, is_cont, same_warm) = acquire_tab(
                    store,
                    &pool,
                    browser_profile,
                    account,
                    &route,
                    ctx.input_lock.cloned(),
                    sess,
                    request,
                    &cancel,
                    deadline,
                    emit,
                )?;
                t.set_pace(pace);
                Ok((t, is_cont, same_warm))
            },
            |probe| verify_probe_identity(Some(store), account, probe),
            |s| self.close_session(ctx, account, s),
            |tid| {
                let _ = browser::close_tab(browser_profile.effective_port(), tid);
            },
            |tab, sess, same_warm, signed_in, emit| {
                prepare_tab(
                    store,
                    tab,
                    account,
                    sess,
                    request,
                    same_warm,
                    self.allow_anonymous && !signed_in,
                    emit,
                )
            },
        )?;
        let prompt = crate::protocol::prompt(request)?;
        emit(
            "prompt_size",
            json!({"chars":prompt.chars().count(),"tool_contract_omitted":request.omit_tool_contract}),
        )?;
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        emit(
            "submitted",
            json!({"session_id":session.id,"chars":prompt.chars().count()}),
        )?;
        let result = stream_turn(
            &mut tab,
            browser_profile.effective_port(),
            session,
            &prompt,
            emit,
        )?;
        session.remote_url = Some(result.chat_url.clone());
        session.remote_turns += 1;
        let (text, tool_calls) = crate::protocol::decode(&result.response, request)?;
        let mut artifacts = Vec::new();
        if request.generate_image {
            emit("downloading", json!({}))?;
            artifacts = capture_media(store, &mut tab, &account.id).map_err(|mut error| {
                error.code = ErrorCode::MediaDownloadFailed;
                error.stage = "download".into();
                error.retry = "download_only".into();
                error
            })?;
        }
        let _ = tab.into_target();
        Ok(TurnResult {
            session_id: session.id.clone(),
            text,
            tool_calls,
            artifacts,
            model: result.model,
            elapsed_ms: start.elapsed().as_millis() as u64,
            usage: None,
            finish_reason: None,
            thoughts: Vec::new(),
            timing: Default::default(),
        })
    }

    fn close_session(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        session: &Session,
    ) -> Result<()> {
        let store = require_store(ctx)?;
        let browser_profile = ctx.browser_for_account(account)?;
        let route = self.account_route(account);
        let pool = ctx.tab_pool_or_ephemeral();
        pool.release_session_tab_for_route(
            store,
            &account.id,
            browser_profile.effective_port(),
            session,
            &route,
        )
    }
}

impl WebProvider for GeminiWebProvider {
    fn info(&self) -> ProviderInfo {
        self.provider_info()
    }

    fn default_login_url(&self) -> Option<&str> {
        Some(browser::GEMINI_APP_URL)
    }

    fn account_route(&self, _account: &Account) -> AccountRoute {
        AccountRoute {
            entry_url: browser::GEMINI_APP_URL.into(),
            usage_url: Some("https://gemini.google.com/usage".into()),
        }
    }

    fn is_login_ready(&self, browser_cfg: &AccountBrowser, cancel: CancelToken) -> Result<bool> {
        self.is_login_ready_with_identity(browser_cfg, cancel)
            .map(|(ready, _)| ready)
    }

    fn is_login_ready_with_identity(
        &self,
        browser_cfg: &AccountBrowser,
        cancel: CancelToken,
    ) -> Result<(bool, Option<String>)> {
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        if browser_cfg.driver == BrowserDriverMode::Gui {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "provider",
                "gemini-web chat adapter currently requires driver=\"cdp\" (GUI-only web-chat adapter not implemented yet)",
            ));
        }
        let port = browser_cfg.effective_port();
        let Some(meta) = browser::inspect_running_cdp(port) else {
            return Ok((false, None));
        };
        if !meta.matches_browser(browser_cfg) {
            return Ok((false, None));
        }
        let targets = browser::list_targets(port).map_err(|e| ServiceError::backend(e, false))?;
        // The tab opened for login may navigate through accounts.google.com. Wait
        // until it returns to Gemini; never inject a script into the sign-in form.
        for target in targets
            .into_iter()
            .filter(|target| {
                target.target_type == "page" && crate::gemini::is_gemini_page_url(&target.url)
            })
            .take(4)
        {
            cancel
                .check()
                .map_err(|e| ServiceError::backend(e, false))?;
            let path = browser::ws_path_from_url(&target.ws_url).map_err(ServiceError::invalid)?;
            let mut cdp =
                CdpClient::connect(port, &path).map_err(|e| ServiceError::backend(e, false))?;
            cdp.set_control(cancel.clone(), Instant::now() + Duration::from_secs(2));
            let result = match cdp.call(
                "Runtime.evaluate",
                json!({
                    "expression": format!(
                        "location.origin === 'https://gemini.google.com' ? ({})({}) : null",
                        crate::adapter::script_for(DEFAULT_PROVIDER_ID, "driver.js")
                            .map_err(ServiceError::invalid)?,
                        json!({"op":"probe"})
                    ),
                    "returnByValue": true,
                    "awaitPromise": true,
                    "timeout": 2000
                }),
            ) {
                Ok(r) => r,
                Err(e) if crate::gemini::is_nav_context_error(&e) => continue,
                Err(e) => return Err(ServiceError::backend(e, false)),
            };
            let value = &result["result"]["value"];
            if result.get("exceptionDetails").is_none() && authenticated(value) {
                let identity = value["identity"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                return Ok((true, identity));
            }
        }
        Ok((false, None))
    }

    fn read_usage(
        &self,
        ctx: &ProviderContext<'_>,
        browser_cfg: &AccountBrowser,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<WebUsageReport> {
        cancel
            .check()
            .map_err(|e| ServiceError::backend(e, false))?;
        let route = self.account_route(account);
        let usage_url = route
            .usage_url
            .as_deref()
            .unwrap_or("https://gemini.google.com/usage");
        let opts = browser::LaunchOptions::headless_browser(browser_cfg, &route.entry_url);
        let host = browser::ensure_browser(&opts).map_err(|e| ServiceError::backend(e, false))?;
        let pool = ctx.tab_pool_or_ephemeral();
        let mut tab = crate::gemini::SystemGeminiTab::acquire_for_route(
            ctx.store,
            Some(&pool),
            &account.id,
            host.port,
            &route,
            usage_url,
        )
        .map_err(|e| ServiceError::backend(e, false))?;
        let deadline = Instant::now() + WEB_USAGE_TIMEOUT;
        if !tab.created_new {
            crate::gemini::navigate_tab_commit(
                host.port,
                &tab.target,
                usage_url,
                &cancel,
                deadline,
            )
            .map_err(|message| {
                let mut error = ServiceError::backend(message, false);
                error.stage = "usage".into();
                error
            })?;
        }
        let result = crate::gemini::read_web_usage_with_identity(
            host.port,
            tab.target.clone(),
            cancel.clone(),
            deadline,
        );
        let keep_warm = if tab.keep_persistent || !tab.created_new {
            true
        } else {
            browser::list_targets(host.port).is_ok_and(|targets| {
                !targets.iter().any(|t| {
                    t.id != tab.target.id
                        && t.target_type == "page"
                        && crate::gemini::is_reusable_gemini_url(&t.url)
                })
            })
        };
        if keep_warm && !cancel.is_cancelled() {
            tab.keep_persistent = true;
            let return_deadline = Instant::now() + Duration::from_secs(4);
            let _ = crate::gemini::navigate_tab_commit(
                host.port,
                &tab.target,
                &route.entry_url,
                &cancel,
                return_deadline,
            );
        }
        drop(tab);
        let (value, observed_identity) = result.map_err(|message| {
            let mut error = ServiceError::backend(message, false);
            error.stage = "usage".into();
            error
        })?;
        crate::account::verify_single_identity(ctx.store, account, observed_identity.as_deref())?;
        if !value.is_object() {
            return Err(ServiceError::new(
                ErrorCode::UiContractChanged,
                "usage",
                "UI contract changed: usage page did not return an account usage report",
            ));
        }
        let mut report: WebUsageReport =
            serde_json::from_value(value).map_err(ServiceError::storage)?;
        report.account_id = account.id.clone();
        report.checked_at = now_ms();
        Ok(report)
    }

    fn clear_web_history(
        &self,
        ctx: &ProviderContext<'_>,
        browser_cfg: &AccountBrowser,
        account: &Account,
        cancel: CancelToken,
        progress: &mut dyn FnMut(&str, u32) -> Result<()>,
    ) -> Result<u32> {
        crate::gemini::clear_web_history_with_store(
            ctx.store,
            ctx.tab_pool,
            browser_cfg,
            account,
            cancel,
            progress,
        )
    }

    fn delete_conversation(
        &self,
        ctx: &ProviderContext<'_>,
        browser_cfg: &AccountBrowser,
        account: &Account,
        session: &Session,
        cancel: CancelToken,
    ) -> Result<()> {
        crate::gemini::delete_web_conversation_with_store(
            ctx.store,
            ctx.tab_pool,
            browser_cfg,
            account,
            session,
            cancel,
        )
    }

    fn recover_media(
        &self,
        ctx: &ProviderContext<'_>,
        browser_cfg: &AccountBrowser,
        account: &Account,
        session: &Session,
    ) -> Result<Vec<String>> {
        let store = require_store(ctx)?;
        let route = self.account_route(account);
        let port = browser_cfg.effective_port();
        let owned = crate::tab_pool::owned_media_target(
            store,
            session,
            browser::list_targets(port).unwrap_or_default(),
        )?;
        let (target, created) = if let Some(target) = owned {
            (target, false)
        } else {
            let url = session
                .remote_url
                .as_deref()
                .ok_or_else(|| ServiceError::invalid("no saved remote conversation"))?;
            let parsed = crate::url_lite::Url::parse(url).map_err(ServiceError::storage)?;
            if !crate::gemini::is_gemini_origin(&parsed) || !crate::gemini::url_has_chat_id(url) {
                return Err(ServiceError::invalid(
                    "this temporary or unsaved conversation cannot be reopened",
                ));
            }
            (
                browser::create_tab(port, url).map_err(|e| ServiceError::backend(e, false))?,
                true,
            )
        };
        let _close = browser::CloseTabGuard {
            port,
            target_id: created.then(|| target.id.clone()),
        };
        let mut tab = GeminiTab::attach_with_home_url(
            port,
            target,
            &route.entry_url,
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(30),
            true,
        )
        .map_err(|e| ServiceError::backend(e, false))?;
        tab.set_input_lock(ctx.input_lock.cloned());
        verify_probe_identity(Some(store), account, tab.initial_probe())?;
        tab.wait_owned_response(session.remote_turns)
            .map_err(|e| ServiceError::backend(e, false))?;
        capture_media(store, &mut tab, &account.id)
    }
}

pub(crate) fn verify_probe_identity(
    store: Option<&Store>,
    account: &Account,
    probe: &Value,
) -> Result<()> {
    crate::account::verify_single_identity(store, account, probe["identity"].as_str())
}

fn require_store<'a>(ctx: &ProviderContext<'a>) -> Result<&'a Store> {
    ctx.store.ok_or_else(|| {
        ServiceError::new(
            ErrorCode::Internal,
            "provider",
            "provider operation requires persistent store context",
        )
    })
}

pub(crate) fn authenticated(value: &Value) -> bool {
    value["url"]
        .as_str()
        .is_some_and(crate::gemini::is_gemini_page_url)
        && value["signed_in"] == true
        && value["editor"] == true
        && value["verification"] == false
}

pub(crate) fn model_discovery_error(
    message: String,
    stage: &str,
    deadline: Instant,
) -> ServiceError {
    let mut error = ServiceError::backend(message, false);
    error.stage = stage.into();
    if error.code == ErrorCode::DeadlineExceeded {
        let condition = if stage == "prepare" {
            "Browser editor/model controls were not ready"
        } else {
            "Model discovery did not finish"
        };
        error.message = if Instant::now() >= deadline {
            format!(
                "{condition} within {} seconds: {}",
                MODEL_DISCOVERY_TIMEOUT.as_secs(),
                error.message
            )
        } else {
            format!(
                "{condition}; a browser operation timed out: {}",
                error.message
            )
        };
    } else if stage == "models" && error.code != ErrorCode::Cancelled {
        error.code = ErrorCode::UiContractChanged;
        error.retry = "after_adapter_update".into();
    }
    error
}

pub(crate) fn unique_model_aliases(catalog: Option<&Value>, query: &str) -> Vec<String> {
    let Some(models) = catalog.and_then(|c| c["models"].as_array()) else {
        return vec![query.to_owned()];
    };
    let Some(idx) = models.iter().position(|m| {
        m["mode_id"].as_str() == Some(query)
            || m["label"].as_str() == Some(query)
            || m["sublabel"].as_str() == Some(query)
    }) else {
        return vec![query.to_owned()];
    };
    let other_norms: std::collections::HashSet<String> = models
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != idx)
        .flat_map(|(_, m)| {
            ["mode_id", "label", "sublabel"]
                .into_iter()
                .filter_map(|k| m[k].as_str())
                .map(crate::gemini::normalize_model_label)
        })
        .filter(|s| !s.is_empty())
        .collect();
    let mut out = Vec::new();
    for field in ["mode_id", "label", "sublabel"] {
        if let Some(val) = models[idx][field]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let norm = crate::gemini::normalize_model_label(val);
            if !other_norms.contains(&norm) && !out.iter().any(|existing| existing == val) {
                out.push(val.to_owned());
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn acquire_tab(
    store: &Store,
    tab_pool: &Arc<crate::tab_pool::TabPool>,
    browser_cfg: &AccountBrowser,
    account: &Account,
    route: &AccountRoute,
    input_lock: Option<Arc<Mutex<()>>>,
    session: &mut Session,
    request: &TurnRequest,
    cancel: &CancelToken,
    deadline: Instant,
    emit: Emit<'_>,
) -> Result<(GeminiTab, bool, bool)> {
    let opts = browser::LaunchOptions::headless_browser(browser_cfg, &route.entry_url);
    let host = browser::ensure_browser(&opts).map_err(|e| ServiceError::backend(e, false))?;
    let other_owned: std::collections::HashSet<String> = store
        .list::<Session>("local", "session")
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.id != session.id && !s.is_inactive())
        .filter_map(|s| s.target_id)
        .collect();
    let owned = session
        .target_id
        .as_ref()
        .filter(|id| !other_owned.contains(*id))
        .and_then(|id| {
            browser::list_targets(host.port)
                .ok()?
                .into_iter()
                .find(|t| &t.id == id)
        });
    let continuing = session.remote_turns > 0 || session.target_id.is_some();
    let mut same_warm_tab = false;
    let (target, mode, reused) = if let Some(target) = owned {
        emit(
            "browser_stage",
            json!({"stage":"checking_tab","detail":format!("verifying owned tab {}", target.id)}),
        )?;
        let mut navigated = false;
        if let Some(expected) = &session.remote_url {
            let expected_url =
                crate::url_lite::Url::parse(expected).map_err(ServiceError::storage)?;
            let current_url =
                crate::url_lite::Url::parse(&target.url).map_err(ServiceError::storage)?;
            if expected_url.host_str() != current_url.host_str()
                || expected_url.path() != current_url.path()
            {
                if session.mode == SessionMode::Chat {
                    emit(
                        "browser_stage",
                        json!({"stage":"navigating_tab","detail":"restoring saved Gemini conversation URL"}),
                    )?;
                    crate::gemini::navigate_tab_commit(
                        host.port, &target, expected, cancel, deadline,
                    )
                    .map_err(|e| ServiceError::backend(e, false))?;
                    navigated = true;
                } else {
                    return Err(super::invalidate_unavailable_session(
                        store,
                        session,
                        |_| Ok(()),
                        "owned tab navigated to another conversation; start a new session",
                    ));
                }
            }
        }
        same_warm_tab = !navigated;
        (target, ChatSessionMode::Continue, false)
    } else if continuing {
        if session.mode == SessionMode::Chat {
            if let Some(remote_url) = session.remote_url.clone() {
                emit(
                    "browser_stage",
                    json!({"stage":"navigating_tab","detail":"acquiring tab & opening saved Gemini chat"}),
                )?;
                let (target, _) = tab_pool.acquire_session_tab_for_route(
                    store,
                    &account.id,
                    host.port,
                    &session.id,
                    &SessionMode::Chat,
                    route,
                )?;
                crate::gemini::navigate_tab_commit(
                    host.port,
                    &target,
                    &remote_url,
                    cancel,
                    deadline,
                )
                .map_err(|e| ServiceError::backend(e, false))?;
                (target, ChatSessionMode::Continue, false)
            } else {
                return Err(super::invalidate_unavailable_session(
                    store,
                    session,
                    |_| Ok(()),
                    "owned browser tab is gone; start a new session",
                ));
            }
        } else {
            return Err(super::invalidate_unavailable_session(
                store,
                session,
                |_| Ok(()),
                "owned browser tab is gone; start a new session",
            ));
        }
    } else {
        emit(
            "browser_stage",
            json!({"stage":"acquiring_tab","detail":format!("opening {:?} Gemini tab", request.mode)}),
        )?;
        let mode = if request.mode == SessionMode::Temporary {
            ChatSessionMode::TempChat
        } else {
            ChatSessionMode::NewChat
        };
        let (target, reused) = tab_pool.acquire_session_tab_for_route(
            store,
            &account.id,
            host.port,
            &session.id,
            &request.mode,
            route,
        )?;
        (target, mode, reused)
    };
    session.target_id = Some(target.id.clone());
    store.put("local", "session", &session.id, session)?;
    let mut on_stage = |stage: &str, detail: &str| {
        let _ = emit("browser_stage", json!({"stage": stage, "detail": detail}));
    };
    let mut tab = if reused {
        GeminiTab::attach_reused_with_home_url_and_stage(
            host.port,
            target,
            &route.entry_url,
            mode,
            cancel.clone(),
            deadline,
            request.generate_image,
            input_lock.clone(),
            &mut on_stage,
        )
    } else {
        GeminiTab::attach_with_home_url_and_stage(
            host.port,
            target,
            &route.entry_url,
            mode,
            cancel.clone(),
            deadline,
            request.generate_image,
            input_lock.clone(),
            &mut on_stage,
        )
    }
    .map_err(|e| ServiceError::backend(e, false))?;
    tab.set_control(cancel.clone(), deadline);
    let is_continue = mode == ChatSessionMode::Continue;
    Ok((tab, is_continue, is_continue && same_warm_tab))
}

#[allow(clippy::too_many_arguments)]
fn prepare_tab(
    store: &Store,
    tab: &mut GeminiTab,
    account: &Account,
    session: &Session,
    request: &TurnRequest,
    same_warm_tab: bool,
    allow_anonymous_fallback: bool,
    emit: Emit<'_>,
) -> Result<()> {
    let initial_probe = tab.initial_probe().clone();
    let mut requested_model = request.model.as_deref().filter(|m| {
        *m != DEFAULT_MODEL_ID
            && !is_gateway_default_model(m)
            && (!same_warm_tab || session.model.as_deref() != Some(*m))
    });
    let mut requested_thinking = request
        .thinking
        .as_deref()
        .filter(|t| !same_warm_tab || session.thinking.as_deref() != Some(*t));
    if let Some(model_query) = requested_model {
        let catalog = store.model_catalog(&account.id).ok();
        let aliases = unique_model_aliases(catalog.as_ref(), model_query);
        if crate::gemini::probe_matches_model_aliases(&initial_probe, &aliases) {
            requested_model = None;
        }
    }
    if let Some(thinking_query) = requested_thinking {
        if crate::gemini::probe_matches_thinking(&initial_probe, thinking_query) {
            requested_thinking = None;
        }
    }
    let changed_selection = requested_model.is_some() || requested_thinking.is_some();
    if changed_selection {
        emit(
            "browser_stage",
            json!({
                "stage": "selecting_model",
                "detail": format!(
                    "model={} thinking={}",
                    requested_model.unwrap_or("keep"),
                    requested_thinking.unwrap_or("keep")
                )
            }),
        )?;
    }
    let selection_applied = super::select_model_or_fallback(
        allow_anonymous_fallback,
        requested_model,
        requested_thinking,
        emit,
        |m, t| tab.select_model_and_thinking(m, t),
    )?;
    let model = if selection_applied {
        tab.current_model()
            .map_err(|e| ServiceError::backend(e, false))?
    } else {
        initial_probe["model"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| tab.current_model().ok().flatten())
    };
    store.put(
        &account.id,
        "runtime",
        "selection",
        &json!({"model":model,"at":now_ms()}),
    )?;
    emit("model_info", json!({"model":model}))?;
    let upload_root = store.root().join("uploads").join(id("turn"));
    let _cleanup = TempDirGuard::new(upload_root.clone())?;
    let files = crate::provider::export_turn_artifacts(store, &account.id, request, &upload_root)?;
    if !files.is_empty() {
        emit("uploading", json!({"count":files.len()}))?;
        tab.attach_files(&files, None::<&mut fn(&crate::gemini::AttachmentProgress)>)
            .map_err(|e| ServiceError::new(ErrorCode::UploadFailed, "upload", e))?;
    }
    Ok(())
}

fn stream_turn(
    tab: &mut GeminiTab,
    browser_port: u16,
    session: &mut Session,
    prompt: &str,
    emit: Emit<'_>,
) -> Result<crate::gemini::AskResult> {
    let mut emit_error = None;
    let result = {
        let mut on_stream = |update: crate::gemini::StreamUpdate<'_>| {
            if emit_error.is_some() {
                return;
            }
            let res = match update {
                crate::gemini::StreamUpdate::Delta(text) => {
                    emit("text_delta", json!({"text": text}))
                }
                crate::gemini::StreamUpdate::Thinking {
                    summary,
                    elapsed_secs,
                } => {
                    let clean_summary = summary.trim();
                    let detail = if clean_summary.is_empty()
                        || clean_summary.eq_ignore_ascii_case("Thinking...")
                    {
                        format!("Gemini Web thinking ({elapsed_secs}s)")
                    } else {
                        format!("Gemini Web thinking ({elapsed_secs}s): {clean_summary}")
                    };
                    emit(
                        "browser_stage",
                        json!({
                            "stage": "thinking",
                            "detail": detail,
                            "summary": clean_summary,
                            "elapsed_secs": elapsed_secs,
                        }),
                    )
                }
                crate::gemini::StreamUpdate::Answering { chars } => emit(
                    "browser_stage",
                    json!({
                        "stage": "generating",
                        "detail": format!("Gemini Web responding ({chars}c)"),
                        "chars": chars,
                    }),
                ),
            };
            if let Err(e) = res {
                emit_error = Some(e);
            }
        };
        tab.ask_with_stream(prompt, Some(&mut on_stream))
    };
    let result = match result {
        Ok(result) => result,
        Err(e) => {
            let err = ServiceError::backend(e, true);
            session.state = SessionState::OutcomeUnknown;
            if matches!(
                err.code,
                ErrorCode::Cancelled
                    | ErrorCode::DeadlineExceeded
                    | ErrorCode::SubmissionOutcomeUnknown
            ) {
                if let Some(target) = &session.target_id {
                    let _ = GeminiTab::stop_owned(browser_port, target);
                }
            }
            return Err(err);
        }
    };
    if let Some(e) = emit_error {
        return Err(e);
    }
    Ok(result)
}

fn capture_media(store: &Store, tab: &mut GeminiTab, account: &str) -> Result<Vec<String>> {
    let root = store.root().join("media").join(id("download"));
    let _cleanup = TempDirGuard::new(root.clone())?;
    let paths = tab
        .download_generated_media(&root)
        .map_err(|e| ServiceError::new(ErrorCode::MediaDownloadFailed, "download", e))?;
    let mut artifacts = Vec::new();
    for path in paths {
        let bytes = std::fs::read(&path).map_err(ServiceError::storage)?;
        let mime = crate::artifact_mime::sniff_mime(&bytes)
            .filter(|m| m.starts_with("image/"))
            .unwrap_or("image/webp");
        let name = Path::new(&path)
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        artifacts.push(
            store
                .artifact(account, &name, mime, &bytes, "generated")?
                .id,
        );
    }
    Ok(artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_model_aliases_matches_labels_and_drops_ambiguous_names() {
        let catalog = json!({
            "models": [
                {"mode_id": "56fdd199312815e2", "label": "Fast mode", "sublabel": "Gemini 2.5 Flash"},
                {"mode_id": "e051ce1aa80aa576", "label": "Pro", "sublabel": "Gemini 2.5 Pro"},
                {"mode_id": "legacy-pro", "label": "Pro", "sublabel": "2.5 Pro Legacy"}
            ]
        });
        assert_eq!(
            unique_model_aliases(Some(&catalog), "56fdd199312815e2"),
            vec![
                "56fdd199312815e2".to_string(),
                "Fast mode".to_string(),
                "Gemini 2.5 Flash".to_string()
            ]
        );
        assert_eq!(
            unique_model_aliases(Some(&catalog), "e051ce1aa80aa576"),
            vec!["e051ce1aa80aa576".to_string(), "Gemini 2.5 Pro".to_string()]
        );
        assert_eq!(unique_model_aliases(None, "Fast"), vec!["Fast".to_string()]);
    }

    #[test]
    fn catalog_deadline_names_the_waited_condition_without_hiding_cancellation() {
        let elapsed = Instant::now();
        let error = model_discovery_error("deadline exceeded".into(), "prepare", elapsed);
        assert_eq!(error.code, ErrorCode::DeadlineExceeded);
        assert_eq!(error.stage, "prepare");
        assert!(error.message.contains("editor/model controls"));
        assert!(error.message.contains("within 120 seconds"));

        let error = model_discovery_error("deadline exceeded".into(), "models", elapsed);
        assert_eq!(error.code, ErrorCode::DeadlineExceeded);
        assert_eq!(error.stage, "models");
        assert!(error.message.contains("Model discovery did not finish"));

        let early = model_discovery_error(
            "CDP deadline exceeded".into(),
            "prepare",
            Instant::now() + MODEL_DISCOVERY_TIMEOUT,
        );
        assert!(early.message.contains("browser operation timed out"));
        assert!(!early.message.contains("within 120 seconds"));

        let cancelled = model_discovery_error("cancelled".into(), "models", elapsed);
        assert_eq!(cancelled.code, ErrorCode::Cancelled);
        assert_eq!(cancelled.message, "cancelled");
    }

    #[test]
    fn authentication_requires_gemini_origin_and_no_verification_challenge() {
        let good = json!({"url":"https://gemini.google.com/app", "signed_in":true,"editor":true,"models":false,"verification":false});
        assert!(authenticated(&good));
        for (key, value) in [
            ("url", json!("https://accounts.google.com/")),
            ("url", json!("https://gemini.google.com.example.invalid/")),
            ("signed_in", json!(false)),
            ("editor", json!(false)),
            ("verification", json!(true)),
        ] {
            let mut bad = good.clone();
            bad[key] = value;
            assert!(!authenticated(&bad));
        }
    }
}
