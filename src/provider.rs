//! Provider abstraction and runtime provider registry.
//!
//! Each provider encapsulates:
//! - Turn execution (`generate`, `close_session`, `delete_conversation`, `recover_media`, `clear_web_history`)
//! - Account lifecycle (`default_login_url`, `is_login_ready`, `discover_models`, `read_usage`)
//! - Declared metadata and capabilities (`ProviderInfo`, `ProviderCapabilities`)
//!
//! New providers can be added in two ways:
//! 1. Implement `Provider` in Rust and register it at startup or runtime via `ProviderRegistry::register`.
//! 2. Supply a declarative `ProviderManifest` (via `<VOLVOXCODE_HOME>/providers/<id>/provider.json`
//!    or `ProviderService/UpsertProvider`) backed by `ManifestWebProvider`.

pub mod api;
pub(crate) mod bundled;
pub mod gemini;
pub mod manifest;
pub mod registry;

pub use api::{AnthropicApiProvider, ApiProvider, GeminiApiProvider, OpenAiCompatProvider};
pub use gemini::GeminiWebProvider;
pub use manifest::{
    AnthropicApiConfig, GeminiApiConfig, ManifestWebProvider, OpenAiCompatConfig,
    OpenAiCompatDialect, ProviderManifest,
};
pub use registry::ProviderRegistry;

use crate::{agent::CancelToken, domain::*, secrets::SecretStore, service::Emit, store::Store};
use serde::{Deserialize, Serialize};

pub const DEFAULT_PROVIDER_ID: &str = "gemini-web";
pub const DEFAULT_INLINE_PROMPT_CHARS: u32 = 8_000;

pub const fn default_inline_prompt_chars() -> u32 {
    DEFAULT_INLINE_PROMPT_CHARS
}

pub fn validate_provider_id(id: &str) -> Result<()> {
    let valid = !id.is_empty()
        && id.len() <= 64
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'));
    if valid {
        Ok(())
    } else {
        Err(ServiceError::invalid(
            "provider ID must be 1..=64 chars of [a-z0-9_-] starting with [a-z0-9]",
        ))
    }
}

pub fn suggest_account_id(provider_id: &str, existing_ids: &[&str]) -> String {
    let base = provider_id
        .strip_suffix("-web")
        .filter(|s| !s.is_empty())
        .unwrap_or(provider_id);
    if !existing_ids.contains(&base) {
        return base.to_owned();
    }
    if provider_id != base && !existing_ids.contains(&provider_id) {
        return provider_id.to_owned();
    }
    for index in 2usize.. {
        let candidate = format!("{base}-{index}");
        if !existing_ids.contains(&candidate.as_str()) {
            return candidate;
        }
    }
    unreachable!()
}

pub fn suggest_account_id_for_identity(
    provider_id: &str,
    identity: &str,
    existing_ids: &[&str],
) -> String {
    let provider_short = provider_id
        .strip_suffix("-web")
        .filter(|s| !s.is_empty())
        .unwrap_or(provider_id);
    let localpart = identity.trim().split('@').next().unwrap_or("");
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in localpart.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= 40 {
            break;
        }
    }
    let slug = slug.trim_matches('-');
    let base = if slug.is_empty() {
        provider_short.to_owned()
    } else {
        format!("{provider_short}-{slug}")
    };
    if !existing_ids.contains(&base.as_str()) {
        return base;
    }
    for index in 2usize.. {
        let candidate = format!("{base}-{index}");
        if !existing_ids.contains(&candidate.as_str()) {
            return candidate;
        }
    }
    unreachable!()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ProviderCapabilities {
    pub browser_auth: bool,
    pub temporary_sessions: bool,
    pub file_uploads: bool,
    pub image_generation: bool,
    pub web_usage: bool,
    pub web_history_cleanup: bool,
    pub native_tools: bool,
    pub streaming: bool,
    pub vision: bool,
    pub reasoning: bool,
    pub prompt_file_transport: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TestProviderReport {
    pub ok: bool,
    pub latency_ms: u64,
    pub discovered_models: Vec<String>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRoute {
    /// Entry URL for creating new tabs and resetting to home.
    pub entry_url: String,
    /// Usage page URL, if supported.
    pub usage_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub transport: ProviderTransport,
    pub kind: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub default_model: String,
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
    #[serde(default)]
    pub auth_mode: AuthMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Maximum characters kept in the browser editor on follow-up agent turns.
    /// Zero attaches every nonempty follow-up; the first prompt is always attached.
    #[serde(default = "default_inline_prompt_chars")]
    pub inline_prompt_chars: u32,
    #[serde(default)]
    pub allow_anonymous: bool,
}

impl ProviderInfo {
    pub fn adapter_id(&self) -> String {
        format!("{}/{}", self.id, self.version)
    }
}

pub struct ProviderContext<'a> {
    pub store: Option<&'a Store>,
    pub secrets: Option<&'a SecretStore>,
    pub inline_secret: Option<&'a crate::secrets::AccountSecret>,
    pub input_lock: Option<&'a std::sync::Arc<std::sync::Mutex<()>>>,
}

impl<'a> ProviderContext<'a> {
    pub fn with_store(store: &'a Store) -> Self {
        Self {
            store: Some(store),
            secrets: None,
            inline_secret: None,
            input_lock: None,
        }
    }

    pub fn with_store_and_secrets(store: &'a Store, secrets: &'a SecretStore) -> Self {
        Self {
            store: Some(store),
            secrets: Some(secrets),
            inline_secret: None,
            input_lock: None,
        }
    }

    pub fn with_inline_secret(
        store: &'a Store,
        secrets: &'a SecretStore,
        inline_secret: &'a crate::secrets::AccountSecret,
    ) -> Self {
        Self {
            store: Some(store),
            secrets: Some(secrets),
            inline_secret: Some(inline_secret),
            input_lock: None,
        }
    }

    pub fn with_store_and_input_lock(
        store: &'a Store,
        input_lock: &'a std::sync::Arc<std::sync::Mutex<()>>,
    ) -> Self {
        Self {
            store: Some(store),
            secrets: None,
            inline_secret: None,
            input_lock: Some(input_lock),
        }
    }

    pub fn with_all(
        store: &'a Store,
        secrets: &'a SecretStore,
        input_lock: &'a std::sync::Arc<std::sync::Mutex<()>>,
    ) -> Self {
        Self {
            store: Some(store),
            secrets: Some(secrets),
            inline_secret: None,
            input_lock: Some(input_lock),
        }
    }

    pub fn stateless() -> Self {
        Self {
            store: None,
            secrets: None,
            inline_secret: None,
            input_lock: None,
        }
    }

    pub fn browser_for_account(&self, account: &Account) -> Result<AccountBrowser> {
        if let Some(browser) = &account.browser {
            if browser.port > 0 {
                return Ok(browser.clone());
            }
        }
        let Some(store) = self.store else {
            return Ok(AccountBrowser::managed(
                &account.id,
                crate::browser_host::DEFAULT_CDP_PORT,
            ));
        };
        crate::account::ensure_account_browser(store, &account.id)
    }
}

pub trait Provider: Send + Sync + 'static {
    fn info(&self) -> ProviderInfo;

    fn adapter_id(&self) -> String {
        self.info().adapter_id()
    }

    fn discover_models(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<ModelCatalogRecord>;

    #[allow(clippy::too_many_arguments)]
    fn generate(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        session: &mut Session,
        request: &TurnRequest,
        cancel: CancelToken,
        emit: Emit<'_>,
    ) -> Result<TurnResult>;

    fn close_session(
        &self,
        _ctx: &ProviderContext<'_>,
        _account: &Account,
        _session: &Session,
    ) -> Result<()> {
        Ok(())
    }

    fn as_api(&self) -> Option<&dyn ApiProvider> {
        None
    }

    fn as_web(&self) -> Option<&dyn WebProvider> {
        None
    }

    fn on_register(&self) -> Result<()> {
        Ok(())
    }

    fn on_unregister(&self) {}
}

pub trait WebProvider: Send + Sync {
    fn info(&self) -> ProviderInfo;

    fn default_login_url(&self) -> Option<&str> {
        None
    }

    /// Compute the fixed routing URLs for an account.
    fn account_route(&self, _account: &Account) -> AccountRoute {
        AccountRoute {
            entry_url: self.info().endpoint.unwrap_or_else(|| "about:blank".into()),
            usage_url: None,
        }
    }

    fn is_login_ready(&self, _browser: &AccountBrowser, _cancel: CancelToken) -> Result<bool> {
        Ok(false)
    }

    /// Check whether the login page is authenticated and ready, optionally returning the
    /// observed signed-in identity (e.g. email) for single-identity verification.
    fn is_login_ready_with_identity(
        &self,
        browser: &AccountBrowser,
        cancel: CancelToken,
    ) -> Result<(bool, Option<String>)> {
        self.is_login_ready(browser, cancel)
            .map(|ready| (ready, None))
    }

    fn delete_conversation(
        &self,
        _ctx: &ProviderContext<'_>,
        _browser: &AccountBrowser,
        _account: &Account,
        _session: &Session,
        _cancel: CancelToken,
    ) -> Result<()> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "chat_cleanup",
            format!(
                "provider '{}' cannot delete remote conversations",
                self.info().id
            ),
        ))
    }

    fn recover_media(
        &self,
        _ctx: &ProviderContext<'_>,
        _browser: &AccountBrowser,
        _account: &Account,
        _session: &Session,
    ) -> Result<Vec<String>> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "download",
            format!(
                "provider '{}' does not support media recovery",
                self.info().id
            ),
        ))
    }

    fn clear_web_history(
        &self,
        _ctx: &ProviderContext<'_>,
        _browser: &AccountBrowser,
        _account: &Account,
        _cancel: CancelToken,
        _progress: &mut dyn FnMut(&str, u32) -> Result<()>,
    ) -> Result<u32> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "web_history",
            format!("provider '{}' cannot clear remote history", self.info().id),
        ))
    }

    fn read_usage(
        &self,
        _ctx: &ProviderContext<'_>,
        _browser: &AccountBrowser,
        _account: &Account,
        _cancel: CancelToken,
    ) -> Result<WebUsageReport> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "usage",
            format!(
                "provider '{}' does not expose account usage",
                self.info().id
            ),
        ))
    }
}

/// Enforce sign-in requirements for a web provider unless `allow_anonymous` is enabled.
///
/// Returns `Ok(signed_in)` when execution/discovery may proceed, or `Err(AuthRequired)`
/// when the provider requires an authenticated session.
pub(crate) fn ensure_web_auth(
    initial_probe: &serde_json::Value,
    allow_anonymous: bool,
    expect_signed_in: bool,
    stage: &str,
    auth_required_message: impl FnOnce() -> String,
    check_auth: impl FnOnce() -> std::result::Result<bool, String>,
) -> Result<bool> {
    let signed_in = if initial_probe["signed_in"] == true {
        true
    } else if initial_probe["signed_out"] == true && !expect_signed_in {
        false
    } else {
        check_auth().map_err(|e| ServiceError::backend(e, false))?
    };
    let can_use_anonymous = allow_anonymous && initial_probe["editor"] == true;
    if !signed_in && !can_use_anonymous {
        return Err(ServiceError::new(
            ErrorCode::AuthRequired,
            stage,
            auth_required_message(),
        ));
    }
    Ok(signed_in)
}

fn is_fatal_model_selection_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("cancel")
        || lower.contains("verification")
        || lower.contains("deadline")
        || lower.contains("timed out")
        || lower.contains("disconnect")
        || lower.contains("invalidated")
        || lower.contains("target closed")
        || lower.contains("connection closed")
        || lower.contains("session closed")
        || lower.contains("socket closed")
}

/// Attempt model/thinking selection; when running anonymously (`allow_anonymous && !signed_in`),
/// gracefully fall back to the provider's default on selection failure and emit a warning
/// instead of aborting the turn. Returns `Ok(selection_applied)`.
pub(crate) fn select_model_or_fallback(
    allow_anonymous_fallback: bool,
    requested_model: Option<&str>,
    requested_thinking: Option<&str>,
    emit: crate::service::Emit<'_>,
    select: impl FnOnce(Option<&str>, Option<&str>) -> std::result::Result<(), String>,
) -> Result<bool> {
    let changed = requested_model.is_some() || requested_thinking.is_some();
    match select(requested_model, requested_thinking) {
        Ok(()) => Ok(changed),
        Err(err) if allow_anonymous_fallback && !is_fatal_model_selection_error(&err) => {
            let _ = emit(
                "warning",
                serde_json::json!({
                    "message": format!(
                        "Anonymous session: model/thinking selection unavailable ({err}); continuing with default."
                    )
                }),
            );
            Ok(false)
        }
        Err(err) => Err(ServiceError::backend(err, false)),
    }
}

/// Mark a pre-submit unavailable session as `SessionState::Invalidated`, detach its tab handle,
/// optionally release the tab back to the pool, and return `ErrorCode::SessionUnavailable`.
pub(crate) fn invalidate_unavailable_session(
    store: &Store,
    session: &mut Session,
    release_tab: impl FnOnce(&Session) -> Result<()>,
    reason: impl Into<String>,
) -> ServiceError {
    session.state = SessionState::Invalidated;
    let _ = store.put("local", "session", &session.id, session);
    let _ = release_tab(session);
    session.target_id = None;
    let _ = store.put("local", "session", &session.id, session);
    ServiceError::session_unavailable("resume", reason)
}

/// Verify that a continued browser tab still has the exact expected number of prior responses.
///
/// For `SessionMode::Temporary`, a mismatch indicates the tab was reset or externally modified
/// (e.g. Chrome Memory Saver reload) before submission: release the tab back to the pool, mark
/// the session `SessionState::Invalidated`, and return `ErrorCode::SessionUnavailable` so callers
/// can fall back cleanly without poisoning account health (`adapter_error`) or falsely signaling
/// unknown submission outcome.
pub(crate) fn verify_continued_session_turns(
    store: &Store,
    probe_response_count: Option<u64>,
    session: &mut Session,
    verify_fallback: impl FnOnce(u64) -> std::result::Result<(), String>,
    release_temp_tab: impl FnOnce(&Session) -> Result<()>,
) -> Result<Option<(u64, u64)>> {
    let mut reconciled = None;
    let count_mismatch = if let Some(count) = probe_response_count {
        if count == session.remote_turns {
            false
        } else if count > session.remote_turns
            || (session.mode != SessionMode::Temporary && count > 0)
        {
            // A cancelled/interrupted turn, browser-side interaction, or virtualized/lazy-loaded
            // saved chat (where older turns above the viewport are not yet mounted in the DOM)
            // can yield a different visible response count; reconcile so continuation proceeds.
            let previous = session.remote_turns;
            session.remote_turns = count;
            let _ = store.put("local", "session", &session.id, session);
            reconciled = Some((previous, count));
            false
        } else {
            true
        }
    } else {
        match verify_fallback(session.remote_turns) {
            Ok(()) => false,
            Err(e) if e.contains("owned conversation was modified outside this service") => true,
            Err(e) => return Err(ServiceError::backend(e, false)),
        }
    };
    if !count_mismatch {
        return Ok(reconciled);
    }
    if session.mode == SessionMode::Temporary {
        return Err(invalidate_unavailable_session(
            store,
            session,
            release_temp_tab,
            "session no longer available: temporary browser tab was reset",
        ));
    }
    Err(ServiceError::backend(
        "UI contract changed: owned conversation was modified outside this service".into(),
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn make_session(id: &str, mode: SessionMode) -> Session {
        Session {
            id: id.into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode,
            target_id: Some("tab-1".into()),
            remote_url: Some("https://gemini.google.com/app".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 2,
            last_used: 1,
            reuse_scope: None,
        }
    }

    #[test]
    fn verify_continued_session_turns_releases_and_invalidates_temporary_tab_on_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut session = make_session("temp-1", SessionMode::Temporary);
        store
            .put("local", "session", &session.id, &session)
            .unwrap();

        let released: RefCell<Vec<Option<String>>> = RefCell::new(Vec::new());
        let err = verify_continued_session_turns(
            &store,
            Some(0),
            &mut session,
            |_| unreachable!("probe count was provided"),
            |s| {
                released.borrow_mut().push(s.target_id.clone());
                Ok(())
            },
        )
        .unwrap_err();

        assert_eq!(err.code, ErrorCode::SessionUnavailable);
        assert_eq!(err.stage, "resume");
        assert!(err.message.contains("session no longer available"));
        assert_eq!(released.borrow().as_slice(), &[Some("tab-1".to_string())]);
        assert_eq!(session.state, SessionState::Invalidated);
        assert!(session.target_id.is_none());
        let persisted: Session = store.get("local", "session", "temp-1").unwrap();
        assert_eq!(persisted.state, SessionState::Invalidated);
        assert!(persisted.target_id.is_none());
    }

    #[test]
    fn verify_continued_session_turns_preserves_chat_contract_error_without_releasing() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut session = make_session("chat-1", SessionMode::Chat);
        store
            .put("local", "session", &session.id, &session)
            .unwrap();

        let mut released = false;
        let err = verify_continued_session_turns(
            &store,
            None,
            &mut session,
            |_| Err("owned conversation was modified outside this service".into()),
            |_| {
                released = true;
                Ok(())
            },
        )
        .unwrap_err();

        assert!(!released);
        assert_eq!(session.state, SessionState::Ready);
        assert_eq!(session.target_id.as_deref(), Some("tab-1"));
        assert!(err
            .message
            .contains("owned conversation was modified outside this service"));
    }

    #[test]
    fn verify_continued_session_turns_reconciles_extra_responses_in_saved_chat() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut session = make_session("chat-reconcile", SessionMode::Chat);
        session.state = SessionState::OutcomeUnknown;
        session.remote_turns = 2;
        store
            .put("local", "session", &session.id, &session)
            .unwrap();

        verify_continued_session_turns(
            &store,
            Some(3),
            &mut session,
            |_| unreachable!("probe count was provided"),
            |_| unreachable!("chat tab must not be released"),
        )
        .unwrap();

        assert_eq!(session.remote_turns, 3);
        let persisted: Session = store.get("local", "session", "chat-reconcile").unwrap();
        assert_eq!(persisted.remote_turns, 3);

        // Resumed saved Chat tab where older turns above the viewport are virtualized (0 < count < remote_turns)
        // also reconciles so continuation succeeds.
        let mut virtualized = make_session("chat-virtualized", SessionMode::Chat);
        virtualized.remote_turns = 4;
        store
            .put("local", "session", &virtualized.id, &virtualized)
            .unwrap();
        let reconciled = verify_continued_session_turns(
            &store,
            Some(2),
            &mut virtualized,
            |_| unreachable!("probe count was provided"),
            |_| unreachable!("chat tab must not be released"),
        )
        .unwrap();
        assert_eq!(reconciled, Some((4, 2)));
        assert_eq!(virtualized.remote_turns, 2);

        // Live Temporary tab with an extra response (e.g. after cancellation) also reconciles.
        let mut temp = make_session("temp-reconcile", SessionMode::Temporary);
        temp.state = SessionState::OutcomeUnknown;
        temp.remote_turns = 2;
        store.put("local", "session", &temp.id, &temp).unwrap();
        verify_continued_session_turns(
            &store,
            Some(3),
            &mut temp,
            |_| unreachable!("probe count was provided"),
            |_| unreachable!("live temp tab with extra response must not be released"),
        )
        .unwrap();
        assert_eq!(temp.remote_turns, 3);
    }

    #[test]
    fn ensure_web_auth_respects_allow_anonymous_and_bundled_defaults() {
        let signed_out_guest =
            serde_json::json!({ "signed_in": false, "signed_out": true, "editor": true });
        let signed_out_auth_wall =
            serde_json::json!({ "signed_in": false, "signed_out": true, "editor": false });
        let signed_in_probe =
            serde_json::json!({ "signed_in": true, "signed_out": false, "editor": true });

        // Anonymous allowed with visible guest editor: succeeds without polling check_auth.
        assert!(!ensure_web_auth(
            &signed_out_guest,
            true,
            false,
            "probe",
            || "sign in".into(),
            || unreachable!("signed_out fast path must not poll"),
        )
        .unwrap());

        // Previously signed-in account must verify via check_auth instead of trusting transient signed_out.
        assert!(ensure_web_auth(
            &signed_out_guest,
            true,
            true,
            "probe",
            || "sign in".into(),
            || Ok(true),
        )
        .unwrap());

        // Anonymous allowed, but on a forced login page (editor == false): must return AuthRequired.
        let wall_err = ensure_web_auth(
            &signed_out_auth_wall,
            true,
            false,
            "probe",
            || "sign in required".into(),
            || unreachable!("signed_out fast path must not poll"),
        )
        .unwrap_err();
        assert_eq!(wall_err.code, ErrorCode::AuthRequired);

        // Anonymous disallowed (e.g. claude-web): signed-out probe returns AuthRequired.
        let err = ensure_web_auth(
            &signed_out_guest,
            false,
            false,
            "probe",
            || "sign in required".into(),
            || unreachable!("signed_out fast path must not poll"),
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthRequired);

        // Signed-in probe succeeds regardless of allow_anonymous.
        assert!(ensure_web_auth(
            &signed_in_probe,
            false,
            true,
            "probe",
            || "sign in".into(),
            || unreachable!("signed_in fast path must not poll"),
        )
        .unwrap());

        // Fatal errors (e.g. verification, deadline) must propagate even in anonymous fallback mode,
        // while non-fatal UI errors (e.g. "model menu closed") still fall back cleanly.
        let fatal =
            select_model_or_fallback(true, Some("gpt-5"), None, &mut |_, _| Ok(()), |_, _| {
                Err("verification required".into())
            })
            .unwrap_err();
        assert_eq!(fatal.code, ErrorCode::VerificationRequired);
        let fallback_closed =
            select_model_or_fallback(true, Some("gpt-5"), None, &mut |_, _| Ok(()), |_, _| {
                Err("model menu closed".into())
            })
            .unwrap();
        assert!(!fallback_closed);

        // select_model_or_fallback: anonymous falls back to default with warning; signed-in errors; cancel propagates.
        let mut warnings = Vec::new();
        let applied = select_model_or_fallback(
            true,
            Some("gpt-5"),
            Some("think"),
            &mut |kind, data| {
                if kind == "warning" {
                    warnings.push(data["message"].as_str().unwrap_or("").to_owned());
                }
                Ok(())
            },
            |_, _| Err("model switcher unavailable".into()),
        )
        .unwrap();
        assert!(!applied);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("continuing with default"));

        assert!(select_model_or_fallback(
            false,
            Some("gpt-5"),
            None,
            &mut |_, _| Ok(()),
            |_, _| Err("model switcher unavailable".into()),
        )
        .is_err());

        assert!(
            select_model_or_fallback(true, Some("gpt-5"), None, &mut |_, _| Ok(()), |_, _| Err(
                "cancelled".into()
            ),)
            .is_err()
        );

        // Bundled manifests match provider anonymous policy:
        // chatgpt-web & gemini-web allow anonymous, claude-web requires sign-in.
        let parse = |id: &str| -> ProviderManifest {
            serde_json::from_str(bundled::manifest(id).unwrap()).unwrap()
        };
        assert!(parse("chatgpt-web").allow_anonymous);
        assert!(parse("gemini-web").allow_anonymous);
        assert!(!parse("claude-web").allow_anonymous);
    }
}
