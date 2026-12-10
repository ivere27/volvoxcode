//! API-backed LLM providers (`ApiProvider` trait and shared helpers).

pub mod anthropic;
pub mod gemini;
pub mod http_client;
pub mod openai_compat;
pub mod quota;

pub use anthropic::AnthropicApiProvider;
pub use gemini::GeminiApiProvider;
pub use openai_compat::OpenAiCompatProvider;

use crate::{
    agent::CancelToken,
    domain::*,
    provider::{ProviderCapabilities, ProviderContext, TestProviderReport},
    store::Store,
};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Instant;

/// Tracks non-overlapping thinking and answer stream durations within one provider call.
#[derive(Debug, Default)]
pub struct StreamTimingTracker {
    thought_start: Option<Instant>,
    thought_end: Option<Instant>,
    answer_start: Option<Instant>,
}

impl StreamTimingTracker {
    pub fn on_thought(&mut self) {
        self.thought_start.get_or_insert_with(Instant::now);
    }

    pub fn on_text(&mut self) {
        let now = Instant::now();
        if self.thought_start.is_some() && self.thought_end.is_none() {
            self.thought_end = Some(now);
        }
        self.answer_start.get_or_insert(now);
    }

    pub fn finish(&self) -> StepTiming {
        let now = Instant::now();
        let thinking_ms = self.thought_start.map_or(0, |s| {
            self.thought_end
                .unwrap_or(now)
                .saturating_duration_since(s)
                .as_millis() as u64
        });
        let answer_ms = self
            .answer_start
            .map_or(0, |s| now.saturating_duration_since(s).as_millis() as u64);
        StepTiming {
            thinking_ms,
            answer_ms,
            tools_ms: 0,
        }
    }
}

pub trait ApiProvider: Send + Sync {
    fn auth_mode(&self) -> AuthMode;

    fn default_api_key_env(&self) -> Option<&str> {
        None
    }

    fn first_byte_timeout_secs(&self) -> u64 {
        120
    }

    fn test_connection(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<TestProviderReport>;

    fn fetch_quota(
        &self,
        _ctx: &ProviderContext<'_>,
        account: &Account,
        _cancel: CancelToken,
    ) -> ApiQuotaReport {
        ApiQuotaReport {
            provider_id: account.provider.clone(),
            account_id: account.id.clone(),
            checked_at: now_ms(),
            ..Default::default()
        }
    }
}

/// Resolve an API key from `SecretStore` first, then `daemon_env(account.api_key_env)`.
/// Returns `Ok(None)` for `AuthMode::Optional` when no key is configured, or `Err(AuthRequired)`
/// for `AuthMode::ApiKey`.
pub fn resolve_api_key(
    ctx: &ProviderContext<'_>,
    account: &Account,
    auth_mode: AuthMode,
    default_api_key_env: Option<&str>,
) -> Result<Option<String>> {
    if let Some(secret) = ctx.inline_secret {
        if let Some(key) = secret
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Ok(Some(key.to_owned()));
        }
    } else if let Some(secrets) = ctx.secrets {
        if let Some(secret) = secrets.get_account(&account.id)? {
            if let Some(key) = secret
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Ok(Some(key.to_owned()));
            }
        }
    }
    let env_name = account
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| default_api_key_env.map(str::trim).filter(|s| !s.is_empty()));
    if let Some(var) = env_name {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }
    }
    if auth_mode == AuthMode::ApiKey {
        let hint = env_name
            .map(|v| format!(" or set {v} in the daemon environment"))
            .unwrap_or_default();
        return Err(ServiceError::new(
            ErrorCode::AuthRequired,
            "auth",
            format!(
                "API key required for account '{}' (configure via `vxc account add`{hint})",
                account.id
            ),
        ));
    }
    Ok(None)
}

/// Check if an account has usable credentials for `auth_mode` without returning the secret.
pub fn has_usable_credentials(
    secrets: Option<&crate::secrets::SecretStore>,
    account: &Account,
    auth_mode: AuthMode,
    default_api_key_env: Option<&str>,
) -> bool {
    if auth_mode == AuthMode::Optional {
        return true;
    }
    if let Some(store) = secrets {
        if let Ok(Some(secret)) = store.get_account(&account.id) {
            if secret
                .api_key
                .as_deref()
                .is_some_and(|k| !k.trim().is_empty())
            {
                return true;
            }
        }
    } else if account.credentials_configured && account.header_names.is_empty() {
        return true;
    }
    let env_name = account
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| default_api_key_env.map(str::trim).filter(|s| !s.is_empty()));
    env_name.is_some_and(|v| std::env::var(v).is_ok_and(|val| !val.trim().is_empty()))
}

/// Merge provider-level headers with account-level secret headers (`inline_secret` or `SecretStore`).
pub fn merge_secret_headers(
    base: &BTreeMap<String, String>,
    ctx: &ProviderContext<'_>,
    account: &Account,
) -> Result<BTreeMap<String, String>> {
    let mut merged = base.clone();
    if let Some(secret) = ctx.inline_secret {
        for (k, v) in &secret.headers {
            merged.insert(k.clone(), v.clone());
        }
    } else if let Some(secrets) = ctx.secrets {
        if let Some(secret) = secrets.get_account(&account.id)? {
            for (k, v) in secret.headers {
                merged.insert(k, v);
            }
        }
    }
    Ok(merged)
}

/// Resolve the model ID for an API turn:
/// `request.model` -> `session.model` -> `default_model` -> cached catalog selected/first model.
pub fn resolve_turn_model(
    request: &TurnRequest,
    session: &Session,
    default_model: &str,
    ctx: &ProviderContext<'_>,
    account: &Account,
) -> Result<String> {
    let model = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
        .or_else(|| {
            session
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
        })
        .map(str::to_owned)
        .or_else(|| {
            let def = default_model.trim();
            (!def.is_empty()).then(|| def.to_owned())
        })
        .or_else(|| {
            ctx.store
                .and_then(|s| s.model_catalog_record(&account.id).ok())
                .and_then(|c| {
                    c.models
                        .iter()
                        .find(|m| m.selected && !m.mode_id.trim().is_empty())
                        .or_else(|| c.models.iter().find(|m| !m.mode_id.trim().is_empty()))
                        .map(|m| m.mode_id.clone())
                })
        })
        .unwrap_or_default();
    if model.trim().is_empty() {
        return Err(ServiceError::invalid(
            "no model specified for API turn (set --model or run /model refresh)",
        ));
    }
    Ok(model)
}

/// Build a standardized `ModelCatalogRecord` for API providers.
pub fn build_api_model_catalog(
    provider_id: &str,
    adapter_id: String,
    model_ids: Vec<String>,
    default_model: &str,
    caps: &ProviderCapabilities,
) -> ModelCatalogRecord {
    let models = model_ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| ModelOption {
            index,
            selected: id == default_model || (index == 0 && default_model.is_empty()),
            mode_id: id.clone(),
            label: id,
            sublabel: String::new(),
            locked: false,
            rate_limit_reset: None,
        })
        .collect();
    ModelCatalogRecord {
        provider: Some(provider_id.to_owned()),
        adapter: Some(adapter_id),
        checked_at: Some(now_ms()),
        signed_in: Some(true),
        chat: Some("api".into()),
        temporary: Some("stateless".into()),
        uploads: Some(if caps.file_uploads {
            "inline_text_and_vision".into()
        } else {
            "unsupported".into()
        }),
        images: Some("unsupported".into()),
        token_usage: Some("reported".into()),
        native_tools: Some(caps.native_tools),
        models,
        ..Default::default()
    }
}

pub fn is_text_mime(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.starts_with("text/")
        || matches!(
            lower.as_str(),
            "application/json"
                | "application/xml"
                | "application/javascript"
                | "application/typescript"
                | "application/x-yaml"
                | "application/yaml"
                | "application/toml"
                | "application/sql"
                | "application/x-sh"
        )
}

pub fn load_artifact(
    store: Option<&Store>,
    account_id: &str,
    artifact_id: &str,
) -> Result<(Artifact, Vec<u8>)> {
    let store = store.ok_or_else(|| {
        ServiceError::new(
            ErrorCode::StorageFailure,
            "artifact",
            "artifact encoding requires persistent store context",
        )
    })?;
    store.artifact_bytes(account_id, artifact_id)
}

pub fn map_http_status_error(status: u16, body: &str) -> ServiceError {
    let detail = extract_http_error_summary(body);
    let msg = if detail.is_empty() {
        format!("upstream HTTP {status}")
    } else {
        format!("upstream HTTP {status}: {detail}")
    };
    match status {
        401 | 403 => ServiceError::new(ErrorCode::AuthRequired, "http", msg),
        429 => ServiceError::new(ErrorCode::RateLimited, "http", msg),
        400 | 404 | 422 => ServiceError::new(ErrorCode::InvalidRequest, "http", msg),
        500 | 502 | 503 | 504 => ServiceError::new(ErrorCode::TransportDisconnected, "http", msg),
        400..=499 => ServiceError::new(ErrorCode::InvalidRequest, "http", msg),
        _ => ServiceError::new(ErrorCode::TransportDisconnected, "http", msg),
    }
}

fn extract_http_error_summary(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        let target = if let Some(first) = val.as_array().and_then(|arr| arr.first()) {
            first
        } else {
            &val
        };
        if let Some(msg) = target
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
        {
            return truncate_error_chars(msg.trim(), 320);
        }
        if let Some(msg) = target.get("message").and_then(Value::as_str) {
            return truncate_error_chars(msg.trim(), 320);
        }
    }
    truncate_error_chars(trimmed, 320)
}

fn truncate_error_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("...");
        out
    }
}

pub fn env_key_warnings(auth_mode: AuthMode, default_api_key_env: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if auth_mode == AuthMode::ApiKey {
        if let Some(env_var) = default_api_key_env {
            if std::env::var(env_var)
                .ok()
                .is_none_or(|v| v.trim().is_empty())
            {
                out.push(format!(
                    "default_api_key_env '{env_var}' is not set in daemon environment (use --from-env or `vxc account add` if key is not in credentials.json)"
                ));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_turn_model_treats_gateway_default_alias_as_provider_default() {
        let mut req = TurnRequest::text("hello");
        req.model = Some(GATEWAY_DEFAULT_MODEL.into());
        let session = Session {
            id: "s1".into(),
            provider: "openai".into(),
            account_id: "openai".into(),
            mode: SessionMode::Chat,
            state: SessionState::Ready,
            transport: ProviderTransport::Api,
            model: Some(GATEWAY_DEFAULT_MODEL.into()),
            thinking: None,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: Vec::new(),
            tool_digest: String::new(),
            reuse_scope: None,
            last_used: 0,
            remote_turns: 0,
        };
        let account = Account {
            id: "openai".into(),
            provider: "openai".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: true,
        };
        let ctx = ProviderContext {
            store: None,
            secrets: None,
            inline_secret: None,
            input_lock: None,
            tab_pool: None,
        };
        let resolved = resolve_turn_model(&req, &session, "gpt-4o", &ctx, &account).unwrap();
        assert_eq!(resolved, "gpt-4o");
    }
}
