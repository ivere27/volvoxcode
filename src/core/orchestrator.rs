//! SessionOrchestrator: per-session serialization, atomic SendInput (Start/Steer/Queue),
//! CodingAgent execution with multi-turn timeline history, instructions, browser/MCP bridges,
//! per-call InteractionGate approvals, thoughts persistence, and dual EventBus publishing.
use crate::{
    agent::{
        sandbox, AgentBackend, AgentConfig, AgentEvent, ApprovalOutcome, CancelToken, CodingAgent,
        EventSink, OutputStream, RunControl, SharedApprovalPolicy, SteerInbox, ToolApprovalGate,
        ToolApprovalPolicy,
    },
    core::{
        event_bus::{GlobalEventBus, SessionEventBus},
        interaction_gate::InteractionGate,
        model::{
            effective_policy, pack_for_tool, retry_hint_from_str, run_state_from_str, PACK_SHELL,
        },
        subagent::{CoreSubagentRunner, SubagentRegistry},
    },
    domain::{
        digest, now_ms, Account, Block, Message, ProviderTransport, Result, Role, ServiceError,
    },
    rpc::pb,
    secrets::SecretStore,
    service::Service,
    store::{thoughts::RunThoughtContext, Store},
    tools::{
        assemble_for_policy, connect_workspace_servers, BrowserFetchRequest, BrowserRuntime,
        BuiltinRuntime, ToolError, ToolResponse,
    },
};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Instant,
};

/// Maximum byte length carried inline by ephemeral `pb::ToolFinished` events.
/// Outputs larger than this are truncated at a UTF-8 char boundary with `output_truncated = true`;
/// the full output remains durably stored in the committed `TimelineItem::ToolExecution`.
pub(crate) const TOOL_FINISHED_MAX_BYTES: usize = 64 * 1024;

pub(crate) fn truncate_tool_finished_output(output: &str) -> (String, bool) {
    if output.len() <= TOOL_FINISHED_MAX_BYTES {
        return (output.to_string(), false);
    }
    let mut end = TOOL_FINISHED_MAX_BYTES;
    while end > 0 && !output.is_char_boundary(end) {
        end -= 1;
    }
    (output[..end].to_string(), true)
}

/// Controls how the provider backend manages its underlying remote session/tab lifecycle
/// (strictly orthogonal to `Session.temporary` remote chat privacy).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderSessionLifecycle {
    /// Retain and reuse the Session's `provider_session_id` across steps and turns
    /// (applies to both standard and `/temp` multi-turn user Sessions).
    RetainForSession,
    /// Isolated one-shot subagent: never reads/writes the parent's `provider_session_id`
    /// and closes its temporary provider session immediately when dropped.
    OneShotSubagent,
}

#[derive(Debug, Clone)]
pub struct RunBackendSpec {
    pub workspace: pb::Workspace,
    pub session: pb::Session,
    pub profile: pb::AgentProfile,
    pub model_selection: Option<pb::ModelSelection>,
    /// Remote provider chat privacy (`SessionMode::Temporary` + `TempStatsOnly` local thoughts).
    pub temporary: bool,
    /// Local browser tab / `provider_session_id` retention policy for this run.
    pub lifecycle: ProviderSessionLifecycle,
}

pub type BackendFactory =
    Arc<dyn Fn(&RunBackendSpec) -> Result<Box<dyn AgentBackend>> + Send + Sync>;

/// Optional runtime bridges connecting `SessionOrchestrator` and `SpawnAgentTool`
/// to live Chrome browser tools, provider metadata, and workspace MCP `SecretStore`.
#[derive(Clone)]
pub struct RuntimeToolBridges {
    pub service: Arc<Service>,
    pub browser_control: Arc<crate::browser_control::BrowserControlRegistry>,
    pub secrets: SecretStore,
}

impl RuntimeToolBridges {
    pub fn provider_id_for_account(&self, account_id: &str) -> String {
        self.service
            .store
            .get::<Account>("local", "account", account_id)
            .map(|a| a.provider)
            .unwrap_or_default()
    }

    pub fn is_api_account(&self, account_id: &str) -> bool {
        self.service
            .provider_info_for_account(account_id)
            .is_some_and(|info| info.transport == ProviderTransport::Api)
    }

    /// Build a session-scoped [`BrowserRuntime`] port backed by live Chrome CDP bridges.
    pub fn browser_runtime(
        &self,
        default_account_id: String,
        default_session: String,
    ) -> Arc<dyn BrowserRuntime> {
        Arc::new(ScopedBrowserRuntime {
            service: Arc::clone(&self.service),
            browser_control: Arc::clone(&self.browser_control),
            default_account_id,
            default_session,
        })
    }
}

struct ScopedBrowserRuntime {
    service: Arc<Service>,
    browser_control: Arc<crate::browser_control::BrowserControlRegistry>,
    default_account_id: String,
    default_session: String,
}

impl ScopedBrowserRuntime {
    fn resolve_account_id(&self, account_override: Option<&str>) -> String {
        let store = &self.service.store;
        account_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if self.default_account_id.trim().is_empty() {
                    store
                        .resolve_active_account_id()
                        .unwrap_or_else(|_| crate::domain::default_account())
                } else {
                    self.default_account_id.clone()
                }
            })
    }

    fn open_browser_for_account(
        &self,
        acct_id: &str,
    ) -> std::result::Result<(Account, crate::domain::AccountBrowser), ToolError> {
        let store = &self.service.store;
        let account: Account = store
            .get("local", "account", acct_id)
            .map_err(|e| ToolError::exec(e.message))?;
        let is_web_provider = self
            .service
            .provider_info(&account.provider)
            .is_some_and(|info| info.transport == ProviderTransport::Web);
        let browser = if is_web_provider {
            crate::account::ensure_account_browser(store, &account.id)
                .map_err(|e| ToolError::exec(e.message))?
        } else {
            crate::account::ensure_browser_tools_browser(store)
                .map_err(|e| ToolError::exec(e.message))?
        };
        Ok((account, browser))
    }
}

impl BrowserRuntime for ScopedBrowserRuntime {
    fn fetch(
        &self,
        req: BrowserFetchRequest<'_>,
        cancel: &CancelToken,
    ) -> std::result::Result<String, ToolError> {
        let acct_id = self.resolve_account_id(req.account_id);
        let (_, browser) = self.open_browser_for_account(&acct_id)?;
        let out = crate::account::browser_fetch(
            &browser,
            req.url,
            req.wait_ms,
            req.max_chars,
            cancel.clone(),
        )
        .map_err(|e| ToolError::exec(e.message))?;
        Ok(format!(
            "[UNTRUSTED_WEB_PAGE url={} title={}]\n{}\n[/UNTRUSTED_WEB_PAGE]",
            out.url, out.title, out.text
        ))
    }

    fn control(
        &self,
        args: &serde_json::Value,
        cancel: &CancelToken,
    ) -> std::result::Result<ToolResponse, ToolError> {
        // Validate and parse the browser control request BEFORE launching Chrome.
        let account_override = args.get("account_id").and_then(|v| v.as_str());
        let acct_id = self.resolve_account_id(account_override);
        let req = crate::browser_control::request(args, &acct_id, &self.default_session)
            .map_err(ToolError::invalid)?;
        let (account, browser) = self.open_browser_for_account(&acct_id)?;
        let mut out = self
            .browser_control
            .execute(&browser, &account, &req, cancel.clone())
            .map_err(|e| ToolError::exec(e.message))?;
        let mut artifacts = Vec::new();
        if let Some(shot) = out.page.as_mut().and_then(|p| p.screenshot.as_mut()) {
            if !shot.png.is_empty() {
                let art = self
                    .service
                    .store
                    .artifact(
                        &account.id,
                        &format!("{}.png", shot.id),
                        "image/png",
                        &shot.png,
                        "browser",
                    )
                    .map_err(|e| ToolError::exec(e.message))?;
                shot.artifact_id = art.id.clone();
                shot.png.clear();
                artifacts.push(art.id);
            }
        }
        Ok(
            ToolResponse::text(crate::browser_control::format_response(&out))
                .with_artifacts(artifacts),
        )
    }
}

struct ActiveSessionRun {
    run_id: String,
    cancel: CancelToken,
    inbox: SteerInbox,
    queued: VecDeque<QueuedInput>,
    exec_policy: Option<sandbox::SharedExecutionPolicy>,
    approval_policy: Option<SharedApprovalPolicy>,
    pending_policy: Option<pb::ExecutionPolicy>,
}

struct QueuedInput {
    item_id: String,
    prompt_text: String,
    artifacts: Vec<String>,
    parts: Vec<pb::ContentPart>,
    origin: pb::InputOrigin,
    model_override: Option<pb::ModelSelection>,
    trigger_kind: String,
    queued_at_ms: i64,
}

pub struct SessionOrchestrator {
    store: Store,
    session_bus: Arc<SessionEventBus>,
    global_bus: Arc<GlobalEventBus>,
    interactions: Arc<InteractionGate>,
    backend_factory: BackendFactory,
    bridges: Option<Arc<RuntimeToolBridges>>,
    active: Arc<Mutex<HashMap<String, ActiveSessionRun>>>,
    subagent_registry: Arc<SubagentRegistry>,
}

impl SessionOrchestrator {
    pub fn new(
        store: Store,
        session_bus: Arc<SessionEventBus>,
        global_bus: Arc<GlobalEventBus>,
        interactions: Arc<InteractionGate>,
        backend_factory: BackendFactory,
    ) -> Self {
        Self::new_with_bridges(
            store,
            session_bus,
            global_bus,
            interactions,
            backend_factory,
            None,
        )
    }

    pub fn new_with_bridges(
        store: Store,
        session_bus: Arc<SessionEventBus>,
        global_bus: Arc<GlobalEventBus>,
        interactions: Arc<InteractionGate>,
        backend_factory: BackendFactory,
        bridges: Option<Arc<RuntimeToolBridges>>,
    ) -> Self {
        Self {
            store,
            session_bus,
            global_bus,
            interactions,
            backend_factory,
            bridges,
            active: Arc::new(Mutex::new(HashMap::new())),
            subagent_registry: Arc::new(SubagentRegistry::new()),
        }
    }

    pub fn remove_session_subagents(&self, session_id: &str) {
        self.subagent_registry.remove_session(session_id);
    }

    pub fn active_run_count(&self) -> u32 {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).len() as u32
    }

    pub fn is_active(&self, session_id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session_id)
    }

    /// Live-update the active run's `SharedExecutionPolicy` and `SharedApprovalPolicy`
    /// when session policy changes mid-run (e.g. `/mode yolo`, `/sandbox`, `/permissions`).
    /// If the run is still initializing (`run_blocking` has not yet attached its live handles),
    /// buffers the policy in `pending_policy` so `run_blocking` applies it atomically on attach.
    /// Returns `true` if an active run received or queued the live update.
    pub fn update_active_policy(&self, session_id: &str, policy: &pb::ExecutionPolicy) -> bool {
        let mut active_map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = active_map.get_mut(session_id) else {
            return false;
        };
        let mut updated = false;
        if let Some(shared_exec) = &active.exec_policy {
            shared_exec.replace(sandbox::ExecutionPolicy::from_proto(policy));
            updated = true;
        }
        if let Some(shared_approval) = &active.approval_policy {
            shared_approval.replace(build_agent_approval_policy(policy));
            updated = true;
        }
        if updated {
            active.pending_policy = None;
            true
        } else {
            active.pending_policy = Some(policy.clone());
            true
        }
    }

    /// Unified idempotent input entry point.
    /// Holds the session map lock across idempotency check and active reservation to eliminate TOCTOU.
    pub fn send_input(
        self: &Arc<Self>,
        req: pb::SendInputRequest,
        trigger_kind: &str,
    ) -> Result<pb::SendInputResponse> {
        let session = self.store.get_session(&req.session_id)?;
        let req_hash = digest(&serde_json::to_vec(&req.parts).unwrap_or_default());

        let (prompt_text, artifacts) = extract_parts(&req.parts);
        if prompt_text.trim().is_empty() && artifacts.is_empty() {
            return Err(ServiceError::invalid(
                "SendInput requires at least one text or artifact part",
            ));
        }

        let origin = req.origin.clone().unwrap_or_else(|| pb::InputOrigin {
            channel_id: "local".into(),
            actor_id: "owner".into(),
            actor_name: "Owner".into(),
            external_message_id: None,
        });

        let busy_policy = if req.busy_policy == pb::BusyPolicy::Unspecified as i32 {
            pb::BusyPolicy::Steer as i32
        } else {
            req.busy_policy
        };

        // Hold `active_map` lock across idempotency verification and run reservation (atomic per session).
        let mut active_map = self.active.lock().unwrap_or_else(|e| e.into_inner());

        // 1. Idempotency check
        if let Some(existing) =
            self.store
                .check_idempotency(&req.session_id, &req.idempotency_key, &req_hash)?
        {
            return Ok(pb::SendInputResponse {
                item_id: existing.item_id,
                seq: existing.seq,
                disposition: pb::InputDisposition::Deduplicated as i32,
                run_id: existing.run_id,
            });
        }

        // 2. Check if this session already has an active Run
        if let Some(active) = active_map.get_mut(&session.id) {
            if busy_policy == pb::BusyPolicy::Reject as i32 {
                return Err(ServiceError::conflict(
                    "session already has an active run (busy_policy=REJECT)",
                ));
            }
            let steered = busy_policy == pb::BusyPolicy::Steer as i32;
            let active_run_id = active.run_id.clone();

            let item = self.store.append_timeline_item(pb::TimelineItem {
                id: String::new(),
                session_id: session.id.clone(),
                seq: 0,
                run_id: Some(active_run_id.clone()),
                created_at_ms: now_ms(),
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: Some(origin.clone()),
                    parts: req.parts.clone(),
                    steered,
                })),
            })?;
            self.session_bus.publish_item(item.clone());

            let disposition = if steered {
                active.inbox.push_with_artifacts(prompt_text, artifacts);
                pb::InputDisposition::SteeredActiveRun as i32
            } else {
                active.queued.push_back(QueuedInput {
                    item_id: item.id.clone(),
                    prompt_text,
                    artifacts,
                    parts: req.parts.clone(),
                    origin,
                    model_override: req.model_override.clone(),
                    trigger_kind: trigger_kind.to_string(),
                    queued_at_ms: now_ms(),
                });
                pb::InputDisposition::QueuedNextRun as i32
            };

            let _ = self.store.record_idempotency(
                &session.id,
                &req.idempotency_key,
                &req_hash,
                &item.id,
                item.seq,
                Some(&active_run_id),
            );
            return Ok(pb::SendInputResponse {
                item_id: item.id,
                seq: item.seq,
                disposition,
                run_id: Some(active_run_id),
            });
        }

        // 3. Session is IDLE: create a new Run, persist user item, and register active atomically.
        let run = self.store.create_run(&session.id, trigger_kind, &origin)?;
        let item = match self.store.append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: session.id.clone(),
            seq: 0,
            run_id: Some(run.id.clone()),
            created_at_ms: now_ms(),
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: Some(origin.clone()),
                parts: req.parts.clone(),
                steered: false,
            })),
        }) {
            Ok(item) => item,
            Err(err) => {
                let _ = self
                    .store
                    .finish_run(&run.id, "failed", None, None, None, 0);
                return Err(err);
            }
        };

        let cancel = CancelToken::new();
        let inbox = SteerInbox::default();
        active_map.insert(
            session.id.clone(),
            ActiveSessionRun {
                run_id: run.id.clone(),
                cancel: cancel.clone(),
                inbox: inbox.clone(),
                queued: VecDeque::new(),
                exec_policy: None,
                approval_policy: None,
                pending_policy: None,
            },
        );
        let _ = self.store.record_idempotency(
            &session.id,
            &req.idempotency_key,
            &req_hash,
            &item.id,
            item.seq,
            Some(&run.id),
        );
        drop(active_map);

        self.session_bus.publish_item(item.clone());

        // Auto-title session if untitled
        if session.title.trim().is_empty() && !prompt_text.trim().is_empty() {
            let auto_title: String = prompt_text.trim().chars().take(60).collect();
            let _ = self.store.update_session(pb::UpdateSessionRequest {
                id: session.id.clone(),
                title: Some(auto_title),
                profile_id: None,
                model: None,
                policy_override: None,
                archived: None,
                clear_model: false,
                clear_policy_override: false,
            });
        }

        self.session_bus.clear_ephemeral(&session.id);
        self.spawn_run_task(
            session.id.clone(),
            run.id.clone(),
            item.seq,
            prompt_text,
            artifacts,
            req.model_override,
            cancel,
            inbox,
        );

        Ok(pb::SendInputResponse {
            item_id: item.id,
            seq: item.seq,
            disposition: pb::InputDisposition::StartedRun as i32,
            run_id: Some(run.id),
        })
    }

    pub fn cancel_run(&self, session_id: &str, expected_run_id: Option<&str>) -> Result<()> {
        let map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = map.get(session_id) {
            if let Some(expected) = expected_run_id.filter(|s| !s.trim().is_empty()) {
                if active.run_id != expected {
                    // Guard against stale cancel killing a newer Run on the same session.
                    return Ok(());
                }
            }
            active.cancel.cancel();
        }
        Ok(())
    }

    pub fn list_queued_inputs(&self, session_id: &str) -> Vec<pb::QueuedInput> {
        let map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = map.get(session_id) else {
            return Vec::new();
        };
        active
            .queued
            .iter()
            .map(|q| pb::QueuedInput {
                item_id: q.item_id.clone(),
                session_id: session_id.to_string(),
                origin: Some(q.origin.clone()),
                parts: q.parts.clone(),
                model_override: q.model_override.clone(),
                queued_at_ms: q.queued_at_ms,
            })
            .collect()
    }

    pub fn cancel_queued_input(&self, session_id: &str, item_id: &str) -> Result<()> {
        let mut map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = map.get_mut(session_id) else {
            return Err(ServiceError::not_found(format!(
                "queued input not found: {item_id}"
            )));
        };
        let before = active.queued.len();
        active.queued.retain(|q| q.item_id != item_id);
        if active.queued.len() == before {
            return Err(ServiceError::not_found(format!(
                "queued input not found: {item_id}"
            )));
        }
        Ok(())
    }

    pub fn cancel_all(&self) {
        let map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        for active in map.values() {
            active.cancel.cancel();
        }
    }

    /// Releases any held remote provider session (e.g. a retained `/temp` Worker tab) when a
    /// Volvox session is deleted.
    pub fn close_provider_session_for(&self, session_id: &str) {
        let Some(bridges) = self.bridges.as_ref() else {
            return;
        };
        let Ok(Some(provider_sid)) = self.store.get_session_provider_session_id(session_id) else {
            return;
        };
        if provider_sid.trim().is_empty() {
            return;
        }
        let service = Arc::clone(&bridges.service);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = service.close_session(&provider_sid).await;
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_run_task(
        self: &Arc<Self>,
        session_id: String,
        run_id: String,
        user_item_seq: i64,
        prompt_text: String,
        artifacts: Vec<String>,
        model_override: Option<pb::ModelSelection>,
        cancel: CancelToken,
        inbox: SteerInbox,
    ) {
        let orch = Arc::clone(self);
        let rt = tokio::runtime::Handle::current();
        tokio::spawn(async move {
            let started = Instant::now();
            if let Ok(updated) = orch.store.set_session_runtime_state(
                &session_id,
                pb::SessionStatus::Running,
                Some(&run_id),
            ) {
                orch.session_bus.publish(pb::SessionEvent {
                    session_id: session_id.clone(),
                    seq: updated.last_seq,
                    at_ms: now_ms(),
                    ephemeral: false,
                    payload: Some(pb::session_event::Payload::SessionUpdated(updated.clone())),
                });
                orch.global_bus
                    .publish(pb::global_event::Payload::SessionChanged(updated));
            }
            orch.session_bus.publish(pb::SessionEvent {
                session_id: session_id.clone(),
                seq: 0,
                at_ms: now_ms(),
                ephemeral: false,
                payload: Some(pb::session_event::Payload::RunChanged(
                    pb::RunStatusChanged {
                        run_id: run_id.clone(),
                        state: pb::RunState::Running as i32,
                        error: None,
                        usage: None,
                        elapsed_ms: 0,
                    },
                )),
            });

            let orch_exec = Arc::clone(&orch);
            let sid = session_id.clone();
            let rid = run_id.clone();
            let rt_clone = rt.clone();
            let outcome = tokio::task::spawn_blocking(move || {
                orch_exec.run_blocking(
                    &sid,
                    &rid,
                    user_item_seq,
                    &prompt_text,
                    &artifacts,
                    model_override,
                    cancel,
                    inbox,
                    rt_clone,
                )
            })
            .await;

            let elapsed_ms = started.elapsed().as_millis() as u64;
            let (terminal_run_event, activity_preview) = match outcome {
                Ok(Ok((state, answer_preview, usage, model_used))) => {
                    let _ = orch.store.finish_run(
                        &run_id,
                        &state,
                        model_used.as_deref(),
                        usage.as_ref(),
                        None,
                        elapsed_ms,
                    );
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: run_state_from_str(&state),
                            error: None,
                            usage,
                            elapsed_ms,
                        }),
                        Some(answer_preview),
                    )
                }
                Ok(Err(err)) => {
                    let err_detail = pb::ErrorDetail {
                        code: pb::ErrorCode::Internal as i32,
                        message: err.message.clone(),
                        grpc_code: 13,
                        stage: err.stage.clone(),
                        retry_hint: retry_hint_from_str(&err.retry),
                    };
                    let _ = orch.store.finish_run(
                        &run_id,
                        "failed",
                        None,
                        None,
                        Some(&err_detail),
                        elapsed_ms,
                    );
                    if let Ok(notice) = orch.store.append_timeline_item(pb::TimelineItem {
                        id: String::new(),
                        session_id: session_id.clone(),
                        seq: 0,
                        run_id: Some(run_id.clone()),
                        created_at_ms: now_ms(),
                        body: Some(pb::timeline_item::Body::SystemNotice(
                            pb::SystemNoticeItem {
                                level: "error".into(),
                                message: err.message.clone(),
                                error: Some(err_detail.clone()),
                            },
                        )),
                    }) {
                        orch.session_bus.publish_item(notice);
                    }
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: pb::RunState::Failed as i32,
                            error: Some(err_detail),
                            usage: None,
                            elapsed_ms,
                        }),
                        None,
                    )
                }
                Err(join_err) => {
                    let err_detail = pb::ErrorDetail {
                        code: pb::ErrorCode::Internal as i32,
                        message: format!("run worker panicked: {join_err}"),
                        grpc_code: 13,
                        stage: "worker".into(),
                        retry_hint: pb::RetryHint::Never as i32,
                    };
                    let _ = orch.store.finish_run(
                        &run_id,
                        "failed",
                        None,
                        None,
                        Some(&err_detail),
                        elapsed_ms,
                    );
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: pb::RunState::Failed as i32,
                            error: Some(err_detail),
                            usage: None,
                            elapsed_ms,
                        }),
                        None,
                    )
                }
            };

            // Release `active` (or transition to the next queued run) AND persist IDLE state
            // *before* publishing the terminal `RunChanged` event, so subscribers that immediately
            // issue a follow-up `SendInput`, `GetSession`, or `DeleteSession` never race.
            let mut spawned_next = false;
            loop {
                let next_queued = {
                    let mut map = orch.active.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(entry) = map.get_mut(&session_id) {
                        if let Some(next) = entry.queued.pop_front() {
                            Some(next)
                        } else {
                            map.remove(&session_id);
                            None
                        }
                    } else {
                        None
                    }
                };

                let Some(next) = next_queued else {
                    break;
                };

                match orch
                    .store
                    .create_run(&session_id, &next.trigger_kind, &next.origin)
                {
                    Ok(next_run) => {
                        let new_cancel = CancelToken::new();
                        let new_inbox = SteerInbox::default();
                        {
                            let mut map = orch.active.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(entry) = map.get_mut(&session_id) {
                                entry.run_id = next_run.id.clone();
                                entry.cancel = new_cancel.clone();
                                entry.inbox = new_inbox.clone();
                            }
                        }
                        if let Some(ref run_ev) = terminal_run_event {
                            orch.session_bus.publish(pb::SessionEvent {
                                session_id: session_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: false,
                                payload: Some(pb::session_event::Payload::RunChanged(
                                    run_ev.clone(),
                                )),
                            });
                        }
                        let next_seq = orch
                            .store
                            .get_session(&session_id)
                            .map(|s| s.last_seq)
                            .unwrap_or(0);
                        orch.session_bus.clear_ephemeral(&session_id);
                        orch.spawn_run_task(
                            session_id.clone(),
                            next_run.id,
                            next_seq,
                            next.prompt_text,
                            next.artifacts,
                            next.model_override,
                            new_cancel,
                            new_inbox,
                        );
                        spawned_next = true;
                        break;
                    }
                    Err(_) => {
                        continue;
                    }
                }
            }

            if !spawned_next {
                orch.session_bus.clear_ephemeral(&session_id);
                let idle_sess = orch
                    .store
                    .set_session_runtime_state(&session_id, pb::SessionStatus::Idle, None)
                    .ok();
                if let Some(run_ev) = terminal_run_event {
                    orch.session_bus.publish(pb::SessionEvent {
                        session_id: session_id.clone(),
                        seq: 0,
                        at_ms: now_ms(),
                        ephemeral: false,
                        payload: Some(pb::session_event::Payload::RunChanged(run_ev)),
                    });
                }
                if let Some(preview) = activity_preview {
                    if let Some(ref sess) = idle_sess {
                        orch.global_bus
                            .publish(pb::global_event::Payload::SessionActivity(
                                pb::SessionActivityNotice {
                                    workspace_id: sess.workspace_id.clone(),
                                    session_id: session_id.clone(),
                                    session_seq: sess.last_seq,
                                    preview,
                                    kind: "run_completed".into(),
                                },
                            ));
                    }
                }
                if let Some(idle_sess) = idle_sess {
                    orch.session_bus.publish(pb::SessionEvent {
                        session_id: session_id.clone(),
                        seq: idle_sess.last_seq,
                        at_ms: now_ms(),
                        ephemeral: false,
                        payload: Some(pb::session_event::Payload::SessionUpdated(
                            idle_sess.clone(),
                        )),
                    });
                    orch.global_bus
                        .publish(pb::global_event::Payload::SessionChanged(idle_sess));
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn run_blocking(
        &self,
        session_id: &str,
        run_id: &str,
        user_item_seq: i64,
        prompt_text: &str,
        artifacts: &[String],
        model_override: Option<pb::ModelSelection>,
        cancel: CancelToken,
        inbox: SteerInbox,
        runtime: tokio::runtime::Handle,
    ) -> Result<(String, String, Option<pb::TokenUsage>, Option<String>)> {
        let session = self.store.get_session(session_id)?;
        let workspace = self.store.get_workspace(&session.workspace_id)?;
        let profile = self.store.get_profile(&session.profile_id)?;
        let mut policy = effective_policy(
            &profile,
            workspace.policy_override.as_ref(),
            session.policy_override.as_ref(),
        );
        let temporary = session.temporary;
        let model_selection = model_override
            .or_else(|| session.model.clone())
            .or_else(|| workspace.default_model.clone());

        let effective_root = session
            .worktree_path
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| workspace.root_path.as_deref().map(PathBuf::from))
            .unwrap_or_else(|| {
                let dir = self.store.workspace_notes_dir(&workspace.id);
                let _ = std::fs::create_dir_all(&dir);
                dir
            });

        let account_id = model_selection
            .as_ref()
            .map(|m| m.account_id.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                self.store
                    .resolve_active_account_id()
                    .unwrap_or_else(|_| crate::domain::default_account())
            });

        let spec = RunBackendSpec {
            workspace: workspace.clone(),
            session: session.clone(),
            profile: profile.clone(),
            model_selection: model_selection.clone(),
            temporary,
            lifecycle: ProviderSessionLifecycle::RetainForSession,
        };
        let mut backend = (self.backend_factory)(&spec)?;
        if !artifacts.is_empty() {
            let _ = backend.add_artifacts(artifacts);
        }

        let approval_policy = build_agent_approval_policy(&policy);
        let shared_policy = SharedApprovalPolicy::new(approval_policy);
        {
            let reg = Arc::clone(&self.subagent_registry);
            let sid = session_id.to_string();
            shared_policy
                .set_subagent_lookup(Some(Arc::new(move |agent_id| reg.mode_for(&sid, agent_id))));
        }
        let gate = ToolApprovalGate::default();

        let exec_policy = sandbox::ExecutionPolicy::from_proto(&policy);
        let shared_exec_policy = sandbox::SharedExecutionPolicy::new(exec_policy.clone());

        // Attach live policy handles to the active run so mid-turn UpdateSession
        // changes (e.g. `/mode yolo`, `/sandbox`, `/permissions`) take effect immediately.
        // Apply any policy update that raced in during backend initialization.
        {
            let mut active_map = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = active_map.get_mut(session_id) {
                if active.run_id == run_id {
                    if let Some(pending) = active.pending_policy.take() {
                        shared_exec_policy.replace(sandbox::ExecutionPolicy::from_proto(&pending));
                        shared_policy.replace(build_agent_approval_policy(&pending));
                        policy = pending;
                    }
                    active.exec_policy = Some(shared_exec_policy.clone());
                    active.approval_policy = Some(shared_policy.clone());
                }
            }
        }
        let exec_policy = shared_exec_policy.snapshot();
        let enabled_packs = exec_policy.capabilities.enabled_packs.clone();

        let volvoxcode_home = self.store.root().to_path_buf();
        let session_tmp_dir = sandbox::ensure_session_tmp_dir(&volvoxcode_home, session_id).ok();
        #[cfg(target_os = "linux")]
        let session_run_dir = sandbox::ensure_session_run_dir(&volvoxcode_home, session_id).ok();

        // Lazy-startable host network proxy shared across this run and write-enabled subagents.
        // Started eagerly when shell_mode is Allowlist/AllowPublic, or lazily on demand if a
        // mid-turn live policy update switches shell_mode from Off/Unrestricted to Allowlist/AllowPublic.
        let live_proxy = sandbox::LiveNetworkProxy::new(
            runtime.clone(),
            shared_exec_policy.clone(),
            #[cfg(target_os = "linux")]
            session_run_dir.as_ref().map(|d| d.join("proxy.sock")),
        );
        let needs_proxy = !exec_policy.is_yolo()
            && matches!(
                exec_policy.sandbox.network.shell_mode,
                sandbox::NetworkMode::Allowlist | sandbox::NetworkMode::AllowPublic
            );
        let (proxy_uds_path, proxy_tcp_port) = if needs_proxy {
            live_proxy.ensure_started()
        } else {
            (None, None)
        };

        let resolved_parent_model = match model_selection.clone() {
            Some(mut sel) => {
                if sel.account_id.trim().is_empty() {
                    sel.account_id = account_id.clone();
                }
                Some(sel)
            }
            None => Some(pb::ModelSelection {
                account_id: account_id.clone(),
                model: None,
                thinking: None,
            }),
        };

        let subagent_runner: Arc<dyn crate::tools::SubagentRunner> = Arc::new(CoreSubagentRunner {
            store: self.store.clone(),
            gate: Arc::clone(&self.interactions),
            session_bus: Arc::clone(&self.session_bus),
            backend_factory: Arc::clone(&self.backend_factory),
            bridges: self.bridges.clone(),
            runtime: runtime.clone(),
            workspace: workspace.clone(),
            session: session.clone(),
            profile: profile.clone(),
            parent_model: resolved_parent_model,
            parent_policy: shared_exec_policy.clone(),
            workspace_root: effective_root.clone(),
            volvoxcode_home: Some(volvoxcode_home.clone()),
            session_tmp_dir: session_tmp_dir.clone(),
            proxy_uds_path: proxy_uds_path.clone(),
            proxy_tcp_port,
            live_proxy: Some(live_proxy.clone()),
            environment: None,
            run_id: run_id.to_string(),
            subagent_registry: Arc::clone(&self.subagent_registry),
        });
        let browser_runtime = self
            .bridges
            .as_ref()
            .map(|b| b.browser_runtime(account_id.clone(), format!("ses:{session_id}")));

        let mut registry = assemble_for_policy(
            &policy,
            BuiltinRuntime {
                store: self.store.clone(),
                gate: Arc::clone(&self.interactions),
                tokio_handle: runtime.clone(),
                workspace_id: workspace.id.clone(),
                session_id: session_id.to_string(),
                run_id: run_id.to_string(),
                browser: browser_runtime,
                subagent: Some(subagent_runner),
            },
        );

        // Connect enabled workspace MCP servers (resolving env_refs from SecretStore).
        let _mcp_connections = if !workspace.mcp_servers.is_empty() && profile.id != "chat" {
            if let Some(bridges) = &self.bridges {
                match connect_workspace_servers(
                    &workspace.mcp_servers,
                    &effective_root,
                    &bridges.secrets,
                    &enabled_packs,
                    runtime.clone(),
                    &mut registry,
                ) {
                    Ok(conns) => conns,
                    Err(e) => {
                        let _ = self.store.append_timeline_item(pb::TimelineItem {
                            id: String::new(),
                            session_id: session_id.to_string(),
                            seq: 0,
                            run_id: Some(run_id.to_string()),
                            created_at_ms: now_ms(),
                            body: Some(pb::timeline_item::Body::SystemNotice(
                                pb::SystemNoticeItem {
                                    level: "warning".into(),
                                    message: format!(
                                        "MCP server connection warning: {}",
                                        e.message
                                    ),
                                    error: None,
                                },
                            )),
                        });
                        None
                    }
                }
            } else {
                None
            }
        } else {
            None
        };

        // Bridge AgentEvent -> SessionEventBus + InteractionGate (with per-call approvals & persistence)
        let bus = Arc::clone(&self.session_bus);
        let ix_gate = Arc::clone(&self.interactions);
        let store_for_events = self.store.clone();
        let ws_id = workspace.id.clone();
        let ses_id = session_id.to_string();
        let r_id = run_id.to_string();
        let gate_clone = gate.clone();
        let policy_clone = shared_policy.clone();
        let exec_policy_clone = shared_exec_policy.clone();
        let cancel_clone = cancel.clone();
        let rt_for_events = runtime.clone();
        let started_tool_args: Arc<
            std::sync::Mutex<std::collections::HashMap<(usize, usize), serde_json::Value>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

        let events = EventSink::new(move |ev| match ev {
            AgentEvent::ModelChunk { step, text } => {
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::TextDelta(pb::TextDelta {
                        run_id: r_id.clone(),
                        step: step as u32,
                        text,
                    })),
                });
            }
            AgentEvent::ThoughtDelta {
                step,
                block_index,
                text,
            } => {
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::ThoughtDelta(pb::ThoughtDelta {
                        run_id: r_id.clone(),
                        step: step as u32,
                        block_index: block_index as u32,
                        text,
                        parent_call_id: None,
                    })),
                });
            }
            AgentEvent::ThoughtRedacted {
                step,
                block_index,
                bytes,
            } => {
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::ThoughtRedacted(
                        pb::ThoughtRedacted {
                            run_id: r_id.clone(),
                            step: step as u32,
                            block_index: block_index as u32,
                            bytes: bytes as u64,
                            parent_call_id: None,
                        },
                    )),
                });
            }
            AgentEvent::ToolStarted {
                step,
                index,
                tool,
                args,
            } => {
                if let Ok(mut map) = started_tool_args.lock() {
                    map.insert((step, index), args.clone());
                }
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::ToolStarted(pb::ToolStarted {
                        run_id: r_id.clone(),
                        step: step as u32,
                        call_id: format!("s{step}_c{index}"),
                        tool_name: tool,
                        args_json: args.to_string(),
                        parent_call_id: None,
                    })),
                });
            }
            AgentEvent::ToolOutputChunk {
                step,
                index,
                stream,
                text,
                ..
            } => {
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::ToolOutputDelta(
                        pb::ToolOutputDelta {
                            run_id: r_id.clone(),
                            call_id: format!("s{step}_c{index}"),
                            stream: match stream {
                                OutputStream::Stdout => "stdout".into(),
                                OutputStream::Stderr => "stderr".into(),
                            },
                            text,
                            parent_call_id: None,
                        },
                    )),
                });
            }
            AgentEvent::ToolFinished {
                step,
                index,
                tool,
                ok,
                output,
                elapsed_ms,
            } => {
                let args_val = started_tool_args
                    .lock()
                    .ok()
                    .and_then(|mut map| map.remove(&(step, index)))
                    .unwrap_or(serde_json::Value::Null);
                let summary = crate::agent::events::summarize_tool_result(
                    &tool, &args_val, ok, &output, elapsed_ms,
                );
                let (output, output_truncated) = truncate_tool_finished_output(&output);
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::ToolFinished(pb::ToolFinished {
                        run_id: r_id.clone(),
                        call_id: format!("s{step}_c{index}"),
                        ok,
                        output,
                        elapsed_ms,
                        output_truncated,
                        parent_call_id: None,
                        summary: Some(summary),
                    })),
                });
            }
            AgentEvent::BrowserStage { stage, detail } => {
                bus.publish(pb::SessionEvent {
                    session_id: ses_id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::StageUpdate(pb::StageUpdate {
                        run_id: r_id.clone(),
                        stage,
                        detail,
                    })),
                });
            }
            AgentEvent::ToolApprovalRequested {
                id: approval_id,
                step,
                calls,
                call_indices,
                source,
            } => {
                spawn_approval_bridge(
                    &rt_for_events,
                    &ix_gate,
                    &store_for_events,
                    &gate_clone,
                    &policy_clone,
                    &exec_policy_clone,
                    &ws_id,
                    &ses_id,
                    &r_id,
                    approval_id,
                    step,
                    &call_indices,
                    calls,
                    source,
                    None,
                    None,
                    &cancel_clone,
                );
            }
            // Intentionally not bridged as live SessionEvents (exhaustive match ensures any new
            // `AgentEvent` variant triggers a compile error until explicitly routed or excluded):
            // - Ownership/debug/telemetry events are persisted on the Session/Run/AssistantMessage.
            // - Lifecycle milestones (Started, ModelResponse, Finished, Failed, etc.) are committed
            //   durably as TimelineItems or RunStatusChanged by the orchestrator itself.
            AgentEvent::BrowserTurn { .. }
            | AgentEvent::BrowserSession { .. }
            | AgentEvent::RequestPayload { .. }
            | AgentEvent::ModelInput { .. }
            | AgentEvent::ModelInfo { .. }
            | AgentEvent::StepUsage { .. }
            | AgentEvent::Started { .. }
            | AgentEvent::StepStarted { .. }
            | AgentEvent::Synthesizing { .. }
            | AgentEvent::StreamAlive
            | AgentEvent::ModelResponse { .. }
            | AgentEvent::ToolApprovalResolved { .. }
            | AgentEvent::Steered { .. }
            | AgentEvent::Retrying { .. }
            | AgentEvent::Warning { .. }
            | AgentEvent::Finished { .. }
            | AgentEvent::Failed { .. } => {}
        });

        // Build bounded multi-turn history from prior timeline items (excluding this run's prompt).
        // Skip for stateful WebProviders (both normal and `/temp`) that hold a live, continuable
        // remote `provider_session_id`; fall back to local history if the tab/session was lost.
        let expected_mode = crate::domain::SessionMode::from_temporary(temporary);
        let is_web_account = self
            .bridges
            .as_ref()
            .is_some_and(|b| !b.is_api_account(&account_id));
        let has_live_web_session = is_web_account
            && crate::core::service_backend::resolvable_provider_session_id(
                &self.store,
                session_id,
                &account_id,
                expected_mode,
            )
            .is_some();
        let prior_history = if has_live_web_session {
            Vec::new()
        } else {
            load_prior_history(&self.store, session_id, user_item_seq)
        };

        let mut extra_instructions = Vec::new();
        if !profile.system_instructions.trim().is_empty() {
            extra_instructions.push((
                format!("profile:{}", profile.id),
                profile.system_instructions.clone(),
            ));
        }
        if !workspace.instructions.trim().is_empty() {
            extra_instructions.push((
                format!("workspace:{}", workspace.name),
                workspace.instructions.clone(),
            ));
        }

        let mut config = AgentConfig {
            workspace_root: effective_root.clone(),
            extra_instructions,
            prior_history,
            execution_policy: shared_exec_policy,
            volvoxcode_home: Some(volvoxcode_home),
            session_tmp_dir,
            proxy_uds_path,
            proxy_tcp_port,
            live_proxy: Some(live_proxy),
            ..AgentConfig::default()
        };
        config.allow_shell = enabled_packs.iter().any(|p| p == PACK_SHELL);
        // Provider sessions (including `/temp` browser tabs) are retained across steps and turns,
        // so `CodingAgent` always sends incremental deltas rather than replaying full transcripts.
        config.temp_chat = false;
        config.max_steps = if profile.default_max_steps == 0 {
            crate::agent::DEFAULT_MAX_AGENT_STEPS
        } else {
            profile.default_max_steps as usize
        };
        config.approval_policy = shared_policy.clone();

        let control = RunControl {
            cancel,
            inbox,
            approvals: gate,
            approval_policy: shared_policy,
            events,
            ..RunControl::default()
        };

        let mut agent = CodingAgent::with_registry(BoxedBackend(backend), registry, config);

        // Skip re-sending the system prompt & tool list when continuing a live web session
        // whose rendered system preamble digest is unchanged since the last completed run.
        let current_prompt_digest = is_web_account
            .then(|| agent.system_prompt_digest())
            .flatten();
        let omit_system_prompt = has_live_web_session
            && current_prompt_digest.is_some()
            && self
                .store
                .get_session_prompt_digest(session_id)
                .ok()
                .flatten()
                == current_prompt_digest;
        if omit_system_prompt {
            agent.set_omit_system_prompt(true);
        }

        let run_result = agent
            .run(prompt_text, &control)
            .map_err(|e| ServiceError::new(crate::domain::ErrorCode::Internal, "agent", e))?;

        // Persist prompt_digest only when this run actually sent the system preamble,
        // so a run that omitted it can never falsely mark a reset remote session as seeded.
        if is_web_account
            && !omit_system_prompt
            && !run_result.steps.is_empty()
            && self
                .store
                .get_session_provider_session_id(session_id)
                .ok()
                .flatten()
                .is_some()
        {
            let _ = self
                .store
                .set_session_prompt_digest(session_id, current_prompt_digest.as_deref());
        }

        // Persist step thoughts into normalized `thoughts` table for `/thoughts` & analytics.
        let provider_id = self
            .bridges
            .as_ref()
            .map(|b| b.provider_id_for_account(&account_id))
            .unwrap_or_default();
        let model_str = model_selection
            .as_ref()
            .and_then(|m| m.model.as_deref())
            .unwrap_or("");
        let thinking_str = model_selection
            .as_ref()
            .and_then(|m| m.thinking.as_deref())
            .unwrap_or("");
        let _ = self.store.record_run_thoughts(
            &RunThoughtContext {
                workspace_id: &workspace.id,
                session_id,
                run_id,
                provider: &provider_id,
                account_id: &account_id,
                model: model_str,
                thinking_level: thinking_str,
                chat_only: profile.id == "chat",
                temp_chat: temporary,
                task: prompt_text,
                created_at_ms: now_ms(),
            },
            &run_result.steps,
        );

        // Persist durable TimelineItems for steps (thoughts + tools) and final assistant message
        for step in &run_result.steps {
            if let Some(thought) = &step.thought {
                let mut pb_thought = convert_step_thought(thought);
                if temporary {
                    // /temp privacy policy: stats only, never persist raw thought blocks
                    pb_thought.status = pb::ThoughtStatus::TempStatsOnly as i32;
                    pb_thought.blocks.clear();
                }
                let item = self.store.append_timeline_item(pb::TimelineItem {
                    id: String::new(),
                    session_id: session_id.to_string(),
                    seq: 0,
                    run_id: Some(run_id.to_string()),
                    created_at_ms: now_ms(),
                    body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
                        step: step.step as u32,
                        thought: Some(pb_thought),
                        timing: Some(pb::StepTiming {
                            thinking_ms: step.timing.thinking_ms,
                            answer_ms: step.timing.answer_ms,
                            tools_ms: step.timing.tools_ms,
                        }),
                    })),
                })?;
                self.session_bus.publish_item(item);
            }
            let tool_count = step.tool_calls.len().max(step.observations.len());
            for idx in 0..tool_count {
                let tc = step.tool_calls.get(idx);
                let obs = step.observations.get(idx);
                let (tool_name, args_val, args_json, call_id, ok, output, elapsed_ms, cancelled) =
                    match (tc, obs) {
                        (tc, Some(obs)) => {
                            let val = tc
                                .map(|c| c.args.clone())
                                .unwrap_or_else(|| serde_json::json!({}));
                            (
                                obs.tool.clone(),
                                val.clone(),
                                val.to_string(),
                                obs.call_id
                                    .clone()
                                    .or_else(|| tc.and_then(|c| c.call_id.clone()))
                                    .unwrap_or_else(|| format!("s{}_c{idx}", step.step)),
                                obs.ok,
                                obs.output.clone(),
                                obs.elapsed_ms,
                                false,
                            )
                        }
                        (Some(tc), None) => (
                            tc.tool.clone(),
                            tc.args.clone(),
                            tc.args.to_string(),
                            tc.call_id
                                .clone()
                                .unwrap_or_else(|| format!("s{}_c{idx}", step.step)),
                            false,
                            String::new(),
                            0,
                            true,
                        ),
                        (None, None) => continue,
                    };
                let pb_subagent = obs.and_then(|o| o.subagent_trace.as_deref()).map(|trace| {
                    crate::core::subagent::build_pb_subagent_trace(trace, &call_id, temporary)
                });
                let summary = if cancelled {
                    Some("cancelled".to_owned())
                } else if let Some(trace) = obs.and_then(|o| o.subagent_trace.as_deref()) {
                    Some(crate::agent::events::summarize_subagent_trace(
                        trace, elapsed_ms,
                    ))
                } else {
                    Some(crate::agent::events::summarize_tool_result(
                        &tool_name, &args_val, ok, &output, elapsed_ms,
                    ))
                };
                let item = self.store.append_timeline_item(pb::TimelineItem {
                    id: String::new(),
                    session_id: session_id.to_string(),
                    seq: 0,
                    run_id: Some(run_id.to_string()),
                    created_at_ms: now_ms(),
                    body: Some(pb::timeline_item::Body::ToolExecution(
                        pb::ToolExecutionItem {
                            step: step.step as u32,
                            call_id,
                            tool_name,
                            args_json,
                            ok,
                            output,
                            artifacts: Vec::new(),
                            elapsed_ms,
                            pruned: false,
                            cancelled,
                            call_index: idx as u32,
                            subagent: pb_subagent,
                            summary,
                        },
                    )),
                })?;
                self.session_bus.publish_item(item);
            }
        }

        let pb_usage = run_result.usage.as_ref().map(|u| pb::TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
            reasoning_tokens: u.reasoning_tokens,
        });

        let assistant_item = self.store.append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: session_id.to_string(),
            seq: 0,
            run_id: Some(run_id.to_string()),
            created_at_ms: now_ms(),
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(
                            run_result.final_response.clone(),
                        )),
                    }],
                    model: model_selection.as_ref().and_then(|m| m.model.clone()),
                    usage: pb_usage,
                    timing: None,
                    files_changed: run_result.files_changed.clone(),
                },
            )),
        })?;
        self.session_bus.publish_item(assistant_item);

        let state = run_result.status.as_str().to_string();
        let preview: String = run_result.final_response.chars().take(120).collect();
        let model_used = model_selection.and_then(|m| m.model);
        Ok((state, preview, pb_usage, model_used))
    }
}

/// Result of evaluating a user's `ToolApprovalDecision` against proposed calls,
/// enforcing `confirm_unsandboxed` for any `UnsandboxedCommand` escalation.
pub(crate) struct EvaluatedApprovalDecision {
    pub outcome: ApprovalOutcome,
    pub remember_shell_allow: Vec<String>,
    pub session_tools: Vec<String>,
    pub workspace_tools: Vec<String>,
    pub grant_read_paths: Vec<String>,
    pub grant_write_paths: Vec<String>,
    pub grant_network_domains: Vec<String>,
    pub grant_network_cidrs: Vec<String>,
    pub any_workspace_grant: bool,
}

pub(crate) fn evaluate_tool_approval_decision(
    call_meta: &[(String, String, i32)],
    d: &pb::ToolApprovalDecision,
) -> EvaluatedApprovalDecision {
    let is_allow = |act: i32| {
        matches!(
            pb::ApprovalAction::try_from(act),
            Ok(pb::ApprovalAction::AllowOnce)
                | Ok(pb::ApprovalAction::AllowSession)
                | Ok(pb::ApprovalAction::AllowWorkspace)
        )
    };
    let has_unsandboxed = call_meta
        .iter()
        .any(|(_, _, kind)| *kind == pb::EscalationKind::UnsandboxedCommand as i32);
    let default_approved = is_allow(d.action) && (!has_unsandboxed || d.confirm_unsandboxed);
    let mut per_position = Vec::with_capacity(call_meta.len());
    let mut ses_allow_tools = Vec::new();
    let mut ws_allow_tools = Vec::new();
    let mut any_approved = false;
    let mut any_workspace_grant = d.action == pb::ApprovalAction::AllowWorkspace as i32;

    for (cid, tname, kind) in call_meta {
        let eff = d.per_call_actions.get(cid).copied().unwrap_or(d.action);
        let requires_unsandboxed_confirm = *kind == pb::EscalationKind::UnsandboxedCommand as i32;
        let approved = is_allow(eff) && (!requires_unsandboxed_confirm || d.confirm_unsandboxed);
        per_position.push(approved);
        if approved {
            any_approved = true;
            if eff == pb::ApprovalAction::AllowSession as i32 {
                ses_allow_tools.push(tname.clone());
            } else if eff == pb::ApprovalAction::AllowWorkspace as i32 {
                ws_allow_tools.push(tname.clone());
                any_workspace_grant = true;
            }
        }
    }

    if !any_approved {
        return EvaluatedApprovalDecision {
            outcome: ApprovalOutcome {
                default_approved: false,
                per_position,
            },
            remember_shell_allow: Vec::new(),
            session_tools: Vec::new(),
            workspace_tools: Vec::new(),
            grant_read_paths: Vec::new(),
            grant_write_paths: Vec::new(),
            grant_network_domains: Vec::new(),
            grant_network_cidrs: Vec::new(),
            any_workspace_grant: false,
        };
    }

    EvaluatedApprovalDecision {
        outcome: ApprovalOutcome {
            default_approved,
            per_position,
        },
        remember_shell_allow: d.remember_shell_allow.clone(),
        session_tools: ses_allow_tools,
        workspace_tools: ws_allow_tools,
        grant_read_paths: d.grant_read_paths.clone(),
        grant_write_paths: d.grant_write_paths.clone(),
        grant_network_domains: d.grant_network_domains.clone(),
        grant_network_cidrs: d.grant_network_cidrs.clone(),
        any_workspace_grant,
    }
}

/// Applies live runtime grants from an approved decision to both `SharedApprovalPolicy`
/// and `SharedExecutionPolicy` so the current run sees them immediately.
pub(crate) fn apply_live_approval_grants(
    approval_policy: &SharedApprovalPolicy,
    exec_policy: &sandbox::SharedExecutionPolicy,
    eval: &EvaluatedApprovalDecision,
) {
    if !eval.remember_shell_allow.is_empty() {
        approval_policy.remember_shell_allow(&eval.remember_shell_allow);
        exec_policy.grant_shell_allow(&eval.remember_shell_allow);
    }
    let mut runtime_tools = eval.session_tools.clone();
    runtime_tools.extend(eval.workspace_tools.iter().cloned());
    if !runtime_tools.is_empty() {
        approval_policy.allow_tools(&runtime_tools);
    }
    if !eval.grant_read_paths.is_empty() {
        exec_policy.grant_read_paths(&eval.grant_read_paths);
    }
    if !eval.grant_write_paths.is_empty() {
        exec_policy.grant_write_paths(&eval.grant_write_paths);
    }
    if !eval.grant_network_domains.is_empty() {
        exec_policy.grant_network_domains(&eval.grant_network_domains);
    }
    if !eval.grant_network_cidrs.is_empty() {
        exec_policy.grant_network_cidrs(&eval.grant_network_cidrs);
    }
}

/// Shared async helper bridging a `ToolApprovalRequested` event to `InteractionGate`
/// with per-call granularity, live `SharedExecutionPolicy` grant application,
/// `confirm_unsandboxed` enforcement, and `AllowSession`/`AllowWorkspace` policy persistence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_approval_bridge(
    rt: &tokio::runtime::Handle,
    ix_gate: &Arc<InteractionGate>,
    store: &Store,
    gate: &ToolApprovalGate,
    policy: &SharedApprovalPolicy,
    exec_policy: &sandbox::SharedExecutionPolicy,
    ws_id: &str,
    ses_id: &str,
    r_id: &str,
    approval_id: String,
    step: usize,
    call_indices: &[usize],
    calls: Vec<crate::agent::ToolCallRequest>,
    source: Option<String>,
    parent_call_id: Option<String>,
    subagent_id: Option<String>,
    cancel: &CancelToken,
) {
    let ix_gate = Arc::clone(ix_gate);
    let store = store.clone();
    let gate_clone = gate.clone();
    let policy_clone = policy.clone();
    let exec_policy_clone = exec_policy.clone();
    let ws_id = ws_id.to_string();
    let ses_id = ses_id.to_string();
    let r_id = r_id.to_string();
    let cancel_clone = cancel.clone();

    let active_rules = policy.snapshot().shell_rules;
    let exec_snap = exec_policy.snapshot();
    let proposed: Vec<pb::ProposedToolCall> = calls
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let suggested_shell_allow = if sandbox::is_rememberable_shell_tool(&c.tool) {
                sandbox::extract_rememberable_shell_prefixes(
                    std::slice::from_ref(&c),
                    &active_rules,
                )
            } else {
                Vec::new()
            };
            let is_unsandboxed_shell = c.tool == "run_shell"
                && (c.args.get("unsandboxed").and_then(|v| v.as_bool()) == Some(true)
                    || exec_snap.sandbox.mode == sandbox::SandboxMode::Unrestricted);
            let (escalation_kind, risk_warning) = if is_unsandboxed_shell {
                (
                    pb::EscalationKind::UnsandboxedCommand as i32,
                    Some(
                        "This command will run outside the OS sandbox with host privileges. Confirm `confirm_unsandboxed` to allow."
                            .to_string(),
                    ),
                )
            } else {
                (pb::EscalationKind::ToolExecution as i32, None)
            };
            let call_idx = call_indices.get(i).copied().unwrap_or(i);
            let canonical_call_id = match parent_call_id.as_deref() {
                Some(p) if !p.is_empty() => format!("{p}/s{step}_c{call_idx}"),
                _ => c.call_id.unwrap_or_else(|| format!("s{step}_c{call_idx}")),
            };
            pb::ProposedToolCall {
                call_id: canonical_call_id,
                summary: format!("{} {}", c.tool, c.args),
                tool_name: c.tool,
                args_json: c.args.to_string(),
                escalation_kind,
                target_resource: None,
                risk_warning,
                suggested_shell_allow,
            }
        })
        .collect();
    let call_meta: Vec<(String, String, i32)> = proposed
        .iter()
        .map(|c| (c.call_id.clone(), c.tool_name.clone(), c.escalation_kind))
        .collect();

    rt.spawn(async move {
        let prompt = pb::interaction::Prompt::ToolApproval(pb::ToolApprovalPrompt {
            calls: proposed,
            source_label: source,
            parent_call_id,
            subagent_id,
            step: step as u32,
        });
        match ix_gate
            .request_and_wait(&ws_id, &ses_id, &r_id, prompt, &cancel_clone)
            .await
        {
            Ok(resolved) => {
                let eval = match resolved.resolution.and_then(|r| r.decision) {
                    Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
                        evaluate_tool_approval_decision(&call_meta, &d)
                    }
                    _ => EvaluatedApprovalDecision {
                        outcome: ApprovalOutcome::uniform(false),
                        remember_shell_allow: Vec::new(),
                        session_tools: Vec::new(),
                        workspace_tools: Vec::new(),
                        grant_read_paths: Vec::new(),
                        grant_write_paths: Vec::new(),
                        grant_network_domains: Vec::new(),
                        grant_network_cidrs: Vec::new(),
                        any_workspace_grant: false,
                    },
                };

                let outcome = eval.outcome.clone();
                gate_clone.resolve_outcome_with(&approval_id, outcome, || {
                    apply_live_approval_grants(&policy_clone, &exec_policy_clone, &eval);

                    let has_grants = !eval.grant_read_paths.is_empty()
                        || !eval.grant_write_paths.is_empty()
                        || !eval.grant_network_domains.is_empty()
                        || !eval.grant_network_cidrs.is_empty();
                    if !eval.session_tools.is_empty()
                        || !eval.remember_shell_allow.is_empty()
                        || has_grants
                    {
                        persist_policy_allow(
                            &store,
                            &ws_id,
                            Some(&ses_id),
                            &eval.session_tools,
                            &eval.remember_shell_allow,
                            &eval.grant_read_paths,
                            &eval.grant_write_paths,
                            &eval.grant_network_domains,
                            &eval.grant_network_cidrs,
                        );
                    }
                    if !eval.workspace_tools.is_empty() || (eval.any_workspace_grant && has_grants)
                    {
                        persist_policy_allow(
                            &store,
                            &ws_id,
                            None,
                            &eval.workspace_tools,
                            &eval.remember_shell_allow,
                            &eval.grant_read_paths,
                            &eval.grant_write_paths,
                            &eval.grant_network_domains,
                            &eval.grant_network_cidrs,
                        );
                    }
                });
            }
            Err(_) => {
                gate_clone.resolve(&approval_id, false);
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn persist_policy_allow(
    store: &Store,
    workspace_id: &str,
    session_id: Option<&str>,
    tools: &[String],
    shell_allow: &[String],
    grant_read: &[String],
    grant_write: &[String],
    grant_domains: &[String],
    grant_cidrs: &[String],
) {
    let Ok(ws) = store.get_workspace(workspace_id) else {
        return;
    };
    let merge_into = |base: pb::ExecutionPolicy| -> pb::ExecutionPolicy {
        let mut p = sandbox::ExecutionPolicy::from_proto(&base);
        for tool in tools {
            let pack = pack_for_tool(tool);
            if !p.approval.auto_approve_packs.contains(&pack) {
                p.approval.auto_approve_packs.push(pack);
            }
        }
        for prefix in shell_allow {
            if !prefix.trim().is_empty() && !p.approval.shell_rules.allow.contains(prefix) {
                p.approval.shell_rules.allow.push(prefix.clone());
            }
        }
        for path in grant_read {
            if !path.trim().is_empty() && !p.sandbox.filesystem.extra_read_paths.contains(path) {
                p.sandbox.filesystem.extra_read_paths.push(path.clone());
            }
        }
        for path in grant_write {
            if !path.trim().is_empty() && !p.sandbox.filesystem.extra_write_paths.contains(path) {
                p.sandbox.filesystem.extra_write_paths.push(path.clone());
            }
        }
        for dom in grant_domains {
            if !dom.trim().is_empty() && !p.sandbox.network.allow_domains.contains(dom) {
                p.sandbox.network.allow_domains.push(dom.clone());
            }
        }
        for cidr in grant_cidrs {
            if !cidr.trim().is_empty() && !p.sandbox.network.allow_cidrs.contains(cidr) {
                p.sandbox.network.allow_cidrs.push(cidr.clone());
            }
        }
        p.to_proto()
    };

    if let Some(sid) = session_id {
        if let Ok(ses) = store.get_session(sid) {
            let profile = store.get_profile(&ses.profile_id).ok();
            let base = ses
                .policy_override
                .or(ws.policy_override)
                .or_else(|| profile.and_then(|pr| pr.default_policy))
                .unwrap_or_else(|| sandbox::ExecutionPolicy::default_coding().to_proto());
            let updated = merge_into(base);
            let _ = store.update_session(pb::UpdateSessionRequest {
                id: sid.to_string(),
                policy_override: Some(updated),
                ..Default::default()
            });
        }
    } else {
        let profile = store.get_profile(&ws.default_profile_id).ok();
        let base = ws
            .policy_override
            .or_else(|| profile.and_then(|pr| pr.default_policy))
            .unwrap_or_else(|| sandbox::ExecutionPolicy::default_coding().to_proto());
        let updated = merge_into(base);
        let _ = store.update_workspace(pb::UpdateWorkspaceRequest {
            id: workspace_id.to_string(),
            policy_override: Some(updated),
            ..Default::default()
        });
    }
}

/// Loads bounded prior user/assistant conversation turns from durable `timeline_items`
/// strictly before `current_user_seq` so multi-turn sessions retain context across runs.
fn load_prior_history(store: &Store, session_id: &str, current_user_seq: i64) -> Vec<Message> {
    const MAX_HISTORY_ITEMS: u32 = 120;
    const MAX_HISTORY_CHARS: usize = 36_000;
    let Ok(page) = store.get_timeline(&pb::GetTimelineRequest {
        session_id: session_id.to_string(),
        before_seq: (current_user_seq > 1).then_some(current_user_seq),
        after_seq: None,
        limit: MAX_HISTORY_ITEMS,
    }) else {
        return Vec::new();
    };
    if current_user_seq <= 1 {
        return Vec::new();
    }
    let mut messages = Vec::new();
    for item in page.items {
        if item.seq >= current_user_seq {
            continue;
        }
        match item.body {
            Some(pb::timeline_item::Body::UserMessage(u)) => {
                let text = join_text_parts(&u.parts);
                if !text.trim().is_empty() {
                    messages.push(Message::user(text));
                }
            }
            Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                let text = join_text_parts(&a.parts);
                if !text.trim().is_empty() {
                    messages.push(Message {
                        role: Role::Assistant,
                        blocks: vec![Block::Text { text }],
                    });
                }
            }
            _ => {}
        }
    }
    // Keep the most recent turns within character budget.
    let mut total = 0usize;
    let mut keep_from = messages.len();
    for (idx, msg) in messages.iter().enumerate().rev() {
        let chars: usize = msg
            .blocks
            .iter()
            .map(|b| match b {
                Block::Text { text } => text.chars().count(),
                _ => 0,
            })
            .sum();
        if total + chars > MAX_HISTORY_CHARS && keep_from < messages.len() {
            break;
        }
        total += chars;
        keep_from = idx;
    }
    messages.split_off(keep_from)
}

fn join_text_parts(parts: &[pb::ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p.kind.as_ref() {
            Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
            Some(pb::content_part::Kind::Quote(q)) if !q.excerpt.is_empty() => {
                Some(q.excerpt.as_str())
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) struct BoxedBackend(pub(crate) Box<dyn AgentBackend>);

impl AgentBackend for BoxedBackend {
    fn set_events(&mut self, events: EventSink) {
        self.0.set_events(events);
    }
    fn set_cancel(&mut self, cancel: CancelToken) {
        self.0.set_cancel(cancel);
    }
    fn retry_safe(&self) -> bool {
        self.0.retry_safe()
    }
    fn supports_native_tools(&mut self) -> bool {
        self.0.supports_native_tools()
    }
    fn context_window(&mut self) -> Option<u32> {
        self.0.context_window()
    }
    fn add_artifacts(&mut self, artifacts: &[String]) -> std::result::Result<(), String> {
        self.0.add_artifacts(artifacts)
    }
    fn set_step_artifacts(&mut self, artifacts: &[String]) -> std::result::Result<(), String> {
        self.0.set_step_artifacts(artifacts)
    }
    fn reset_session(&mut self) -> std::result::Result<(), String> {
        self.0.reset_session()
    }
    fn ask_step(
        &mut self,
        prompt: &str,
        is_first_step: bool,
        on_chunk: &mut dyn FnMut(&str),
    ) -> std::result::Result<String, String> {
        self.0.ask_step(prompt, is_first_step, on_chunk)
    }
    fn ask_structured(
        &mut self,
        req: &crate::agent::AgentStepRequest,
        on_chunk: &mut dyn FnMut(&str),
    ) -> std::result::Result<crate::agent::AgentStepResponse, String> {
        self.0.ask_structured(req, on_chunk)
    }
}

fn extract_parts(parts: &[pb::ContentPart]) -> (String, Vec<String>) {
    let mut texts = Vec::new();
    let mut artifacts = Vec::new();
    for part in parts {
        match part.kind.as_ref() {
            Some(pb::content_part::Kind::Text(t)) => texts.push(t.as_str()),
            Some(pb::content_part::Kind::Artifact(a)) => artifacts.push(a.artifact_id.clone()),
            Some(pb::content_part::Kind::Quote(q)) if !q.excerpt.is_empty() => {
                texts.push(q.excerpt.as_str());
            }
            Some(pb::content_part::Kind::Quote(_)) | None => {}
        }
    }
    (texts.join("\n"), artifacts)
}

pub(crate) fn build_agent_approval_policy(policy: &pb::ExecutionPolicy) -> ToolApprovalPolicy {
    let exec = sandbox::ExecutionPolicy::from_proto(policy);
    ToolApprovalPolicy::from_execution_policy(&exec)
}

fn convert_step_thought(t: &crate::domain::StepThought) -> pb::StepThought {
    let status = match t.status {
        crate::domain::ThoughtStatus::Available => pb::ThoughtStatus::Available as i32,
        crate::domain::ThoughtStatus::HiddenByProvider => {
            pb::ThoughtStatus::HiddenByProvider as i32
        }
        crate::domain::ThoughtStatus::Pruned => pb::ThoughtStatus::Pruned as i32,
        crate::domain::ThoughtStatus::TempStatsOnly => pb::ThoughtStatus::TempStatsOnly as i32,
    };
    let blocks = t
        .blocks
        .iter()
        .map(|b| pb::ThoughtBlock {
            kind: Some(match b {
                crate::domain::ThoughtBlock::Plain { text, signature } => {
                    pb::thought_block::Kind::Plain(pb::PlainThought {
                        text: text.clone(),
                        signature: signature.clone(),
                    })
                }
                crate::domain::ThoughtBlock::Redacted { data } => {
                    pb::thought_block::Kind::Redacted(pb::RedactedThought { data: data.clone() })
                }
            }),
        })
        .collect();
    pb::StepThought {
        status,
        blocks,
        plain_chars: t.plain_chars,
        redacted_count: t.redacted_count,
        redacted_bytes: t.redacted_bytes,
        tokens: t.tokens,
    }
}

#[cfg(test)]
mod approval_bridge_tests {
    use super::*;

    #[test]
    fn unsandboxed_escalation_requires_confirm_unsandboxed_and_live_grants_mutate_exec_policy() {
        let call_meta = vec![(
            "call_1".to_string(),
            "run_shell".to_string(),
            pb::EscalationKind::UnsandboxedCommand as i32,
        )];

        // Without confirm_unsandboxed = true, AllowOnce must be rejected and grants NOT applied.
        let unconfirmed = pb::ToolApprovalDecision {
            action: pb::ApprovalAction::AllowSession as i32,
            note: None,
            per_call_actions: HashMap::new(),
            remember_shell_allow: vec!["docker ps".into()],
            grant_read_paths: vec!["/data/ro".into()],
            grant_write_paths: vec!["/data/rw".into()],
            grant_network_domains: vec!["api.example.com".into()],
            grant_network_cidrs: vec!["10.0.0.0/24".into()],
            confirm_unsandboxed: false,
        };
        let eval_rejected = evaluate_tool_approval_decision(&call_meta, &unconfirmed);
        assert!(!eval_rejected.outcome.is_position_approved(0));
        assert!(eval_rejected.grant_read_paths.is_empty());
        assert!(eval_rejected.grant_network_domains.is_empty());

        // With confirm_unsandboxed = true, call is approved and live SharedExecutionPolicy is updated.
        let mut confirmed = unconfirmed;
        confirmed.confirm_unsandboxed = true;
        let eval_ok = evaluate_tool_approval_decision(&call_meta, &confirmed);
        assert!(eval_ok.outcome.is_position_approved(0));

        let exec_pol =
            sandbox::SharedExecutionPolicy::new(sandbox::ExecutionPolicy::default_coding());
        let appr_pol = SharedApprovalPolicy::new(ToolApprovalPolicy::from_execution_policy(
            &exec_pol.snapshot(),
        ));
        apply_live_approval_grants(&appr_pol, &exec_pol, &eval_ok);

        let snap = exec_pol.snapshot();
        assert!(snap
            .sandbox
            .filesystem
            .extra_read_paths
            .contains(&"/data/ro".to_string()));
        assert!(snap
            .sandbox
            .filesystem
            .extra_write_paths
            .contains(&"/data/rw".to_string()));
        assert!(snap
            .sandbox
            .network
            .allow_domains
            .contains(&"api.example.com".to_string()));
        assert!(snap
            .sandbox
            .network
            .allow_cidrs
            .contains(&"10.0.0.0/24".to_string()));
        assert!(snap
            .approval
            .shell_rules
            .allow
            .contains(&"docker ps".to_string()));
    }

    #[test]
    fn shared_policy_replace_switches_live_run_to_yolo_for_web_and_approvals() {
        let exec_pol =
            sandbox::SharedExecutionPolicy::new(sandbox::ExecutionPolicy::default_coding());
        let appr_pol = SharedApprovalPolicy::new(ToolApprovalPolicy::from_execution_policy(
            &exec_pol.snapshot(),
        ));

        let shell_call = crate::agent::ToolCallRequest {
            call_id: Some("call_shell".into()),
            tool: "run_shell".into(),
            args: serde_json::json!({"command": "echo hi"}),
        };
        assert!(!appr_pol
            .evaluate_batch(std::slice::from_ref(&shell_call))
            .prompt_indices
            .is_empty());
        assert!(!exec_pol.snapshot().is_yolo());

        let yolo_pb = sandbox::ExecutionPolicy::yolo().to_proto();
        exec_pol.replace(sandbox::ExecutionPolicy::from_proto(&yolo_pb));
        appr_pol.replace(build_agent_approval_policy(&yolo_pb));

        assert!(exec_pol.snapshot().is_yolo());
        assert_eq!(
            exec_pol.snapshot().sandbox.network.web_fetch_mode,
            sandbox::NetworkMode::Unrestricted
        );
        assert!(appr_pol
            .evaluate_batch(&[shell_call])
            .prompt_indices
            .is_empty());
    }

    #[test]
    fn tool_finished_output_delivers_full_up_to_64kib_and_truncates_on_utf8_boundary() {
        let twelve_k = "line\n".repeat(2_400); // 12,000 bytes
        let (out, trunc) = truncate_tool_finished_output(&twelve_k);
        assert!(!trunc);
        assert_eq!(out, twelve_k);

        // Multi-byte UTF-8 (3 bytes per Korean char) exceeding 64 KiB
        let big_korean = "가".repeat(30_000); // 90,000 bytes > 65,536
        let (out, trunc) = truncate_tool_finished_output(&big_korean);
        assert!(trunc);
        assert!(out.len() <= TOOL_FINISHED_MAX_BYTES);
        assert!(out.len() >= TOOL_FINISHED_MAX_BYTES - 3);
        assert!(out.is_char_boundary(out.len()));
        assert!(big_korean.starts_with(&out));
    }

    #[test]
    fn subagent_selective_approval_maps_parent_prefixed_ids_to_prompt_positions() {
        // Simulates `spawn_approval_bridge` with `parent_call_id = Some("s1_c0")` where
        // ProposedToolCall.call_id is `"s1_c0/s2_c0"` / `"s1_c0/s2_c1"`, even though the
        // native API provider emitted `"call_abc"` / `"toolu_xyz"` on ToolCallRequest.
        let call_meta = vec![
            (
                "s1_c0/s2_c0".to_string(),
                "edit_file".to_string(),
                pb::EscalationKind::ToolExecution as i32,
            ),
            (
                "s1_c0/s2_c1".to_string(),
                "run_shell".to_string(),
                pb::EscalationKind::ToolExecution as i32,
            ),
        ];
        let mut per_call_actions = HashMap::new();
        per_call_actions.insert(
            "s1_c0/s2_c0".to_string(),
            pb::ApprovalAction::AllowOnce as i32,
        );
        per_call_actions.insert("s1_c0/s2_c1".to_string(), pb::ApprovalAction::Deny as i32);
        let decision = pb::ToolApprovalDecision {
            action: pb::ApprovalAction::Deny as i32,
            per_call_actions,
            ..Default::default()
        };

        let eval = evaluate_tool_approval_decision(&call_meta, &decision);
        assert!(eval.outcome.any_approved());
        assert_eq!(eval.outcome.per_position, vec![true, false]);
        assert!(eval.outcome.is_position_approved(0));
        assert!(!eval.outcome.is_position_approved(1));
    }
}
