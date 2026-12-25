//! OpenAI-compatible HTTP/SSE provider (`OpenAiCompatProvider`).

pub mod codec;
pub mod presets;
pub mod sse;

use super::http_client;
use super::{resolve_api_key, resolve_turn_model, ApiProvider};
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
        caps.inline_first_turn_prompt = false;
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
            first_byte_timeout_secs: Some(self.first_byte_timeout_secs),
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
        let default_model = self.effective_default_model();
        let model = resolve_turn_model(request, session, &default_model, ctx, account)?;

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
        let timeouts = http_client::SseTimeouts::from_request(
            self.connect_timeout_secs,
            self.first_byte_timeout_secs,
            request,
        );
        let mut acc = sse::SseAccumulator::new(self.dialect.reasoning_fields.clone());
        http_client::post_sse(
            &url,
            &headers,
            &body,
            timeouts,
            cancel,
            emit,
            |data_line, emit| acc.feed_data(data_line, emit),
        )?;

        if !acc.is_done() && acc.finish_reason().is_none() {
            let partial_text = acc.text();
            let partial_chars = partial_text.chars().count();
            if partial_chars > 0 {
                let _ = emit(
                    "partial_text",
                    json!({"text": partial_text, "chars": partial_chars}),
                );
            }
            let partial = if partial_chars == 0 {
                String::new()
            } else {
                format!(" (partial text: {partial_chars} chars)")
            };
            return Err(ServiceError::new(
                ErrorCode::TransportDisconnected,
                "sse",
                format!("stream ended without finish_reason or [DONE]{partial}"),
            ));
        }

        let completed = acc.finish()?;
        session.transport = ProviderTransport::Api;
        session.model = Some(model.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn run_generate_against_sse_with_events(
        sse_body: &'static str,
    ) -> (Result<TurnResult>, Vec<(String, serde_json::Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 4096];
            let _ = sock.read(&mut req_buf);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_body}"
            );
            sock.write_all(resp.as_bytes()).unwrap();
            sock.flush().unwrap();
        });

        let provider = OpenAiCompatProvider::new(ProviderManifest {
            id: "test-compat".into(),
            name: "Test Compat".into(),
            version: "v1".into(),
            kind: "openai_compat".into(),
            default_model: Some("test-model".into()),
            openai_compat: Some(OpenAiCompatConfig {
                base_url: format!("http://{addr}"),
                preset: Some("local".into()),
                auth_mode: AuthMode::Optional,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        let account = Account {
            id: "acct-1".into(),
            provider: "test-compat".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        let mut session = Session {
            id: "sess-1".into(),
            provider: "test-compat".into(),
            account_id: account.id.clone(),
            mode: SessionMode::Chat,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: Vec::new(),
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 0,
            last_used: 0,
            reuse_scope: None,
            transport: ProviderTransport::Api,
        };
        let ctx = ProviderContext {
            store: None,
            secrets: None,
            inline_secret: None,
            input_lock: None,
            tab_pool: None,
        };
        let req = TurnRequest::text("hello");
        let mut events = Vec::new();
        let mut emit = |kind: &str, data: serde_json::Value| {
            events.push((kind.to_owned(), data));
            Ok(())
        };
        let res = provider.generate(
            &ctx,
            &account,
            &mut session,
            &req,
            CancelToken::new(),
            &mut emit,
        );
        server.join().unwrap();
        (res, events)
    }

    fn run_generate_against_sse(sse_body: &'static str) -> Result<TurnResult> {
        run_generate_against_sse_with_events(sse_body).0
    }

    #[test]
    fn generate_rejects_partial_text_stream_without_leaking_text() {
        let (res, events) = run_generate_against_sse_with_events(
            "data: {\"choices\":[{\"delta\":{\"content\":\"secret-partial-payload\"}}]}\n\n",
        );
        let err = res.unwrap_err();
        assert_eq!(err.code, ErrorCode::TransportDisconnected);
        assert!(
            err.message.contains("partial text: 22 chars"),
            "got: {}",
            err.message
        );
        assert!(
            !err.message.contains("secret-partial-payload"),
            "raw partial text leaked into error: {}",
            err.message
        );
        assert!(
            events
                .iter()
                .any(|(k, v)| k == "partial_text" && v["text"] == "secret-partial-payload"),
            "expected partial_text event, got: {events:?}"
        );
    }

    #[test]
    fn generate_rejects_tool_calls_stream_missing_done_and_finish_reason() {
        let err = run_generate_against_sse(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"ping\",\"arguments\":\"{}\"}}]}}]}\n\n",
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::TransportDisconnected);
    }

    #[test]
    fn generate_rejects_truncated_tool_call_json_stream_as_transport_disconnected() {
        let err = run_generate_against_sse(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c1\",\"type\":\"function\",\"function\":{\"name\":\"write_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"\"}}]}}]}\n\n",
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::TransportDisconnected);
        assert!(
            err.message
                .contains("stream ended without finish_reason or [DONE]"),
            "got: {}",
            err.message
        );
    }

    #[test]
    fn generate_accepts_non_standard_finish_reason_without_done() {
        let res = run_generate_against_sse(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"function_call\"}]}\n\n",
        )
        .unwrap();
        assert_eq!(res.text, "ok");
        assert_eq!(res.finish_reason.as_deref(), Some("function_call"));
    }
}
