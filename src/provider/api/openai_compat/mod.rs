//! OpenAI-compatible HTTP/SSE provider (`OpenAiCompatProvider`).

pub mod codec;
pub mod presets;
pub mod sse;

use super::http_client;
use super::{resolve_api_key, ApiProvider};
use crate::{
    agent::CancelToken,
    domain::*,
    provider::{
        manifest::{OpenAiCompatConfig, ProviderManifest},
        Provider, ProviderContext, ProviderInfo, TestProviderReport,
    },
    service::Emit,
};
use presets::{preset_defaults, resolve_auth_mode, resolve_dialect, ResolvedDialect};
use serde_json::json;
use std::collections::BTreeMap;

pub struct OpenAiCompatProvider {
    manifest: ProviderManifest,
    config: OpenAiCompatConfig,
    base_url: String,
    auth_mode: AuthMode,
    default_api_key_env: Option<String>,
    api_key_header: String,
    headers: BTreeMap<String, String>,
    dialect: ResolvedDialect,
    first_byte_timeout_secs: u64,
    connect_timeout_secs: u64,
}

impl OpenAiCompatProvider {
    pub fn new(manifest: ProviderManifest) -> Result<Self> {
        manifest.validate()?;
        let config = manifest.openai_compat.clone().ok_or_else(|| {
            ServiceError::invalid("openai_compat config is required for OpenAiCompatProvider")
        })?;
        let preset = config.preset.as_deref().and_then(preset_defaults);
        let base_url = if !config.base_url.trim().is_empty() {
            config.base_url.trim().trim_end_matches('/').to_owned()
        } else if let Some(p) = &preset {
            p.default_base_url
                .unwrap_or_default()
                .trim_end_matches('/')
                .to_owned()
        } else {
            String::new()
        };
        if base_url.is_empty() {
            return Err(ServiceError::invalid("openai_compat base_url is required"));
        }
        let auth_mode = resolve_auth_mode(&config);
        let default_api_key_env = config
            .default_api_key_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                preset
                    .as_ref()
                    .and_then(|p| p.default_api_key_env)
                    .map(str::to_owned)
            });
        let api_key_header = config
            .api_key_header
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Authorization")
            .to_owned();
        let mut headers = preset
            .as_ref()
            .map(|p| p.headers.clone())
            .unwrap_or_default();
        for (k, v) in &config.headers {
            headers.insert(k.clone(), v.clone());
        }
        let dialect = resolve_dialect(config.preset.as_deref(), config.dialect.as_ref());
        let first_byte_timeout_secs = config
            .first_byte_timeout_secs
            .map(u64::from)
            .unwrap_or_else(|| preset.as_ref().map_or(120, |p| p.first_byte_timeout_secs));
        let connect_timeout_secs = config
            .connect_timeout_secs
            .map(u64::from)
            .unwrap_or_else(|| preset.as_ref().map_or(10, |p| p.connect_timeout_secs));
        Ok(Self {
            manifest,
            config,
            base_url,
            auth_mode,
            default_api_key_env,
            api_key_header,
            headers,
            dialect,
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
        if let Some(p) = self.config.preset.as_deref().and_then(preset_defaults) {
            if let Some(m) = p.default_model {
                return m.to_owned();
            }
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

    fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.auth_mode == AuthMode::ApiKey {
            if let Some(env_var) = &self.default_api_key_env {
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

    fn build_request_headers(
        &self,
        ctx: &ProviderContext<'_>,
        account: &Account,
    ) -> Result<Vec<(String, String)>> {
        let mut merged = self.headers.clone();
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

impl Provider for OpenAiCompatProvider {
    fn info(&self) -> ProviderInfo {
        let mut caps = self.manifest.capabilities.clone();
        caps.browser_auth = false;
        caps.web_usage = false;
        caps.web_history_cleanup = false;
        caps.prompt_file_transport = false;
        caps.streaming = true;
        if !self.dialect.reasoning_fields.is_empty() {
            caps.reasoning = true;
        }
        ProviderInfo {
            id: self.manifest.id.clone(),
            name: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            transport: ProviderTransport::Api,
            kind: "openai_compat".into(),
            source: "runtime".into(),
            endpoint: Some(self.base_url.clone()),
            default_model: self.effective_default_model(),
            capabilities: caps,
            auth_mode: self.auth_mode,
            preset: self.config.preset.clone(),
            context_window: self.config.context_window,
            warnings: self.warnings(),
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
        let url = format!("{}/models", self.base_url);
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
        let models = final_ids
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
        Ok(ModelCatalogRecord {
            provider: Some(self.manifest.id.clone()),
            adapter: Some(self.adapter_id()),
            checked_at: Some(now_ms()),
            signed_in: Some(true),
            chat: Some("api".into()),
            temporary: Some("stateless".into()),
            uploads: Some(if self.manifest.capabilities.file_uploads {
                "inline_text_and_vision".into()
            } else {
                "unsupported".into()
            }),
            images: Some("unsupported".into()),
            token_usage: Some("reported".into()),
            native_tools: Some(self.manifest.capabilities.native_tools),
            models,
            ..Default::default()
        })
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
        if !self.config.wire_api.trim().is_empty()
            && self.config.wire_api.trim() != "chat_completions"
        {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "prepare",
                format!("unsupported wire_api '{}'", self.config.wire_api),
            ));
        }
        let headers = self.build_request_headers(ctx, account)?;
        let model = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                session
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_owned)
            .or_else(|| {
                let def = self.effective_default_model();
                (!def.is_empty()).then_some(def)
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

        let caps = self.info().capabilities;
        let body = codec::build_chat_completion_body(
            ctx.store,
            &account.id,
            &model,
            session,
            request,
            &self.dialect,
            self.config.max_tokens,
            account.user_field.as_deref(),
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

        let url = format!("{}/chat/completions", self.base_url);
        let idle_timeout_secs = request.timeout_secs.max(1);
        let max_turn_secs =
            max_turn_timeout_secs(idle_timeout_secs.max(self.first_byte_timeout_secs));
        let mut acc = sse::SseAccumulator::new(self.dialect.reasoning_fields.clone());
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

impl ApiProvider for OpenAiCompatProvider {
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
