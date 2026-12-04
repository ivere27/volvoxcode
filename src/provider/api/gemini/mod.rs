//! Native Gemini REST API provider (`GeminiApiProvider`).
//!
//! Supports official Google AI Studio (`https://generativelanguage.googleapis.com/v1beta`)
//! as well as custom Gemini-compatible proxies (`GOOGLE_GEMINI_BASE_URL`, e.g. `http://localhost:8045`).

pub mod codec;
pub mod sse;

use super::{
    build_api_model_catalog, env_key_warnings, http_client, merge_secret_headers, resolve_api_key,
    resolve_turn_model, ApiProvider,
};
use crate::{
    agent::CancelToken,
    domain::*,
    provider::{
        manifest::{GeminiApiConfig, ProviderManifest},
        Provider, ProviderContext, ProviderInfo, TestProviderReport,
    },
    service::Emit,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

type JsonObject = Map<String, Value>;

pub struct GeminiApiProvider {
    manifest: ProviderManifest,
    config: GeminiApiConfig,
    base_url: String,
    api_root: String,
    auth_mode: AuthMode,
    default_api_key_env: Option<String>,
    api_key_header: String,
    headers: BTreeMap<String, String>,
    extra_body: Option<JsonObject>,
    first_byte_timeout_secs: u64,
    connect_timeout_secs: u64,
}

impl GeminiApiProvider {
    pub fn new(manifest: ProviderManifest) -> Result<Self> {
        manifest.validate()?;
        let config = manifest.gemini_api.clone().ok_or_else(|| {
            ServiceError::invalid("gemini_api config is required for GeminiApiProvider")
        })?;
        let base_url = if !config.base_url.trim().is_empty() {
            config.base_url.trim().trim_end_matches('/').to_owned()
        } else {
            codec::DEFAULT_GEMINI_BASE_URL.to_owned()
        };
        let api_root = codec::resolve_api_root(&base_url);
        let auth_mode = if config.auth_mode == AuthMode::Unspecified {
            AuthMode::ApiKey
        } else {
            config.auth_mode
        };
        let default_api_key_env = config
            .default_api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| (auth_mode == AuthMode::ApiKey).then(|| "GEMINI_API_KEY".to_owned()));
        let api_key_header = config
            .api_key_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(codec::DEFAULT_GEMINI_API_KEY_HEADER)
            .to_owned();
        let extra_body = config
            .extra_body_json
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .and_then(|v| v.as_object().cloned());
        let first_byte_timeout_secs = config.first_byte_timeout_secs.map(u64::from).unwrap_or(120);
        let connect_timeout_secs = config.connect_timeout_secs.map(u64::from).unwrap_or(10);
        Ok(Self {
            manifest,
            headers: config.headers.clone(),
            config,
            base_url,
            api_root,
            auth_mode,
            default_api_key_env,
            api_key_header,
            extra_body,
            first_byte_timeout_secs,
            connect_timeout_secs,
        })
    }

    fn effective_default_model(&self) -> String {
        if let Some(m) = self
            .manifest
            .default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return m.to_owned();
        }
        if let Some(first) = self
            .config
            .static_models
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .find(|s| !s.is_empty())
        {
            return first.to_owned();
        }
        String::new()
    }

    fn build_request_headers(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
    ) -> Result<Vec<(String, String)>> {
        let mut merged = merge_secret_headers(&self.headers, ctx, account)?;
        if let Some(api_key) = resolve_api_key(
            ctx,
            account,
            self.auth_mode,
            self.default_api_key_env.as_deref(),
        )? {
            if self.api_key_header.eq_ignore_ascii_case("authorization") {
                merged.insert("Authorization".into(), format!("Bearer {api_key}"));
            } else {
                merged.insert(self.api_key_header.clone(), api_key);
            }
        }
        Ok(merged.into_iter().collect())
    }
}

impl Provider for GeminiApiProvider {
    fn info(&self) -> ProviderInfo {
        let mut caps = self.manifest.capabilities.clone();
        caps.browser_auth = false;
        caps.web_usage = false;
        caps.web_history_cleanup = false;
        caps.prompt_file_transport = false;
        caps.streaming = true;
        caps.reasoning = true;
        ProviderInfo {
            id: self.manifest.id.clone(),
            name: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            transport: ProviderTransport::Api,
            kind: "gemini_api".into(),
            source: "runtime".into(),
            endpoint: Some(self.base_url.clone()),
            default_model: self.effective_default_model(),
            capabilities: caps,
            auth_mode: self.auth_mode,
            preset: Some("gemini".into()),
            context_window: self.config.context_window,
            warnings: env_key_warnings(self.auth_mode, self.default_api_key_env.as_deref()),
            inline_prompt_chars: super::super::DEFAULT_INLINE_PROMPT_CHARS,
            allow_anonymous: false,
        }
    }

    fn as_api(&self) -> Option<&dyn ApiProvider> {
        Some(self)
    }

    fn discover_models(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<ModelCatalogRecord> {
        let headers = self.build_request_headers(ctx, account)?;
        let url = format!("{}/models", self.api_root);
        let models_result =
            http_client::get_json(&url, &headers, self.connect_timeout_secs, 30, cancel);
        let model_ids = match models_result {
            Ok(body) => codec::parse_models_response(&body),
            Err(err)
                if !self.config.static_models.is_empty() && err.code != ErrorCode::AuthRequired =>
            {
                self.config.static_models.clone()
            }
            Err(err) => return Err(err),
        };
        let final_ids = if model_ids.is_empty() && !self.config.static_models.is_empty() {
            self.config.static_models.clone()
        } else {
            model_ids
        };
        let default_model = self.effective_default_model();
        let caps = self.info().capabilities;
        Ok(build_api_model_catalog(
            &self.manifest.id,
            self.adapter_id(),
            final_ids,
            &default_model,
            &caps,
        ))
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
        let start = std::time::Instant::now();
        let headers = self.build_request_headers(ctx, account)?;
        let default_model = self.effective_default_model();
        let raw_model = resolve_turn_model(request, session, &default_model, ctx, account)?;
        let model = codec::normalize_model_id(&raw_model).to_owned();

        let caps = self.info().capabilities;
        let body = codec::build_generate_content_body(
            ctx.store,
            &account.id,
            session,
            request,
            self.config.max_tokens,
            self.extra_body.as_ref(),
            &caps,
        )?;

        emit(
            "model_info",
            json!({"model": model, "provider": self.manifest.id}),
        )?;
        emit(
            "submitted",
            json!({"session_id": session.id, "chars": body.to_string().len()}),
        )?;

        let url = format!(
            "{}/models/{model}:streamGenerateContent?alt=sse",
            self.api_root
        );
        let idle_timeout_secs = request.timeout_secs.max(1);
        let max_turn_secs =
            max_turn_timeout_secs(idle_timeout_secs.max(self.first_byte_timeout_secs));
        let mut acc = sse::GeminiSseAccumulator::new();
        http_client::post_sse(
            &url,
            &headers,
            &body,
            http_client::SseTimeouts {
                connect_secs: self.connect_timeout_secs,
                first_byte_secs: self.first_byte_timeout_secs,
                idle_secs: idle_timeout_secs,
                max_turn_secs,
            },
            cancel,
            emit,
            |data_line, emit| acc.feed_data(data_line, emit),
        )?;

        let completed = acc.finish()?;
        session.transport = ProviderTransport::Api;
        session.remote_turns += 1;
        Ok(TurnResult {
            session_id: session.id.clone(),
            text: completed.text,
            tool_calls: completed.tool_calls,
            artifacts: Vec::new(),
            model: completed.model.or(Some(model)),
            elapsed_ms: start.elapsed().as_millis() as u64,
            usage: completed.usage,
            finish_reason: completed.finish_reason,
            thoughts: completed.thoughts,
            timing: completed.timing,
        })
    }
}

impl ApiProvider for GeminiApiProvider {
    fn auth_mode(&self) -> AuthMode {
        self.auth_mode
    }

    fn default_api_key_env(&self) -> Option<&str> {
        self.default_api_key_env.as_deref()
    }

    fn first_byte_timeout_secs(&self) -> u64 {
        self.first_byte_timeout_secs
    }

    fn test_connection(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> Result<TestProviderReport> {
        let start = std::time::Instant::now();
        let catalog = self.discover_models(ctx, account, cancel)?;
        let discovered_models: Vec<String> =
            catalog.models.into_iter().map(|m| m.mode_id).collect();
        Ok(TestProviderReport {
            ok: true,
            latency_ms: start.elapsed().as_millis() as u64,
            detail: format!("connected ({} models)", discovered_models.len()),
            discovered_models,
        })
    }

    fn fetch_quota(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
        cancel: CancelToken,
    ) -> ApiQuotaReport {
        super::quota::fetch_quota(
            &self.manifest.id,
            &self.base_url,
            self.auth_mode,
            self.default_api_key_env.as_deref(),
            ctx,
            account,
            cancel,
        )
    }
}
