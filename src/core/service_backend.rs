//! Bridges VolvoxCore's `SessionOrchestrator` to the local `Service` (ApiProvider & WebProvider).
//!
//! Uses event-driven `Service::subscribe_run` (zero polling sleep), forwards live text/thought
//! deltas and stage updates, supports `context_window` inspection, and automatically uses
//! prompt-file attachment transport for large WebProvider prompts.
use crate::{
    agent::{
        prompts::InitialPrompt, AgentBackend, AgentEvent, AgentStepRequest, AgentStepResponse,
        CancelToken, EventSink,
    },
    core::{
        orchestrator::{BackendFactory, ProviderSessionLifecycle, RunBackendSpec},
        prompt_transport::{plan_web_prompt_transport, PromptTransportInput, PromptTransportPlan},
    },
    domain::{
        Block, ErrorCode, Message, ProviderTransport, Role, SessionMode, SessionRetention,
        TurnRequest,
    },
    provider::ProviderInfo,
    service::Service,
};
use std::sync::Arc;

/// Returns the session's persisted `provider_session_id` only if the underlying provider
/// session still exists, matches `(account_id, expected_mode)`, is continuable, and (for
/// temporary web sessions with a managed browser) still has a live Chrome target. Clears
/// stale links so callers cleanly fall back to local timeline history.
pub(crate) fn resolvable_provider_session_id(
    store: &crate::store::Store,
    session_id: &str,
    account_id: &str,
    expected_mode: SessionMode,
) -> Option<String> {
    let sid = store
        .get_session_provider_session_id(session_id)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())?;
    let Ok(ps) = store.get::<crate::domain::Session>("local", "session", &sid) else {
        let _ = store.set_session_provider_session_id(session_id, None);
        return None;
    };
    let usable = ps.account_id == account_id
        && ps.mode == expected_mode
        && ps.is_continuable()
        && ps.remote_turns > 0
        && ps.has_remote_handle();
    if !usable {
        let _ = store.set_session_provider_session_id(session_id, None);
        return None;
    }
    if ps.transport != ProviderTransport::Api && ps.mode == SessionMode::Temporary {
        if let Some(target_id) = ps.target_id.as_deref() {
            if let Ok(account) = store.get::<crate::domain::Account>("local", "account", account_id)
            {
                if let Some(browser_cfg) = account.browser.as_ref() {
                    let port = browser_cfg.effective_port();
                    let tab_alive = crate::browser_host::inspect_running_cdp(port)
                        .is_some_and(|meta| meta.matches_browser(browser_cfg))
                        && crate::browser_host::list_targets(port)
                            .ok()
                            .is_some_and(|targets| targets.iter().any(|t| t.id == target_id));
                    if !tab_alive {
                        let _ = store.set_session_provider_session_id(session_id, None);
                        return None;
                    }
                }
            }
        }
    }
    Some(sid)
}

/// Bridges `ServiceAgentBackend` session lifecycle events to workspace-level lease propagation.
pub trait ProviderSessionLeaseBridge: Send + Sync {
    /// Recomputes retained session leases after a session's persisted `provider_session_id` changed.
    fn on_retained_session_changed(&self);
    /// Allocates a unique lease token for an in-flight backend instance (e.g. a one-shot subagent).
    fn register_ephemeral_lease(&self) -> u64;
    /// Updates (or clears) the local provider session ID held by `lease_id`.
    fn set_ephemeral_lease(&self, lease_id: u64, local_provider_session_id: Option<String>);
    /// Releases `lease_id` when the backend instance finishes or drops.
    fn release_ephemeral_lease(&self, lease_id: u64);
}

pub fn service_backend_factory(service: Arc<Service>) -> BackendFactory {
    service_backend_factory_with_lease_bridge(service, None)
}

pub fn service_backend_factory_with_lease_bridge(
    service: Arc<Service>,
    lease_bridge: Option<Arc<dyn ProviderSessionLeaseBridge>>,
) -> BackendFactory {
    Arc::new(move |spec: &RunBackendSpec| {
        let account_id = spec
            .model_selection
            .as_ref()
            .map(|m| m.account_id.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                service
                    .store
                    .resolve_active_account_id()
                    .unwrap_or_else(|_| "gemini".into())
            });
        let model = spec.model_selection.as_ref().and_then(|m| m.model.clone());
        let thinking = spec
            .model_selection
            .as_ref()
            .and_then(|m| m.thinking.clone());
        let expected_mode = SessionMode::from_temporary(spec.temporary);
        let provider_info = service.provider_info_for_account(&account_id);
        let is_api = provider_info
            .as_ref()
            .is_some_and(|info| info.transport == ProviderTransport::Api);
        // One-shot subagents never read or mutate the parent Session's `provider_session_id`.
        // Stateless API providers also start each user turn with a fresh run-scoped session
        // (because `SessionOrchestrator::load_prior_history` is the cross-turn SSOT; reusing a
        // prior API `Session` would concatenate `session.history + request.messages` and duplicate
        // the system prompt and prior turns). Retained stateful Web sessions (both standard and
        // `/temp`) reuse their remote session across turns for true multi-turn continuity.
        let provider_session_id = match spec.lifecycle {
            ProviderSessionLifecycle::OneShotSubagent => None,
            ProviderSessionLifecycle::RetainForSession if is_api => {
                // Switching a retained session from a stateful Web account onto an API account
                // invalidates the stale Web binding so TabPool leases are released and a later
                // switch back to Web rebuilds full context from `load_prior_history`.
                if service
                    .store
                    .get_session_provider_session_id(&spec.session.id)
                    .ok()
                    .flatten()
                    .is_some()
                {
                    let _ = service
                        .store
                        .set_session_provider_session_id(&spec.session.id, None);
                    if let Some(bridge) = &lease_bridge {
                        bridge.on_retained_session_changed();
                    }
                }
                None
            }
            ProviderSessionLifecycle::RetainForSession => resolvable_provider_session_id(
                &service.store,
                &spec.session.id,
                &account_id,
                expected_mode,
            ),
        };
        let native_tools = is_api
            && provider_info
                .as_ref()
                .is_some_and(|info| info.capabilities.native_tools);

        let mut backend = ServiceAgentBackend {
            service: Arc::clone(&service),
            runtime: tokio::runtime::Handle::try_current().ok(),
            session_id: spec.session.id.clone(),
            provider_session_id,
            account_id,
            model,
            thinking,
            temporary: spec.temporary,
            lifecycle: spec.lifecycle,
            chat_only: spec.profile.id == "chat",
            native_tools,
            provider_info,
            artifacts: Vec::new(),
            step_artifacts: Vec::new(),
            events: EventSink::default(),
            cancel: CancelToken::new(),
            lease_bridge: lease_bridge.clone(),
            ephemeral_lease_id: None,
            local_tab_lease_id: None,
        };
        backend.sync_ephemeral_lease();
        Ok(Box::new(backend))
    })
}

struct ServiceAgentBackend {
    service: Arc<Service>,
    runtime: Option<tokio::runtime::Handle>,
    session_id: String,
    provider_session_id: Option<String>,
    account_id: String,
    model: Option<String>,
    thinking: Option<String>,
    temporary: bool,
    lifecycle: ProviderSessionLifecycle,
    chat_only: bool,
    native_tools: bool,
    provider_info: Option<ProviderInfo>,
    artifacts: Vec<String>,
    step_artifacts: Vec<String>,
    events: EventSink,
    cancel: CancelToken,
    lease_bridge: Option<Arc<dyn ProviderSessionLeaseBridge>>,
    ephemeral_lease_id: Option<u64>,
    local_tab_lease_id: Option<crate::tab_pool::LeaseId>,
}

impl Drop for ServiceAgentBackend {
    fn drop(&mut self) {
        self.release_ephemeral_leases();
        self.close_ephemeral_provider_session();
    }
}

impl ServiceAgentBackend {
    fn is_api_transport(&self) -> bool {
        self.provider_info
            .as_ref()
            .is_some_and(|p| p.transport == ProviderTransport::Api)
    }

    fn close_ephemeral_provider_session(&mut self) {
        if self.lifecycle != ProviderSessionLifecycle::OneShotSubagent && !self.is_api_transport() {
            return;
        }
        if let Some(sid) = self.provider_session_id.take() {
            let service = Arc::clone(&self.service);
            if let Some(rt) = self
                .runtime
                .clone()
                .or_else(|| tokio::runtime::Handle::try_current().ok())
            {
                rt.spawn(async move {
                    let _ = service.close_session(&sid).await;
                });
            }
        }
    }

    /// Holds an in-flight lease on the current `provider_session_id` in both the local
    /// `TabPool` (for direct/standalone `Service`) and the workspace `ProviderSessionLeaseBridge`
    /// (for 2-hop propagation to a remote Provider Host `TabPool`).
    ///
    /// This ensures `OneShotSubagent` (and multi-step `/temp` runs) stay `Pinned` in `TabPool`
    /// while executing local tools between steps instead of being evicted under `worker_tabs`
    /// contention or reaped after 30s.
    fn sync_ephemeral_lease(&mut self) {
        if self.is_api_transport() {
            return;
        }
        let sid = self
            .provider_session_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        match sid {
            Some(sid) => {
                let local_id = *self
                    .local_tab_lease_id
                    .get_or_insert_with(|| self.service.tab_pool.register_client_lease());
                self.service
                    .tab_pool
                    .update_client_lease(local_id, std::iter::once(sid.clone()));
                if let Some(bridge) = &self.lease_bridge {
                    let lease_id = *self
                        .ephemeral_lease_id
                        .get_or_insert_with(|| bridge.register_ephemeral_lease());
                    bridge.set_ephemeral_lease(lease_id, Some(sid));
                }
            }
            None => {
                if let Some(local_id) = self.local_tab_lease_id {
                    self.service
                        .tab_pool
                        .update_client_lease(local_id, std::iter::empty());
                }
                if let (Some(bridge), Some(lease_id)) =
                    (&self.lease_bridge, self.ephemeral_lease_id)
                {
                    bridge.set_ephemeral_lease(lease_id, None);
                }
            }
        }
    }

    fn release_ephemeral_leases(&mut self) {
        if let Some(local_id) = self.local_tab_lease_id.take() {
            // Clear the snapshot first so dropping the lease doesn't put a finished
            // one-shot subagent into 120s DISCONNECT_GRACE.
            self.service
                .tab_pool
                .update_client_lease(local_id, std::iter::empty());
            self.service.tab_pool.drop_client_lease(local_id);
        }
        if let (Some(bridge), Some(lease_id)) = (&self.lease_bridge, self.ephemeral_lease_id.take())
        {
            bridge.release_ephemeral_lease(lease_id);
        }
    }
    fn apply_prompt_transport(
        &mut self,
        turn_req: &mut TurnRequest,
        prompt: &str,
        initial_prompt: Option<&InitialPrompt>,
    ) -> Result<(), String> {
        let Some(provider) = self.provider_info.as_ref() else {
            return Ok(());
        };
        let plan = plan_web_prompt_transport(&PromptTransportInput {
            provider,
            prompt,
            initial_prompt,
            has_provider_session: self.provider_session_id.is_some(),
            chat_only: self.chat_only,
            existing_file_count: turn_req.artifacts.len() + turn_req.ephemeral_artifacts.len(),
        })?;
        match plan {
            PromptTransportPlan::Inline => Ok(()),
            PromptTransportPlan::HybridContextAttachment {
                inline_message,
                attachment_name,
                attachment_body,
            } => {
                let inline_chars = inline_message.chars().count();
                let context_chars = attachment_body.chars().count();
                let artifact = self
                    .service
                    .store
                    .artifact(
                        &self.account_id,
                        &attachment_name,
                        "text/plain",
                        attachment_body.as_bytes(),
                        "prompt_transport",
                    )
                    .map_err(|e| e.message)?;
                turn_req.messages = vec![Message::user(inline_message)];
                turn_req.artifacts.push(artifact.id);
                self.events.emit(AgentEvent::BrowserStage {
                    stage: "context_attachment".into(),
                    detail: format!(
                        "{attachment_name}: {context_chars} context chars attached ({inline_chars} core chars inline)"
                    ),
                });
                Ok(())
            }
            PromptTransportPlan::FullPromptAttachment {
                cover_instruction,
                attachment_name,
                attachment_body,
                fallback_reason,
            } => {
                let chars = attachment_body.chars().count();
                let artifact = self
                    .service
                    .store
                    .artifact(
                        &self.account_id,
                        &attachment_name,
                        "text/plain",
                        attachment_body.as_bytes(),
                        "prompt_transport",
                    )
                    .map_err(|e| e.message)?;
                turn_req.messages = vec![Message::user(cover_instruction)];
                turn_req.artifacts.push(artifact.id);
                let detail = match fallback_reason {
                    Some(reason) => format!(
                        "{attachment_name}: {chars} characters sent as a text attachment (hybrid fallback: {})",
                        reason.as_str()
                    ),
                    None => format!(
                        "{attachment_name}: {chars} characters sent as a text attachment"
                    ),
                };
                self.events.emit(AgentEvent::BrowserStage {
                    stage: "prompt_attachment".into(),
                    detail,
                });
                Ok(())
            }
        }
    }

    fn forward_event(
        &mut self,
        step: usize,
        ev: &crate::domain::Event,
        emitted: &mut String,
        on_chunk: &mut dyn FnMut(&str),
    ) {
        match ev.kind.as_str() {
            "text_delta" | "delta" => {
                if let Some(txt) = ev.data.get("text").and_then(|v| v.as_str()) {
                    on_chunk(txt);
                    emitted.push_str(txt);
                }
            }
            "partial_text" => {
                if let Some(txt) = ev.data.get("text").and_then(|v| v.as_str()) {
                    if txt.starts_with(emitted.as_str()) && txt.len() > emitted.len() {
                        let suffix = &txt[emitted.len()..];
                        on_chunk(suffix);
                        emitted.push_str(suffix);
                    } else if emitted.is_empty() && !txt.is_empty() {
                        on_chunk(txt);
                        emitted.push_str(txt);
                    }
                }
            }
            "thought_delta" => {
                if let Some(txt) = ev.data.get("text").and_then(|v| v.as_str()) {
                    if !txt.is_empty() {
                        let idx = ev
                            .data
                            .get("index")
                            .or_else(|| ev.data.get("block_index"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0) as usize;
                        self.events.emit(AgentEvent::ThoughtDelta {
                            step,
                            block_index: idx,
                            text: txt.to_string(),
                        });
                    }
                }
            }
            "thought_redacted" => {
                let idx = ev
                    .data
                    .get("index")
                    .or_else(|| ev.data.get("block_index"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;
                let bytes = ev.data.get("bytes").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                self.events.emit(AgentEvent::ThoughtRedacted {
                    step,
                    block_index: idx,
                    bytes,
                });
            }
            "session" => {
                if let Some(sid) = ev.data.get("session_id").and_then(|v| v.as_str()) {
                    self.events.emit(AgentEvent::BrowserSession {
                        session_id: sid.to_string(),
                    });
                    self.provider_session_id = Some(sid.to_string());
                    self.sync_ephemeral_lease();
                }
            }
            "remote_session" => {
                if let Some(sid) = ev.data.get("session_id").and_then(|v| v.as_str()) {
                    self.provider_session_id = Some(sid.to_string());
                }
                self.sync_ephemeral_lease();
            }
            "model_info" => {
                if let Some(model) = ev.data.get("model").and_then(|v| v.as_str()) {
                    self.events.emit(AgentEvent::ModelInfo {
                        model: model.to_string(),
                    });
                }
            }
            "browser_stage" | "provider_stage" => {
                let stage = ev
                    .data
                    .get("stage")
                    .and_then(|v| v.as_str())
                    .unwrap_or("provider");
                let detail = ev
                    .data
                    .get("detail")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        ev.data
                            .get("elapsed_secs")
                            .and_then(|v| v.as_u64())
                            .map(|secs| format!("{stage} ({secs}s)"))
                    })
                    .unwrap_or_default();
                self.events.emit(AgentEvent::BrowserStage {
                    stage: stage.to_string(),
                    detail,
                });
            }
            "uploading" => {
                let count = ev.data.get("count").and_then(|v| v.as_u64()).unwrap_or(0);
                self.events.emit(AgentEvent::BrowserStage {
                    stage: "uploading".into(),
                    detail: format!("attaching {count} file(s)"),
                });
            }
            "submitted" => {
                let chars = ev.data.get("chars").and_then(|v| v.as_u64()).unwrap_or(0);
                let sid = ev
                    .data
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.events.emit(AgentEvent::BrowserStage {
                    stage: "waiting_stream".into(),
                    detail: format!("sent {chars}c ({sid})"),
                });
            }
            "cache_hit" => {
                self.events.emit(AgentEvent::BrowserStage {
                    stage: "cache_hit".into(),
                    detail: "reused cached response".into(),
                });
            }
            "stream_alive" => {
                self.events.emit(AgentEvent::StreamAlive);
            }
            _ => {}
        }
    }
}

impl AgentBackend for ServiceAgentBackend {
    fn set_events(&mut self, events: EventSink) {
        self.events = events;
    }
    fn set_cancel(&mut self, cancel: CancelToken) {
        self.cancel = cancel;
    }
    fn supports_native_tools(&mut self) -> bool {
        self.native_tools
    }
    fn context_window(&mut self) -> Option<u32> {
        self.provider_info.as_ref().and_then(|p| p.context_window)
    }
    fn add_artifacts(&mut self, artifacts: &[String]) -> Result<(), String> {
        self.artifacts.extend(artifacts.iter().cloned());
        Ok(())
    }
    fn set_step_artifacts(&mut self, artifacts: &[String]) -> Result<(), String> {
        self.step_artifacts = artifacts.to_vec();
        Ok(())
    }
    fn reset_session(&mut self) -> Result<(), String> {
        self.close_ephemeral_provider_session();
        self.provider_session_id = None;
        self.sync_ephemeral_lease();
        if self.lifecycle == ProviderSessionLifecycle::RetainForSession && !self.is_api_transport()
        {
            let _ = self
                .service
                .store
                .set_session_provider_session_id(&self.session_id, None);
            if let Some(bridge) = &self.lease_bridge {
                bridge.on_retained_session_changed();
            }
        }
        Ok(())
    }
    fn ask_step(
        &mut self,
        prompt: &str,
        is_first_step: bool,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        let req = AgentStepRequest {
            step: 1,
            messages: vec![Message {
                role: Role::User,
                blocks: vec![Block::Text {
                    text: prompt.to_string(),
                }],
            }],
            compacted_messages: None,
            tools: Vec::new(),
            tool_choice: crate::domain::ToolChoice::Unspecified,
            is_first_step,
            fallback_prompt: prompt.to_string(),
            initial_prompt: None,
            idle_timeout_secs: None,
            first_byte_timeout_secs: None,
        };
        let resp = self.ask_structured(&req, on_chunk)?;
        Ok(resp.text)
    }

    fn ask_structured(
        &mut self,
        req: &AgentStepRequest,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<AgentStepResponse, String> {
        if req.compacted_messages.is_some() {
            let _ = self.reset_session();
        }
        let use_structured = self.native_tools
            && (!req.tools.is_empty()
                || !req.messages.is_empty()
                || req.compacted_messages.is_some());
        let messages = if use_structured {
            req.compacted_messages
                .clone()
                .unwrap_or_else(|| req.messages.clone())
        } else {
            vec![Message::user(req.fallback_prompt.clone())]
        };

        let mut turn_req = TurnRequest {
            account_id: self.account_id.clone(),
            session_id: self.provider_session_id.clone(),
            mode: if self.is_api_transport() {
                SessionMode::Temporary
            } else {
                SessionMode::from_temporary(self.temporary)
            },
            retention: SessionRetention::Retain,
            // Retained TUI sessions track `provider_session_id` explicitly in Core DB.
            // Never set `reuse_scope` here so the HTTP `/v1` prefix-cache 2-session cap
            // in `Service::prepare_run_session` cannot evict live concurrent TUI sessions.
            reuse_scope: None,
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            messages,
            artifacts: std::mem::take(&mut self.artifacts),
            ephemeral_artifacts: std::mem::take(&mut self.step_artifacts),
            tools: if self.native_tools {
                req.tools.clone()
            } else {
                Vec::new()
            },
            tool_choice: if self.native_tools && !req.tools.is_empty() {
                match &req.tool_choice {
                    crate::domain::ToolChoice::Unspecified => crate::domain::ToolChoice::Auto,
                    other => other.clone(),
                }
            } else {
                crate::domain::ToolChoice::Unspecified
            },
            parallel_tool_calls: true,
            generate_image: false,
            idempotency_key: None,
            timeout_secs: req.idle_timeout_secs.unwrap_or(300),
            first_byte_timeout_secs: req.first_byte_timeout_secs.or(req.idle_timeout_secs),
            output_token_hint: None,
            temperature: None,
            top_p: None,
            stop: Vec::new(),
            response_format: None,
            omit_tool_contract: false,
        };
        if !use_structured {
            self.apply_prompt_transport(
                &mut turn_req,
                &req.fallback_prompt,
                req.initial_prompt.as_ref(),
            )?;
        }

        let rt = self
            .runtime
            .clone()
            .or_else(|| tokio::runtime::Handle::try_current().ok())
            .ok_or_else(|| "no active Tokio runtime handle for ServiceAgentBackend".to_string())?;
        let turn_id = rt
            .block_on(self.service.submit_async(turn_req))
            .map_err(|e| e.message)?;
        let mut sub = self.service.subscribe_run(&turn_id);
        let mut after_seq = 0i64;
        let mut emitted = String::new();

        loop {
            if self.cancel.is_cancelled() {
                let _ = self.service.cancel(&turn_id);
                return Err("cancelled".into());
            }
            sub.mark_seen();
            loop {
                let events = self
                    .service
                    .read_events(&turn_id, after_seq)
                    .map_err(|e| e.message)?;
                let count = events.len();
                for ev in events {
                    after_seq = ev.sequence;
                    self.forward_event(req.step.max(1), &ev, &mut emitted, on_chunk);
                }
                if count < 256 {
                    break;
                }
            }

            if self.service.is_run_active_fast(&turn_id) == Some(true) {
                let cancel = self.cancel.clone();
                rt.block_on(async {
                    tokio::select! {
                        _ = cancel.cancelled() => {}
                        _ = sub.wait() => {}
                    }
                });
                continue;
            }

            let run = self.service.snapshot(&turn_id).map_err(|e| e.message)?;
            match run.state.as_str() {
                "completed" => {
                    // Drain any final events written right before completion.
                    while let Ok(tail) = self.service.read_events(&turn_id, after_seq) {
                        let count = tail.len();
                        for ev in tail {
                            after_seq = ev.sequence;
                            self.forward_event(req.step.max(1), &ev, &mut emitted, on_chunk);
                        }
                        if count < 256 {
                            break;
                        }
                    }
                    let result = run
                        .result
                        .ok_or_else(|| "turn completed without result".to_string())?;
                    if result.text.starts_with(&emitted) && result.text.len() > emitted.len() {
                        on_chunk(&result.text[emitted.len()..]);
                    }
                    if !result.session_id.is_empty() {
                        self.provider_session_id = Some(result.session_id.clone());
                        self.sync_ephemeral_lease();
                        if self.lifecycle == ProviderSessionLifecycle::RetainForSession
                            && !self.is_api_transport()
                        {
                            let _ = self.service.store.set_session_provider_session_id(
                                &self.session_id,
                                Some(&result.session_id),
                            );
                            if let Some(bridge) = &self.lease_bridge {
                                bridge.on_retained_session_changed();
                            }
                        }
                    }
                    if let Some(model) = &result.model {
                        self.events.emit(AgentEvent::ModelInfo {
                            model: model.clone(),
                        });
                    }
                    if let Some(usage) = &result.usage {
                        self.events.emit(AgentEvent::StepUsage {
                            input_tokens: usage.input_tokens,
                            output_tokens: usage.output_tokens,
                            cached_tokens: usage.cached_tokens,
                            reasoning_tokens: usage.reasoning_tokens,
                        });
                    }
                    return Ok(AgentStepResponse {
                        text: result.text,
                        tool_calls: result.tool_calls,
                        thoughts: result.thoughts,
                        timing: result.timing,
                        usage: result.usage,
                        finish_reason: result.finish_reason,
                    });
                }
                "failed" | "cancelled" | "interrupted" => {
                    // Drain any trailing events (e.g. text_delta / partial_text) written
                    // right before the terminal failure so callers preserve partial text.
                    while let Ok(tail) = self.service.read_events(&turn_id, after_seq) {
                        let count = tail.len();
                        for ev in tail {
                            after_seq = ev.sequence;
                            self.forward_event(req.step.max(1), &ev, &mut emitted, on_chunk);
                        }
                        if count < 256 {
                            break;
                        }
                    }
                    if run
                        .error
                        .as_ref()
                        .is_some_and(|e| e.code == ErrorCode::SessionUnavailable)
                    {
                        let _ = self.reset_session();
                    }
                    let msg = run
                        .error
                        .map(|e| e.message)
                        .unwrap_or_else(|| format!("turn {}", run.state));
                    return Err(msg);
                }
                _ => {
                    let cancel = self.cancel.clone();
                    rt.block_on(async {
                        tokio::select! {
                            _ = cancel.cancelled() => {}
                            _ = sub.wait() => {}
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{Account, AuthMode, Session, TurnResult},
        provider::ProviderCapabilities,
        rpc::pb,
        service::{Backend, Emit},
        store::Store,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ApiStubBackend;
    impl Backend for ApiStubBackend {
        fn provider_info(&self, provider_id: &str) -> Option<ProviderInfo> {
            (provider_id == "deepseek").then(|| ProviderInfo {
                id: "deepseek".into(),
                name: "DeepSeek".into(),
                version: "v1".into(),
                transport: ProviderTransport::Api,
                kind: "openai_compat".into(),
                source: "runtime".into(),
                endpoint: None,
                default_model: "deepseek-chat".into(),
                capabilities: ProviderCapabilities {
                    native_tools: true,
                    ..Default::default()
                },
                auth_mode: AuthMode::ApiKey,
                preset: Some("deepseek".into()),
                context_window: Some(128_000),
                warnings: Vec::new(),
                inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                allow_anonymous: false,
                first_byte_timeout_secs: Some(45),
            })
        }
        fn generate(
            &self,
            _: &Account,
            _: &mut Session,
            _: &TurnRequest,
            _: CancelToken,
            _: Emit<'_>,
        ) -> crate::domain::Result<TurnResult> {
            unreachable!()
        }
        fn close(&self, _: &Account, _: &Session) -> crate::domain::Result<()> {
            Ok(())
        }
    }

    struct CountingLeaseBridge {
        retained_changes: AtomicUsize,
    }
    impl ProviderSessionLeaseBridge for CountingLeaseBridge {
        fn on_retained_session_changed(&self) {
            self.retained_changes.fetch_add(1, Ordering::SeqCst);
        }
        fn register_ephemeral_lease(&self) -> u64 {
            1
        }
        fn set_ephemeral_lease(&self, _lease_id: u64, _local_provider_session_id: Option<String>) {}
        fn release_ephemeral_lease(&self, _lease_id: u64) {}
    }

    #[test]
    fn switching_retained_session_from_web_to_api_clears_stale_web_binding_and_notifies_leases() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .put(
                "local",
                "account",
                "deepseek",
                &Account {
                    id: "deepseek".into(),
                    provider: "deepseek".into(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: true,
                },
            )
            .unwrap();

        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "switch-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("web-to-api".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        store
            .set_session_provider_session_id(&session.id, Some("web-ps-1"))
            .unwrap();
        store
            .set_session_prompt_digest(&session.id, Some("digest-web-1"))
            .unwrap();

        let service = Service::new(store.clone(), Arc::new(ApiStubBackend)).unwrap();
        let bridge = Arc::new(CountingLeaseBridge {
            retained_changes: AtomicUsize::new(0),
        });
        let factory = service_backend_factory_with_lease_bridge(
            service,
            Some(Arc::clone(&bridge) as Arc<dyn ProviderSessionLeaseBridge>),
        );

        let make_spec = |lifecycle: ProviderSessionLifecycle| RunBackendSpec {
            workspace: ws.clone(),
            session: session.clone(),
            profile: pb::AgentProfile {
                id: "coding".into(),
                ..Default::default()
            },
            model_selection: Some(pb::ModelSelection {
                account_id: "deepseek".into(),
                model: Some("deepseek-chat".into()),
                thinking: None,
            }),
            temporary: false,
            lifecycle,
        };

        // 1. OneShotSubagent on an API account must NOT disturb the parent session's Web binding.
        let _sub = factory(&make_spec(ProviderSessionLifecycle::OneShotSubagent)).unwrap();
        assert_eq!(
            store
                .get_session_provider_session_id(&session.id)
                .unwrap()
                .as_deref(),
            Some("web-ps-1")
        );
        assert_eq!(bridge.retained_changes.load(Ordering::SeqCst), 0);

        // 2. Switching the retained session to an API account clears stale Web binding & digest
        //    and triggers lease recomputation once.
        let mut retained = factory(&make_spec(ProviderSessionLifecycle::RetainForSession)).unwrap();
        assert!(retained.supports_native_tools());
        assert_eq!(
            store.get_session_provider_session_id(&session.id).unwrap(),
            None
        );
        assert_eq!(store.get_session_prompt_digest(&session.id).unwrap(), None);
        assert_eq!(bridge.retained_changes.load(Ordering::SeqCst), 1);

        // 3. Subsequent API turns on the already-cleared session must not trigger redundant lease recomputes.
        let _retained2 = factory(&make_spec(ProviderSessionLifecycle::RetainForSession)).unwrap();
        assert_eq!(bridge.retained_changes.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_retained_turn_uses_temporary_mode_and_closes_provider_session_on_drop() {
        use crate::domain::{SessionState, StepTiming};

        struct RecordingApiBackend;
        impl Backend for RecordingApiBackend {
            fn provider_info(&self, provider_id: &str) -> Option<ProviderInfo> {
                ApiStubBackend.provider_info(provider_id)
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> crate::domain::Result<TurnResult> {
                assert_eq!(
                    request.mode,
                    SessionMode::Temporary,
                    "run-scoped API turns must use Temporary provider sessions"
                );
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "ok".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 1,
                    model: Some("deepseek-chat".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> crate::domain::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .put(
                "local",
                "account",
                "deepseek",
                &Account {
                    id: "deepseek".into(),
                    provider: "deepseek".into(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: true,
                },
            )
            .unwrap();
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "api-drop-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let core_ses = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("api-drop".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let service = Service::new(store.clone(), Arc::new(RecordingApiBackend)).unwrap();
        let factory = service_backend_factory(service);
        let spec = RunBackendSpec {
            workspace: ws,
            session: core_ses.clone(),
            profile: pb::AgentProfile {
                id: "coding".into(),
                ..Default::default()
            },
            model_selection: Some(pb::ModelSelection {
                account_id: "deepseek".into(),
                model: Some("deepseek-chat".into()),
                thinking: None,
            }),
            temporary: false,
            lifecycle: ProviderSessionLifecycle::RetainForSession,
        };

        let store_for_blocking = store.clone();
        tokio::task::spawn_blocking(move || {
            let mut backend = factory(&spec).unwrap();
            let mut out = String::new();
            let reply = backend
                .ask_step("hello api", true, &mut |chunk| out.push_str(chunk))
                .unwrap();
            assert_eq!(reply, "ok");
            assert_eq!(
                store_for_blocking
                    .get_session_provider_session_id(&core_ses.id)
                    .unwrap(),
                None
            );
            drop(backend);
        })
        .await
        .unwrap();

        // Wait briefly for Drop's spawned close_session task to complete.
        let mut closed = false;
        for _ in 0..40 {
            let sessions = store.list::<Session>("local", "session").unwrap();
            if sessions.len() == 1
                && sessions[0].state == SessionState::Closed
                && sessions[0].history.is_empty()
            {
                closed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            closed,
            "dropping API ServiceAgentBackend must close its temporary provider session and clear history: {:?}",
            store.list::<Session>("local", "session").unwrap()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn web_prompt_transport_covers_inline_hybrid_context_split_and_non_opt_in_fallback() {
        use crate::{
            agent::prompts::{InstructionBlock, LoadedPrompts, PromptContext},
            domain::StepTiming,
        };
        use std::sync::Mutex;

        struct RecordedWebTurn {
            message: String,
            artifacts: Vec<String>,
        }

        struct RecordingWebBackend {
            turns: Arc<Mutex<Vec<RecordedWebTurn>>>,
        }
        impl Backend for RecordingWebBackend {
            fn provider_info(&self, provider_id: &str) -> Option<ProviderInfo> {
                let inline_first_turn = match provider_id {
                    "gemini-web" => true,
                    "claude-web" => false,
                    _ => return None,
                };
                Some(ProviderInfo {
                    id: provider_id.into(),
                    name: provider_id.into(),
                    version: "v1".into(),
                    transport: ProviderTransport::Web,
                    kind: "web_provider".into(),
                    source: "builtin".into(),
                    endpoint: None,
                    default_model: format!("{provider_id}-default"),
                    capabilities: ProviderCapabilities {
                        browser_auth: true,
                        file_uploads: true,
                        prompt_file_transport: true,
                        inline_first_turn_prompt: inline_first_turn,
                        ..Default::default()
                    },
                    auth_mode: AuthMode::Browser,
                    preset: None,
                    context_window: None,
                    warnings: Vec::new(),
                    inline_prompt_chars: 4_000,
                    allow_anonymous: true,
                    first_byte_timeout_secs: None,
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> crate::domain::Result<TurnResult> {
                let text = request
                    .messages
                    .iter()
                    .flat_map(|m| m.blocks.iter())
                    .filter_map(|b| match b {
                        Block::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                self.turns.lock().unwrap().push(RecordedWebTurn {
                    message: text,
                    artifacts: request.artifacts.clone(),
                });
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "done".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 1,
                    model: None,
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> crate::domain::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for (acct, prov) in [("gemini", "gemini-web"), ("claude", "claude-web")] {
            store
                .put(
                    "local",
                    "account",
                    acct,
                    &Account {
                        id: acct.into(),
                        provider: prov.into(),
                        state: "ready".into(),
                        identity: None,
                        label: None,
                        browser: None,
                        api_key_env: None,
                        user_field: None,
                        header_names: Vec::new(),
                        credentials_configured: true,
                    },
                )
                .unwrap();
        }
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "web-transport-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();

        let recorded = Arc::new(Mutex::new(Vec::<RecordedWebTurn>::new()));
        let service = Service::new(
            store.clone(),
            Arc::new(RecordingWebBackend {
                turns: Arc::clone(&recorded),
            }),
        )
        .unwrap();
        let factory = service_backend_factory(service);

        let make_spec = |session: pb::Session, account: &str| RunBackendSpec {
            workspace: ws.clone(),
            session,
            profile: pb::AgentProfile {
                id: "coding".into(),
                ..Default::default()
            },
            model_selection: Some(pb::ModelSelection {
                account_id: account.into(),
                model: None,
                thinking: None,
            }),
            temporary: false,
            lifecycle: ProviderSessionLifecycle::OneShotSubagent,
        };

        let build_doc = |blocks: Vec<InstructionBlock>, prior: Option<String>, task: &str| {
            let loaded = LoadedPrompts {
                instruction_blocks: blocks,
                ..Default::default()
            };
            loaded.build_initial_prompt(
                &PromptContext {
                    workspace_root: dir.path(),
                    ast_note: "",
                    shell_note: "",
                    subagent_note: "",
                    max_calls: 8,
                    tools_block: "- read_file(path: str) — Read\n- web_fetch(url: str) — Fetch",
                    user_task: task,
                    is_web_provider: true,
                },
                prior,
            )
        };

        let ses_inline = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("inline".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let ses_hybrid = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("hybrid".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let ses_claude = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("claude".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let small_doc = build_doc(vec![], None, "Read src/main.rs");
        let small_rendered = small_doc.render_inline();
        let hybrid_doc = build_doc(
            vec![InstructionBlock {
                source: "AGENTS.md".into(),
                path: dir.path().join("AGENTS.md"),
                content: "Large workspace convention. ".repeat(150),
            }],
            Some("User: earlier\nAssistant: reply".into()),
            "Inspect lib.rs",
        );
        let hybrid_rendered = hybrid_doc.render_inline();

        let stages = Arc::new(Mutex::new(Vec::<String>::new()));
        let stages_ref = Arc::clone(&stages);
        let factory_ref = Arc::clone(&factory);
        let spec_inline = make_spec(ses_inline, "gemini");
        let spec_hybrid = make_spec(ses_hybrid, "gemini");
        let spec_claude = make_spec(ses_claude, "claude");

        tokio::task::spawn_blocking(move || {
            let make_events = |stages_ref: Arc<Mutex<Vec<String>>>| {
                EventSink::new(move |ev| {
                    if let AgentEvent::BrowserStage { stage, .. } = ev {
                        stages_ref.lock().unwrap().push(stage);
                    }
                })
            };

            // 1. gemini-web + short first turn -> Path 1 (Inline, 0 attachments)
            let mut b1 = factory_ref(&spec_inline).unwrap();
            b1.set_events(make_events(Arc::clone(&stages_ref)));
            let r1 = AgentStepRequest {
                step: 1,
                messages: vec![],
                compacted_messages: None,
                tools: vec![],
                tool_choice: crate::domain::ToolChoice::Unspecified,
                is_first_step: true,
                fallback_prompt: small_rendered.clone(),
                initial_prompt: Some(small_doc.clone()),
                idle_timeout_secs: None,
                first_byte_timeout_secs: None,
            };
            b1.ask_structured(&r1, &mut |_| {}).unwrap();

            // 2. gemini-web + large AGENTS.md -> Path 2 (Hybrid context attachment)
            let mut b2 = factory_ref(&spec_hybrid).unwrap();
            b2.set_events(make_events(Arc::clone(&stages_ref)));
            let r2 = AgentStepRequest {
                step: 1,
                messages: vec![],
                compacted_messages: None,
                tools: vec![],
                tool_choice: crate::domain::ToolChoice::Unspecified,
                is_first_step: true,
                fallback_prompt: hybrid_rendered,
                initial_prompt: Some(hybrid_doc),
                idle_timeout_secs: None,
                first_byte_timeout_secs: None,
            };
            b2.ask_structured(&r2, &mut |_| {}).unwrap();

            // 3. claude-web (inline_first_turn_prompt=false) + short first turn -> Path 3 (Full attachment)
            let mut b3 = factory_ref(&spec_claude).unwrap();
            b3.set_events(make_events(Arc::clone(&stages_ref)));
            let r3 = AgentStepRequest {
                step: 1,
                messages: vec![],
                compacted_messages: None,
                tools: vec![],
                tool_choice: crate::domain::ToolChoice::Unspecified,
                is_first_step: true,
                fallback_prompt: small_rendered,
                initial_prompt: Some(small_doc),
                idle_timeout_secs: None,
                first_byte_timeout_secs: None,
            };
            b3.ask_structured(&r3, &mut |_| {}).unwrap();
        })
        .await
        .unwrap();

        let turns = recorded.lock().unwrap();
        assert_eq!(turns.len(), 3);

        // Turn 0: gemini-web inline
        assert!(turns[0].artifacts.is_empty());
        assert!(turns[0].message.contains("How this chat works:"));
        assert!(turns[0].message.contains("Read src/main.rs"));

        // Turn 1: gemini-web hybrid context attachment
        assert_eq!(turns[1].artifacts.len(), 1);
        assert!(turns[1].message.chars().count() <= 4_000);
        assert!(turns[1].message.contains("How this chat works:"));
        assert!(turns[1].message.contains("- web_fetch(url: str)"));
        assert!(turns[1].message.contains("Inspect lib.rs"));
        assert!(turns[1].message.contains("volvoxcode-context-"));

        // Turn 2: claude-web full prompt attachment
        assert_eq!(turns[2].artifacts.len(), 1);
        assert!(turns[2].message.contains("volvoxcode-prompt-"));
        assert!(!turns[2].message.contains("How this chat works:"));

        let observed_stages = stages.lock().unwrap();
        assert!(observed_stages.iter().any(|s| s == "context_attachment"));
        assert!(observed_stages.iter().any(|s| s == "prompt_attachment"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_turn_drains_partial_text_into_on_chunk_without_duplication() {
        struct CutStreamBackend;
        impl Backend for CutStreamBackend {
            fn provider_info(&self, provider_id: &str) -> Option<ProviderInfo> {
                ApiStubBackend.provider_info(provider_id)
            }
            fn generate(
                &self,
                _: &Account,
                _: &mut Session,
                _: &TurnRequest,
                _: CancelToken,
                emit: Emit<'_>,
            ) -> crate::domain::Result<TurnResult> {
                emit("text_delta", serde_json::json!({"text": "PARTIAL "}))?;
                emit(
                    "partial_text",
                    serde_json::json!({"text": "PARTIAL answer", "chars": 14}),
                )?;
                Err(crate::domain::ServiceError::new(
                    ErrorCode::TransportDisconnected,
                    "sse",
                    "stream ended without finish_reason or [DONE] (partial text: 14 chars)",
                ))
            }
            fn close(&self, _: &Account, _: &Session) -> crate::domain::Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .put(
                "local",
                "account",
                "deepseek",
                &Account {
                    id: "deepseek".into(),
                    provider: "deepseek".into(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: true,
                },
            )
            .unwrap();
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "cut-drain-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let core_ses = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    title: Some("cut-drain".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let service = Service::new(store.clone(), Arc::new(CutStreamBackend)).unwrap();
        let factory = service_backend_factory(service);
        let spec = RunBackendSpec {
            workspace: ws,
            session: core_ses,
            profile: pb::AgentProfile {
                id: "chat".into(),
                ..Default::default()
            },
            model_selection: Some(pb::ModelSelection {
                account_id: "deepseek".into(),
                model: Some("deepseek-chat".into()),
                thinking: None,
            }),
            temporary: true,
            lifecycle: ProviderSessionLifecycle::RetainForSession,
        };

        let (streamed, err) = tokio::task::spawn_blocking(move || {
            let mut backend = factory(&spec).unwrap();
            let mut out = String::new();
            let req = AgentStepRequest {
                step: 1,
                messages: vec![crate::domain::Message::user("hi")],
                compacted_messages: None,
                tools: vec![],
                tool_choice: crate::domain::ToolChoice::Unspecified,
                is_first_step: true,
                fallback_prompt: "hi".into(),
                initial_prompt: None,
                idle_timeout_secs: None,
                first_byte_timeout_secs: None,
            };
            let err = backend
                .ask_structured(&req, &mut |chunk| out.push_str(chunk))
                .unwrap_err();
            (out, err)
        })
        .await
        .unwrap();

        assert_eq!(streamed, "PARTIAL answer");
        assert!(
            err.contains("stream ended without finish_reason or [DONE]"),
            "unexpected err: {err}"
        );
    }
}
