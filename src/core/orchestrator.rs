//! SessionOrchestrator: per-session serialization, atomic SendInput (Start/Steer/Queue),
//! CodingAgent execution with multi-turn timeline history, instructions, browser/MCP bridges,
//! per-call InteractionGate approvals, thoughts persistence, and dual EventBus publishing.
use crate::{
    agent::{
        compute_always_allow_hint, sandbox, AgentBackend, AgentConfig, AgentEvent, ApprovalOutcome,
        CancelToken, CodingAgent, EventSink, LivePolicy, OutputStream, PermissionDecision,
        PolicyScope, RunControl, SteerInbox, ToolApprovalGate, ToolCallRequest,
    },
    core::{
        event_bus::{GlobalEventBus, SessionEventBus},
        interaction_gate::InteractionGate,
        model::{effective_policy, retry_hint_from_str, run_state_from_str},
        store::RunFinish,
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

    /// Build a session-scoped [`BrowserRuntime`] port backed by live Chrome CDP/GUI bridges.
    pub fn browser_runtime(
        &self,
        default_account_id: String,
        default_session: String,
    ) -> Arc<dyn BrowserRuntime> {
        self.browser_runtime_with_help(default_account_id, default_session, false)
    }

    pub fn browser_runtime_with_help(
        &self,
        default_account_id: String,
        default_session: String,
        help_unlocked: bool,
    ) -> Arc<dyn BrowserRuntime> {
        Arc::new(ScopedBrowserRuntime {
            service: Arc::clone(&self.service),
            browser_control: Arc::clone(&self.browser_control),
            default_account_id,
            default_session,
            help_unlocked,
        })
    }
}

struct ScopedBrowserRuntime {
    service: Arc<Service>,
    browser_control: Arc<crate::browser_control::BrowserControlRegistry>,
    default_account_id: String,
    default_session: String,
    help_unlocked: bool,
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

    fn help_acknowledged(&self) -> bool {
        self.help_unlocked
    }
}

struct ActiveSessionRun {
    run_id: String,
    cancel: CancelToken,
    inbox: SteerInbox,
    queued: VecDeque<QueuedInput>,
    policy: Option<LivePolicy>,
    pending_policy: Option<sandbox::ExecutionPolicy>,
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

    pub fn active_policy(&self, session_id: &str) -> Option<LivePolicy> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .and_then(|active| active.policy.clone())
    }

    /// Live-update the active run's root `LivePolicy` when session policy changes mid-run
    /// (e.g. `/mode yolo`, `/sandbox`, `/permissions`, or `[A]` grant).
    /// Immediately visible to the main agent AND all running subagent scoped views.
    /// If the run is still initializing (`run_blocking` has not yet attached its live handle),
    /// buffers the policy in `pending_policy` so `run_blocking` applies it atomically on attach.
    pub fn update_active_policy(
        &self,
        session_id: &str,
        policy: &sandbox::ExecutionPolicy,
    ) -> bool {
        let mut active_map = self.active.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = active_map.get_mut(session_id) else {
            return false;
        };
        if let Some(live) = &active.policy {
            live.replace_root(policy.clone());
            active.pending_policy = None;
            true
        } else {
            active.pending_policy = Some(policy.clone());
            true
        }
    }

    /// Live-updates the active session's `LivePolicy` root and immediately re-evaluates
    /// all pending `ToolApproval` prompts for this session (auto-approving newly allowed
    /// prompts and auto-denying newly blocked ones).
    pub fn apply_live_policy(&self, session_id: &str, policy: &sandbox::ExecutionPolicy) {
        self.update_active_policy(session_id, policy);
        self.reevaluate_pending_approvals(session_id);
    }

    /// Re-evaluates all pending `ToolApproval` interactions in `session_id` against the
    /// current live policy (preserving each prompt's `PolicyScope::Subagent(mode)` if any).
    pub fn reevaluate_pending_approvals(&self, session_id: &str) {
        let Some(live_policy) = self.active_policy(session_id) else {
            return;
        };
        let Ok(pending) = self.store.list_pending_interactions(None, Some(session_id)) else {
            return;
        };
        for ix in pending {
            let Some(pb::interaction::Prompt::ToolApproval(prompt)) = ix.prompt.as_ref() else {
                continue;
            };
            if prompt.calls.is_empty() {
                continue;
            }
            let scope = prompt
                .subagent_mode
                .and_then(crate::tools::SubagentMode::from_proto)
                .map_or(PolicyScope::Main, PolicyScope::Subagent);
            let scoped_policy = live_policy.scoped(scope);
            let calls: Vec<ToolCallRequest> = prompt
                .calls
                .iter()
                .map(|c| ToolCallRequest {
                    call_id: Some(c.call_id.clone()),
                    tool: c.tool_name.clone(),
                    args: serde_json::from_str(&c.args_json).unwrap_or(serde_json::Value::Null),
                })
                .collect();
            let plan = scoped_policy.evaluate_batch(&calls);

            // If any call still requires user approval, keep the prompt pending
            // (engine.rs post-wait defense-in-depth blocks any newly denied call).
            if plan.needs_user_approval() {
                continue;
            }

            let all_allow = plan
                .decisions
                .iter()
                .all(|d| matches!(d, PermissionDecision::Allow));
            let all_deny = plan
                .decisions
                .iter()
                .all(|d| matches!(d, PermissionDecision::Deny { .. }));

            let has_allowed_unsandboxed =
                prompt
                    .calls
                    .iter()
                    .zip(plan.decisions.iter())
                    .any(|(c, d)| {
                        matches!(d, PermissionDecision::Allow)
                            && c.escalation_kind == pb::EscalationKind::UnsandboxedCommand as i32
                    });

            let decision = if all_allow {
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::AllowOnce as i32,
                    grant: None,
                    confirm_unsandboxed: has_allowed_unsandboxed,
                    note: Some("Auto-approved after live policy update".into()),
                    per_call_actions: HashMap::new(),
                }
            } else if all_deny {
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::Deny as i32,
                    grant: None,
                    confirm_unsandboxed: false,
                    note: Some("Auto-denied after live policy update".into()),
                    per_call_actions: HashMap::new(),
                }
            } else {
                let mut per_call_actions = HashMap::new();
                for (c, d) in prompt.calls.iter().zip(plan.decisions.iter()) {
                    let act = match d {
                        PermissionDecision::Allow => pb::ApprovalAction::AllowOnce as i32,
                        _ => pb::ApprovalAction::Deny as i32,
                    };
                    per_call_actions.insert(c.call_id.clone(), act);
                }
                pb::ToolApprovalDecision {
                    action: pb::ApprovalAction::Deny as i32,
                    grant: None,
                    confirm_unsandboxed: has_allowed_unsandboxed,
                    note: Some("Partially resolved after live policy update".into()),
                    per_call_actions,
                }
            };

            // Silently ignore Conflict if a human responder won the CAS race first.
            let _ = self.interactions.respond(pb::RespondInteractionRequest {
                interaction_id: ix.id,
                actor: Some(pb::InputOrigin {
                    channel_id: "system:policy".into(),
                    actor_id: "policy_update".into(),
                    actor_name: "Policy Update".into(),
                    external_message_id: None,
                }),
                decision: Some(pb::respond_interaction_request::Decision::ToolApproval(
                    decision,
                )),
            });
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
                    .finish_run(&run.id, "failed", RunFinish::default());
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
                policy: None,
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
                        finish_reason: None,
                    },
                )),
            });

            let orch_exec = Arc::clone(&orch);
            let sid = session_id.clone();
            let rid = run_id.clone();
            let rt_clone = rt.clone();
            let partial_text_buf = Arc::new(Mutex::new(String::new()));
            let partial_for_exec = Arc::clone(&partial_text_buf);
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
                    partial_for_exec,
                )
            })
            .await;

            let elapsed_ms = started.elapsed().as_millis() as u64;
            let (terminal_run_event, activity_preview) = match outcome {
                Ok(Ok(RunBlockingOutcome {
                    state,
                    answer_preview,
                    usage,
                    model_used,
                    finish_reason,
                })) => {
                    let _ = orch.store.finish_run(
                        &run_id,
                        &state,
                        RunFinish {
                            model_used: model_used.as_deref(),
                            usage: usage.as_ref(),
                            error: None,
                            finish_reason: finish_reason.as_deref(),
                            elapsed_ms,
                        },
                    );
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: run_state_from_str(&state),
                            error: None,
                            usage,
                            elapsed_ms,
                            finish_reason,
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
                    let partial_text = partial_text_buf
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    if !partial_text.is_empty() {
                        if let Ok(partial_item) =
                            orch.store.append_timeline_item(pb::TimelineItem {
                                id: String::new(),
                                session_id: session_id.clone(),
                                seq: 0,
                                run_id: Some(run_id.clone()),
                                created_at_ms: now_ms(),
                                body: Some(pb::timeline_item::Body::AssistantMessage(
                                    pb::AssistantMessageItem {
                                        parts: vec![pb::ContentPart {
                                            kind: Some(pb::content_part::Kind::Text(partial_text)),
                                        }],
                                        model: None,
                                        usage: None,
                                        timing: None,
                                        files_changed: Vec::new(),
                                    },
                                )),
                            })
                        {
                            orch.session_bus.publish_item(partial_item);
                        }
                    }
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
                    let _ = orch.store.finish_run(
                        &run_id,
                        "failed",
                        RunFinish {
                            error: Some(&err_detail),
                            elapsed_ms,
                            ..Default::default()
                        },
                    );
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: pb::RunState::Failed as i32,
                            error: Some(err_detail),
                            usage: None,
                            elapsed_ms,
                            finish_reason: None,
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
                        RunFinish {
                            error: Some(&err_detail),
                            elapsed_ms,
                            ..Default::default()
                        },
                    );
                    (
                        Some(pb::RunStatusChanged {
                            run_id: run_id.clone(),
                            state: pb::RunState::Failed as i32,
                            error: Some(err_detail),
                            usage: None,
                            elapsed_ms,
                            finish_reason: None,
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
        partial_text_buf: Arc<Mutex<String>>,
    ) -> Result<RunBlockingOutcome> {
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

        let gate = ToolApprovalGate::default();
        let initial_exec_policy = sandbox::ExecutionPolicy::from_proto(&policy);
        let live_policy = LivePolicy::new(initial_exec_policy);
        {
            let reg = Arc::clone(&self.subagent_registry);
            let sid = session_id.to_string();
            live_policy
                .set_subagent_lookup(Some(Arc::new(move |agent_id| reg.mode_for(&sid, agent_id))));
        }

        // Attach the single LivePolicy handle to the active run so mid-turn UpdateSession
        // and RespondInteraction grants take effect immediately across main & all subagents.
        // Apply any policy update that raced in during backend initialization.
        {
            let mut active_map = self.active.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(active) = active_map.get_mut(session_id) {
                if active.run_id == run_id {
                    if let Some(pending) = active.pending_policy.take() {
                        policy = pending.to_proto();
                        live_policy.replace_root(pending);
                    }
                    active.policy = Some(live_policy.clone());
                }
            }
        }
        let exec_policy = live_policy.effective();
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
            live_policy.clone(),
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
            parent_policy: live_policy.clone(),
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
        let expected_mode_for_help = crate::domain::SessionMode::from_temporary(temporary);
        let is_web_for_help = self
            .bridges
            .as_ref()
            .is_some_and(|b| !b.is_api_account(&account_id));
        let has_live_web_for_help = is_web_for_help
            && crate::core::service_backend::resolvable_provider_session_id(
                &self.store,
                session_id,
                &account_id,
                expected_mode_for_help,
            )
            .is_some();
        let browser_help_unlocked = (!is_web_for_help || has_live_web_for_help)
            && has_prior_browser_help(&self.store, session_id, user_item_seq);
        let browser_runtime = self.bridges.as_ref().map(|b| {
            b.browser_runtime_with_help(
                account_id.clone(),
                format!("ses:{session_id}"),
                browser_help_unlocked,
            )
        });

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

        // Bridge AgentEvent -> SessionEventBus + InteractionGate (with per-call approvals)
        let store_for_events = self.store.clone();
        let bus = Arc::clone(&self.session_bus);
        let ix_gate = Arc::clone(&self.interactions);
        let ws_id = workspace.id.clone();
        let ses_id = session_id.to_string();
        let r_id = run_id.to_string();
        let gate_clone = gate.clone();
        let policy_clone = live_policy.clone();
        let cancel_clone = cancel.clone();
        let rt_for_events = runtime.clone();
        let started_tool_args: Arc<
            std::sync::Mutex<std::collections::HashMap<(usize, usize), serde_json::Value>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let live_steps = Arc::new(Mutex::new(LiveStepState::default()));
        let live_steps_for_events = Arc::clone(&live_steps);
        let model_for_events = model_selection.as_ref().and_then(|m| m.model.clone());

        let events = EventSink::new(move |ev| match ev {
            AgentEvent::StepStarted { step } | AgentEvent::Synthesizing { step } => {
                // Flush any prior step's thought/prose before starting the next step (covers
                // malformed-JSON retries, late steering, and grace synthesis).
                flush_pending_step_preamble(
                    &store_for_events,
                    &bus,
                    &ses_id,
                    &r_id,
                    temporary,
                    model_for_events.as_deref(),
                    &live_steps_for_events,
                    &partial_text_buf,
                    Some(step),
                );
                if let Ok(mut buf) = partial_text_buf.lock() {
                    buf.clear();
                }
            }
            AgentEvent::Retrying { .. } => {
                if let Ok(mut buf) = partial_text_buf.lock() {
                    buf.clear();
                }
            }
            AgentEvent::StepThought {
                step,
                thought,
                timing,
            } => {
                if let Ok(mut st) = live_steps_for_events.lock() {
                    st.pending_thought = Some((step, thought, timing));
                }
            }
            AgentEvent::ModelResponse { step, text } => {
                let prose = extract_step_prose(&text);
                if !prose.trim().is_empty() {
                    if let Ok(mut st) = live_steps_for_events.lock() {
                        st.pending_prose = Some((step, prose));
                    }
                }
            }
            AgentEvent::StepCompleted { record } => {
                if !record.tool_calls.is_empty() || !record.observations.is_empty() {
                    flush_pending_step_preamble(
                        &store_for_events,
                        &bus,
                        &ses_id,
                        &r_id,
                        temporary,
                        model_for_events.as_deref(),
                        &live_steps_for_events,
                        &partial_text_buf,
                        None,
                    );
                    if let Ok(mut buf) = partial_text_buf.lock() {
                        buf.clear();
                    }
                    let need_thought = live_steps_for_events
                        .lock()
                        .ok()
                        .is_some_and(|st| !st.persisted_thought_steps.contains(&record.step));
                    if need_thought {
                        if let Some(thought) = &record.thought {
                            if persist_thought_item(
                                &store_for_events,
                                &bus,
                                &ses_id,
                                &r_id,
                                temporary,
                                record.step,
                                thought,
                                record.timing,
                            )
                            .is_ok()
                            {
                                if let Ok(mut st) = live_steps_for_events.lock() {
                                    st.persisted_thought_steps.insert(record.step);
                                }
                            }
                        }
                    }
                    let need_tools = live_steps_for_events
                        .lock()
                        .ok()
                        .is_some_and(|st| !st.persisted_tool_steps.contains(&record.step));
                    if need_tools
                        && persist_step_tools(
                            &store_for_events,
                            &bus,
                            &ses_id,
                            &r_id,
                            temporary,
                            &record,
                        )
                        .is_ok()
                    {
                        if let Ok(mut st) = live_steps_for_events.lock() {
                            st.persisted_tool_steps.insert(record.step);
                        }
                    }
                }
            }
            AgentEvent::ModelChunk { step, text } => {
                if let Ok(mut buf) = partial_text_buf.lock() {
                    const MAX_PARTIAL_BYTES: usize = 512 * 1024;
                    if buf.len() + text.len() <= MAX_PARTIAL_BYTES {
                        buf.push_str(&text);
                    } else if buf.len() < MAX_PARTIAL_BYTES {
                        let rem = MAX_PARTIAL_BYTES - buf.len();
                        let mut end = rem.min(text.len());
                        while end > 0 && !text.is_char_boundary(end) {
                            end -= 1;
                        }
                        buf.push_str(&text[..end]);
                    }
                }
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
                flush_pending_step_preamble(
                    &store_for_events,
                    &bus,
                    &ses_id,
                    &r_id,
                    temporary,
                    model_for_events.as_deref(),
                    &live_steps_for_events,
                    &partial_text_buf,
                    None,
                );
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
                flush_pending_step_preamble(
                    &store_for_events,
                    &bus,
                    &ses_id,
                    &r_id,
                    temporary,
                    model_for_events.as_deref(),
                    &live_steps_for_events,
                    &partial_text_buf,
                    None,
                );
                spawn_approval_bridge(
                    &rt_for_events,
                    &ix_gate,
                    &gate_clone,
                    &policy_clone,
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
            // - Lifecycle milestones (Started, Finished, Failed, etc.) are committed
            //   durably as TimelineItems or RunStatusChanged by the orchestrator itself.
            AgentEvent::BrowserTurn { .. }
            | AgentEvent::BrowserSession { .. }
            | AgentEvent::RequestPayload { .. }
            | AgentEvent::ModelInput { .. }
            | AgentEvent::ModelInfo { .. }
            | AgentEvent::StepUsage { .. }
            | AgentEvent::Started { .. }
            | AgentEvent::StreamAlive
            | AgentEvent::ToolApprovalResolved { .. }
            | AgentEvent::Steered { .. }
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
            policy: live_policy,
            volvoxcode_home: Some(volvoxcode_home),
            session_tmp_dir,
            proxy_uds_path,
            proxy_tcp_port,
            live_proxy: Some(live_proxy),
            is_web_provider: is_web_account,
            ..AgentConfig::default()
        };
        // Provider sessions (including `/temp` browser tabs) are retained across steps and turns,
        // so `CodingAgent` always sends incremental deltas rather than replaying full transcripts.
        config.temp_chat = false;
        config.max_steps = if profile.default_max_steps == 0 {
            crate::agent::DEFAULT_MAX_AGENT_STEPS
        } else {
            profile.default_max_steps as usize
        };

        let control = RunControl {
            cancel,
            inbox,
            approvals: gate,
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

        // Persist durable TimelineItems for any steps not already flushed live, plus final assistant message.
        let (persisted_thoughts, persisted_prose, last_persisted_prose, persisted_tools) =
            live_steps
                .lock()
                .map(|st| {
                    (
                        st.persisted_thought_steps.clone(),
                        st.persisted_prose.clone(),
                        st.last_persisted_prose.clone(),
                        st.persisted_tool_steps.clone(),
                    )
                })
                .unwrap_or_default();
        for step in &run_result.steps {
            if !persisted_thoughts.contains(&step.step) {
                if let Some(thought) = &step.thought {
                    persist_thought_item(
                        &self.store,
                        &self.session_bus,
                        session_id,
                        run_id,
                        temporary,
                        step.step,
                        thought,
                        step.timing,
                    )?;
                }
            }
            if !persisted_tools.contains(&step.step) {
                persist_step_tools(
                    &self.store,
                    &self.session_bus,
                    session_id,
                    run_id,
                    temporary,
                    step,
                )?;
            }
        }

        let pb_usage = run_result.usage.as_ref().map(|u| pb::TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
            reasoning_tokens: u.reasoning_tokens,
        });

        let is_cancelled = run_result.status == crate::agent::events::AgentStatus::Cancelled;
        let final_text = if is_cancelled {
            extract_step_prose(&run_result.final_response)
        } else {
            run_result.final_response.clone()
        };
        let final_prose_norm = extract_step_prose(&final_text);
        let final_step_already_persisted = run_result.steps.last().is_some_and(|s| {
            persisted_prose.get(&s.step).is_some_and(|p| {
                p == &final_prose_norm || s.model_response == run_result.final_response
            })
        }) || (!final_prose_norm.is_empty()
            && last_persisted_prose
                .as_ref()
                .is_some_and(|(_, p)| p == &final_prose_norm)
            && run_result
                .steps
                .last()
                .is_some_and(|s| s.model_response.trim().is_empty()));
        let has_final_text = !final_step_already_persisted && !final_text.trim().is_empty();
        let should_append_final = has_final_text
            || !run_result.files_changed.is_empty()
            || (!is_cancelled
                && (pb_usage.is_some()
                    || (!final_step_already_persisted && persisted_prose.is_empty())));
        if should_append_final {
            let final_parts = if has_final_text {
                vec![pb::ContentPart {
                    kind: Some(pb::content_part::Kind::Text(final_text)),
                }]
            } else {
                Vec::new()
            };
            let assistant_item = self.store.append_timeline_item(pb::TimelineItem {
                id: String::new(),
                session_id: session_id.to_string(),
                seq: 0,
                run_id: Some(run_id.to_string()),
                created_at_ms: now_ms(),
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: final_parts,
                        model: model_selection.as_ref().and_then(|m| m.model.clone()),
                        usage: pb_usage,
                        timing: None,
                        files_changed: run_result.files_changed.clone(),
                    },
                )),
            })?;
            self.session_bus.publish_item(assistant_item);
        }

        if let Some(hint) = run_result.user_hint {
            if let Ok(notice) = self.store.append_timeline_item(pb::TimelineItem {
                id: String::new(),
                session_id: session_id.to_string(),
                seq: 0,
                run_id: Some(run_id.to_string()),
                created_at_ms: now_ms(),
                body: Some(pb::timeline_item::Body::SystemNotice(
                    pb::SystemNoticeItem {
                        level: "info".into(),
                        message: hint,
                        error: None,
                    },
                )),
            }) {
                self.session_bus.publish_item(notice);
            }
        }

        let had_length_step = run_result
            .steps
            .iter()
            .any(|s| s.finish_reason.as_deref() == Some("length"));
        let finish_reason = run_result
            .steps
            .last()
            .and_then(|s| s.finish_reason.clone())
            .or_else(|| had_length_step.then(|| "length".to_string()));
        let state = run_result.status.as_str().to_string();
        let preview: String = run_result.final_response.chars().take(120).collect();
        let model_used = model_selection.and_then(|m| m.model);
        Ok(RunBlockingOutcome {
            state,
            answer_preview: preview,
            usage: pb_usage,
            model_used,
            finish_reason,
        })
    }
}

struct RunBlockingOutcome {
    state: String,
    answer_preview: String,
    usage: Option<pb::TokenUsage>,
    model_used: Option<String>,
    finish_reason: Option<String>,
}

/// Evaluates a resolved `ToolApprovalDecision` into an `ApprovalOutcome`,
/// enforcing `confirm_unsandboxed` for any `UnsandboxedCommand` escalation.
pub(crate) fn evaluate_tool_approval_decision(
    call_meta: &[(String, String, i32)],
    d: &pb::ToolApprovalDecision,
) -> ApprovalOutcome {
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

    for (cid, _tname, kind) in call_meta {
        let eff = d.per_call_actions.get(cid).copied().unwrap_or(d.action);
        let requires_unsandboxed_confirm = *kind == pb::EscalationKind::UnsandboxedCommand as i32;
        let approved = is_allow(eff) && (!requires_unsandboxed_confirm || d.confirm_unsandboxed);
        per_position.push(approved);
    }

    ApprovalOutcome {
        default_approved,
        per_position,
    }
}

/// Thin async helper bridging a `ToolApprovalRequested` event to `InteractionGate`.
///
/// Policy persistence, live policy updates, auth guards, and pending re-evaluation
/// are handled exclusively by the single gateway in `VolvoxCore::respond_interaction`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_approval_bridge(
    rt: &tokio::runtime::Handle,
    ix_gate: &Arc<InteractionGate>,
    gate: &ToolApprovalGate,
    policy: &LivePolicy,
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
    let gate_clone = gate.clone();
    let ws_id = ws_id.to_string();
    let ses_id = ses_id.to_string();
    let r_id = r_id.to_string();
    let cancel_clone = cancel.clone();

    let eff_snap = policy.effective();
    let subagent_mode = policy.scope().subagent_mode().map(|m| m.to_proto() as i32);
    let proposed: Vec<pb::ProposedToolCall> = calls
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let is_unsandboxed_shell = c.tool == "run_shell"
                && (c.args.get("unsandboxed").and_then(|v| v.as_bool()) == Some(true)
                    || eff_snap.sandbox.mode == sandbox::SandboxMode::Unrestricted);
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
            }
        })
        .collect();
    let always_allow = compute_always_allow_hint(&proposed, &eff_snap.approval.shell_rules);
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
            subagent_mode,
            always_allow,
        });
        match ix_gate
            .request_and_wait(&ws_id, &ses_id, &r_id, prompt, &cancel_clone)
            .await
        {
            Ok(resolved) => {
                let outcome = match resolved.resolution.and_then(|r| r.decision) {
                    Some(pb::interaction_resolution::Decision::ToolApproval(d)) => {
                        evaluate_tool_approval_decision(&call_meta, &d)
                    }
                    _ => ApprovalOutcome::uniform(false),
                };
                gate_clone.resolve_outcome_with(&approval_id, outcome, || {});
            }
            Err(_) => {
                gate_clone.resolve(&approval_id, false);
            }
        }
    });
}

/// True if this session has already successfully executed a `browser_control` `help`
/// call (or any subsequent browser action) strictly before `current_user_seq`.
fn has_prior_browser_help(store: &Store, session_id: &str, current_user_seq: i64) -> bool {
    if current_user_seq <= 1 {
        return false;
    }
    let Ok(page) = store.get_timeline(&pb::GetTimelineRequest {
        session_id: session_id.to_string(),
        before_seq: Some(current_user_seq),
        after_seq: None,
        limit: 200,
    }) else {
        return false;
    };
    page.items.iter().any(|item| {
        if item.seq >= current_user_seq {
            return false;
        }
        let Some(pb::timeline_item::Body::ToolExecution(te)) = &item.body else {
            return false;
        };
        te.ok && te.tool_name == "browser_control"
    })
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
                    if let Some(prev) = messages.last_mut().filter(|m| m.role == Role::Assistant) {
                        if let Some(Block::Text { text: prev_text }) = prev.blocks.last_mut() {
                            prev_text.push_str("\n\n");
                            prev_text.push_str(&text);
                            continue;
                        }
                    }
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

#[derive(Default)]
struct LiveStepState {
    pending_thought: Option<(usize, crate::domain::StepThought, crate::domain::StepTiming)>,
    pending_prose: Option<(usize, String)>,
    persisted_thought_steps: std::collections::HashSet<usize>,
    persisted_prose: std::collections::HashMap<usize, String>,
    last_persisted_prose: Option<(usize, String)>,
    persisted_tool_steps: std::collections::HashSet<usize>,
}

fn extract_step_prose(text: &str) -> String {
    crate::tools::codec::parse(text)
        .map(|(_, prose)| prose)
        .unwrap_or_else(|_| crate::tools::codec::visible_prose(text).trim().to_owned())
}

#[allow(clippy::too_many_arguments)]
fn persist_thought_item(
    store: &Store,
    bus: &SessionEventBus,
    session_id: &str,
    run_id: &str,
    temporary: bool,
    step: usize,
    thought: &crate::domain::StepThought,
    timing: crate::domain::StepTiming,
) -> Result<()> {
    let mut pb_thought = convert_step_thought(thought);
    if temporary {
        // /temp privacy policy: stats only, never persist raw thought blocks
        pb_thought.status = pb::ThoughtStatus::TempStatsOnly as i32;
        pb_thought.blocks.clear();
    }
    let item = store.append_timeline_item(pb::TimelineItem {
        id: String::new(),
        session_id: session_id.to_string(),
        seq: 0,
        run_id: Some(run_id.to_string()),
        created_at_ms: now_ms(),
        body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
            step: step as u32,
            thought: Some(pb_thought),
            timing: Some(pb::StepTiming {
                thinking_ms: timing.thinking_ms,
                answer_ms: timing.answer_ms,
                tools_ms: timing.tools_ms,
            }),
        })),
    })?;
    bus.publish_item(item);
    Ok(())
}

fn persist_step_tools(
    store: &Store,
    bus: &SessionEventBus,
    session_id: &str,
    run_id: &str,
    temporary: bool,
    step: &crate::agent::events::AgentStepRecord,
) -> Result<()> {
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
        let item = store.append_timeline_item(pb::TimelineItem {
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
        bus.publish_item(item);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_step_preamble(
    store: &Store,
    bus: &SessionEventBus,
    session_id: &str,
    run_id: &str,
    temporary: bool,
    model: Option<&str>,
    live_steps: &Mutex<LiveStepState>,
    partial_text_buf: &Mutex<String>,
    before_step: Option<usize>,
) {
    let (thought_to_persist, prose_to_persist) = {
        let Ok(mut st) = live_steps.lock() else {
            return;
        };
        let should_flush_thought = st
            .pending_thought
            .as_ref()
            .is_some_and(|(s, _, _)| before_step.is_none_or(|next| *s != next));
        let should_flush_prose = st
            .pending_prose
            .as_ref()
            .is_some_and(|(s, _)| before_step.is_none_or(|next| *s != next));
        let thought = if should_flush_thought {
            st.pending_thought
                .take()
                .filter(|(s, _, _)| !st.persisted_thought_steps.contains(s))
        } else {
            None
        };
        let prose = if should_flush_prose {
            st.pending_prose
                .take()
                .filter(|(s, _)| !st.persisted_prose.contains_key(s))
        } else {
            None
        };
        (thought, prose)
    };
    if let Some((step, thought, timing)) = thought_to_persist {
        if persist_thought_item(
            store, bus, session_id, run_id, temporary, step, &thought, timing,
        )
        .is_ok()
        {
            if let Ok(mut st) = live_steps.lock() {
                st.persisted_thought_steps.insert(step);
            }
        }
    }
    if let Some((step, prose)) = prose_to_persist {
        if let Ok(item) = store.append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: session_id.to_string(),
            seq: 0,
            run_id: Some(run_id.to_string()),
            created_at_ms: now_ms(),
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(prose.clone())),
                    }],
                    model: model.map(str::to_owned),
                    usage: None,
                    timing: None,
                    files_changed: Vec::new(),
                },
            )),
        }) {
            bus.publish_item(item);
            if let Ok(mut buf) = partial_text_buf.lock() {
                buf.clear();
            }
            if let Ok(mut st) = live_steps.lock() {
                st.last_persisted_prose = Some((step, prose.clone()));
                st.persisted_prose.insert(step, prose);
            }
        }
    }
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
    fn unsandboxed_escalation_requires_confirm_unsandboxed_and_live_policy_apply_grant() {
        let call_meta = vec![(
            "call_1".to_string(),
            "run_shell".to_string(),
            pb::EscalationKind::UnsandboxedCommand as i32,
        )];

        let grant = pb::PolicyGrant {
            shell_allow: vec!["docker ps".into()],
            read_paths: vec!["/data/ro".into()],
            write_paths: vec!["/data/rw".into()],
            network_domains: vec!["api.example.com".into()],
            network_cidrs: vec!["10.0.0.0/24".into()],
            ..Default::default()
        };

        // Without confirm_unsandboxed = true, AllowSession must be rejected.
        let unconfirmed = pb::ToolApprovalDecision {
            action: pb::ApprovalAction::AllowSession as i32,
            grant: Some(grant.clone()),
            confirm_unsandboxed: false,
            note: None,
            per_call_actions: HashMap::new(),
        };
        let outcome_rejected = evaluate_tool_approval_decision(&call_meta, &unconfirmed);
        assert!(!outcome_rejected.is_position_approved(0));

        // With confirm_unsandboxed = true, call is approved.
        let mut confirmed = unconfirmed;
        confirmed.confirm_unsandboxed = true;
        let outcome_ok = evaluate_tool_approval_decision(&call_meta, &confirmed);
        assert!(outcome_ok.is_position_approved(0));

        let live = LivePolicy::new(sandbox::ExecutionPolicy::default_coding());
        live.mutate_root(|p| p.apply_grant(&grant));
        let snap = live.effective();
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
    fn live_policy_replace_switches_live_run_to_yolo_for_web_and_approvals() {
        let live = LivePolicy::new(sandbox::ExecutionPolicy::default_coding());

        let shell_call = crate::agent::ToolCallRequest {
            call_id: Some("call_shell".into()),
            tool: "run_shell".into(),
            args: serde_json::json!({"command": "echo hi"}),
        };
        assert!(!live
            .evaluate_batch(std::slice::from_ref(&shell_call))
            .prompt_indices
            .is_empty());
        assert!(!live.effective().is_yolo());

        live.replace_root(sandbox::ExecutionPolicy::yolo());

        assert!(live.effective().is_yolo());
        assert_eq!(
            live.effective().sandbox.network.web_fetch_mode,
            sandbox::NetworkMode::Unrestricted
        );
        assert!(live.evaluate_batch(&[shell_call]).prompt_indices.is_empty());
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

        let outcome = evaluate_tool_approval_decision(&call_meta, &decision);
        assert!(outcome.any_approved());
        assert_eq!(outcome.per_position, vec![true, false]);
        assert!(outcome.is_position_approved(0));
        assert!(!outcome.is_position_approved(1));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_subscribe_backfills_length_finish_reason_after_fast_completion() {
        struct LengthBackend;
        impl AgentBackend for LengthBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                on_chunk("PARTIAL answer");
                Ok("PARTIAL answer".into())
            }
            fn ask_structured(
                &mut self,
                _: &crate::agent::AgentStepRequest,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<crate::agent::AgentStepResponse, String> {
                on_chunk("PARTIAL answer");
                Ok(crate::agent::AgentStepResponse {
                    text: "PARTIAL answer".into(),
                    finish_reason: Some("length".into()),
                    ..Default::default()
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let factory: BackendFactory = Arc::new(|_| Ok(Box::new(LengthBackend)));
        let orch = Arc::new(SessionOrchestrator::new(
            store.clone(),
            Arc::clone(&session_bus),
            global_bus,
            interactions,
            factory,
        ));
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "trunc-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    profile_id: Some("chat".into()),
                    title: Some("trunc".into()),
                    temporary: true,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let resp = orch
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "trunc-1".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("hi".into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        let run_id = resp.run_id.clone().unwrap();

        // Wait until the run has already finished and the session is idle BEFORE subscribing.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(Some(status)) = store.get_session_run_status(&session.id, &run_id) {
                    if status.state == pb::RunState::Completed as i32
                        && !orch.is_active(&session.id)
                    {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("run did not finish in time");

        let mut sub = session_bus
            .subscribe(pb::SubscribeSessionRequest {
                session_id: session.id.clone(),
                start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                include_ephemeral: true,
                run_id: Some(run_id.clone()),
            })
            .unwrap();

        let mut saw_text = String::new();
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(ev)) = sub.recv().await {
                match ev.payload {
                    Some(pb::session_event::Payload::ItemAdded(item)) => {
                        if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                            saw_text = join_text_parts(&a.parts);
                        }
                    }
                    Some(pb::session_event::Payload::RunChanged(r))
                        if r.state == pb::RunState::Completed as i32 =>
                    {
                        return r;
                    }
                    _ => {}
                }
            }
            panic!("stream ended without terminal RunChanged");
        })
        .await
        .expect("timed out waiting for backfilled terminal RunChanged");

        assert_eq!(saw_text, "PARTIAL answer");
        assert_eq!(terminal.run_id, run_id);
        assert_eq!(terminal.finish_reason.as_deref(), Some("length"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupted_stream_preserves_partial_text_and_backfills_failed_status() {
        struct CutBackend;
        impl AgentBackend for CutBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                on_chunk("PARTIAL answer");
                Err("stream ended without finish_reason or [DONE] (partial text: 14 chars)".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let factory: BackendFactory = Arc::new(|_| Ok(Box::new(CutBackend)));
        let orch = Arc::new(SessionOrchestrator::new(
            store.clone(),
            Arc::clone(&session_bus),
            global_bus,
            interactions,
            factory,
        ));
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "cut-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    profile_id: Some("chat".into()),
                    title: Some("cut".into()),
                    temporary: true,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let resp = orch
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "cut-1".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("hi".into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        let run_id = resp.run_id.clone().unwrap();

        // Wait until the failed run has already finished BEFORE subscribing.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(Some(status)) = store.get_session_run_status(&session.id, &run_id) {
                    if status.state == pb::RunState::Failed as i32 && !orch.is_active(&session.id) {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("failed run did not settle in time");

        let mut sub = session_bus
            .subscribe(pb::SubscribeSessionRequest {
                session_id: session.id.clone(),
                start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(resp.seq)),
                include_ephemeral: true,
                run_id: Some(run_id.clone()),
            })
            .unwrap();

        let mut saw_partial = String::new();
        let mut saw_error_notice = false;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(ev)) = sub.recv().await {
                match ev.payload {
                    Some(pb::session_event::Payload::ItemAdded(item)) => match item.body {
                        Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                            saw_partial = join_text_parts(&a.parts);
                        }
                        Some(pb::timeline_item::Body::SystemNotice(n)) if n.level == "error" => {
                            saw_error_notice = true;
                        }
                        _ => {}
                    },
                    Some(pb::session_event::Payload::RunChanged(r))
                        if r.state == pb::RunState::Failed as i32 =>
                    {
                        return r;
                    }
                    _ => {}
                }
            }
            panic!("stream ended without terminal Failed RunChanged");
        })
        .await
        .expect("timed out waiting for backfilled Failed RunChanged");

        assert_eq!(saw_partial, "PARTIAL answer");
        assert!(saw_error_notice);
        assert_eq!(terminal.run_id, run_id);
        assert_eq!(terminal.state, pb::RunState::Failed as i32);
        assert!(
            terminal.error.as_ref().is_some_and(|e| e
                .message
                .contains("stream ended without finish_reason or [DONE]")),
            "unexpected terminal error: {:?}",
            terminal.error
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn multi_step_tool_prose_is_emitted_and_persisted_in_chronological_order() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct ProseToolBackend {
            calls: AtomicUsize,
        }
        impl AgentBackend for ProseToolBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let s = "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```";
                    on_chunk(s);
                    Ok(s.into())
                } else {
                    let s = "Checked a.txt.";
                    on_chunk(s);
                    Ok(s.into())
                }
            }
            fn ask_structured(
                &mut self,
                _: &crate::agent::AgentStepRequest,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<crate::agent::AgentStepResponse, String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let s = "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```";
                    on_chunk(s);
                    Ok(crate::agent::AgentStepResponse {
                        text: s.into(),
                        thoughts: vec![crate::domain::ThoughtBlock::Plain {
                            text: "thought 1".into(),
                            signature: None,
                        }],
                        ..Default::default()
                    })
                } else {
                    let s = "Checked a.txt.";
                    on_chunk(s);
                    Ok(crate::agent::AgentStepResponse {
                        text: s.into(),
                        thoughts: vec![crate::domain::ThoughtBlock::Plain {
                            text: "thought 2".into(),
                            signature: None,
                        }],
                        ..Default::default()
                    })
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let factory: BackendFactory = Arc::new(|_| {
            Ok(Box::new(ProseToolBackend {
                calls: AtomicUsize::new(0),
            }))
        });
        let orch = Arc::new(SessionOrchestrator::new(
            store.clone(),
            Arc::clone(&session_bus),
            global_bus,
            interactions,
            factory,
        ));
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "prose-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    profile_id: Some("coding".into()),
                    title: Some("prose".into()),
                    temporary: false,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let mut sub = session_bus
            .subscribe(pb::SubscribeSessionRequest {
                session_id: session.id.clone(),
                start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(0)),
                include_ephemeral: true,
                run_id: None,
            })
            .unwrap();

        let resp = orch
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "prose-1".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("read a.txt".into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        let run_id = resp.run_id.clone().unwrap();

        let mut live_order = Vec::new();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(Ok(ev)) = sub.recv().await {
                match ev.payload {
                    Some(pb::session_event::Payload::ItemAdded(item)) => match item.body {
                        Some(pb::timeline_item::Body::Thought(t)) => {
                            live_order.push(format!("thought:{}", t.step));
                        }
                        Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                            live_order.push(format!("msg:{}", join_text_parts(&a.parts)));
                        }
                        Some(pb::timeline_item::Body::ToolExecution(te)) => {
                            live_order.push(format!("tool_item:{}", te.tool_name));
                        }
                        _ => {}
                    },
                    Some(pb::session_event::Payload::ToolStarted(t)) => {
                        live_order.push(format!("tool_started:{}", t.tool_name));
                    }
                    Some(pb::session_event::Payload::RunChanged(r))
                        if r.run_id == run_id && r.state == pb::RunState::Completed as i32 =>
                    {
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for completed run");

        assert_eq!(
            live_order,
            vec![
                "thought:1",
                "msg:Checking a.txt.",
                "tool_started:read_file",
                "tool_item:read_file",
                "thought:2",
                "msg:Checked a.txt.",
            ]
        );

        let page = store
            .get_timeline(&pb::GetTimelineRequest {
                session_id: session.id.clone(),
                before_seq: None,
                after_seq: None,
                limit: 50,
            })
            .unwrap();
        let stored_order: Vec<String> = page
            .items
            .into_iter()
            .filter_map(|item| match item.body {
                Some(pb::timeline_item::Body::UserMessage(_)) => Some("user".to_string()),
                Some(pb::timeline_item::Body::Thought(t)) => Some(format!("thought:{}", t.step)),
                Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                    Some(format!("msg:{}", join_text_parts(&a.parts)))
                }
                Some(pb::timeline_item::Body::ToolExecution(te)) => {
                    Some(format!("tool:{}", te.tool_name))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            stored_order,
            vec![
                "user",
                "thought:1",
                "msg:Checking a.txt.",
                "tool:read_file",
                "thought:2",
                "msg:Checked a.txt.",
            ]
        );

        // Prior history merges consecutive assistant messages cleanly for alternating-role APIs.
        let history = load_prior_history(&store, &session.id, 999);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[1].blocks.len(), 1);
        match &history[1].blocks[0] {
            Block::Text { text } => assert_eq!(text, "Checking a.txt.\n\nChecked a.txt."),
            other => panic!("expected merged text block, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn malformed_tool_retry_preserves_step_prose_without_broken_json() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MalformedOnceBackend {
            calls: AtomicUsize,
        }
        impl AgentBackend for MalformedOnceBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                let s = if n == 0 {
                    "Checking it.\n```json\n{\"tool_calls\":[{oops}]}\n```"
                } else {
                    "Done."
                };
                on_chunk(s);
                Ok(s.into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let factory: BackendFactory = Arc::new(|_| {
            Ok(Box::new(MalformedOnceBackend {
                calls: AtomicUsize::new(0),
            }))
        });
        let orch = Arc::new(SessionOrchestrator::new(
            store.clone(),
            Arc::clone(&session_bus),
            global_bus,
            interactions,
            factory,
        ));
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "malformed-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    profile_id: Some("coding".into()),
                    title: Some("malformed".into()),
                    temporary: false,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let resp = orch
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "malformed-1".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("test".into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        let run_id = resp.run_id.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(Some(status)) = store.get_session_run_status(&session.id, &run_id) {
                    if status.state == pb::RunState::Completed as i32
                        && !orch.is_active(&session.id)
                    {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for malformed retry run");

        let page = store
            .get_timeline(&pb::GetTimelineRequest {
                session_id: session.id,
                before_seq: None,
                after_seq: None,
                limit: 50,
            })
            .unwrap();
        let msgs: Vec<String> = page
            .items
            .into_iter()
            .filter_map(|item| match item.body {
                Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                    Some(join_text_parts(&a.parts))
                }
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec!["Checking it.", "Done."]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn max_steps_with_failed_or_empty_synthesis_does_not_duplicate_flushed_prose() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct MaxStepsBackend {
            calls: AtomicUsize,
            empty_synth: bool,
        }
        impl AgentBackend for MaxStepsBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    let s = "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```";
                    on_chunk(s);
                    Ok(s.into())
                } else if self.empty_synth {
                    // Grace synthesis ignores the no-tools instruction and emits only raw tool JSON.
                    Ok("```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```".into())
                } else {
                    Err("grace synthesis timed out".into())
                }
            }
        }

        for (case_idx, empty_synth) in [false, true].into_iter().enumerate() {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
            let store = Store::open(dir.path()).unwrap();
            let mut one_step_profile = store.get_profile("coding").unwrap();
            one_step_profile.id = "one-step".into();
            one_step_profile.default_max_steps = 1;
            store.upsert_profile(one_step_profile).unwrap();

            let session_bus = Arc::new(SessionEventBus::new(store.clone()));
            let global_bus = Arc::new(GlobalEventBus::new());
            let interactions = Arc::new(InteractionGate::new(
                store.clone(),
                Arc::clone(&session_bus),
                Arc::clone(&global_bus),
            ));
            let factory: BackendFactory = Arc::new(move |_| {
                Ok(Box::new(MaxStepsBackend {
                    calls: AtomicUsize::new(0),
                    empty_synth,
                }))
            });
            let orch = Arc::new(SessionOrchestrator::new(
                store.clone(),
                Arc::clone(&session_bus),
                global_bus,
                interactions,
                factory,
            ));
            let ws = store
                .create_workspace(pb::CreateWorkspaceRequest {
                    name: format!("maxsteps-ws-{case_idx}"),
                    root_path: Some(dir.path().to_string_lossy().into_owned()),
                    ..Default::default()
                })
                .unwrap();
            let session = store
                .create_session(
                    pb::CreateSessionRequest {
                        workspace_id: ws.id.clone(),
                        profile_id: Some("one-step".into()),
                        title: Some("maxsteps".into()),
                        temporary: false,
                        ..Default::default()
                    },
                    None,
                    None,
                )
                .unwrap();

            let resp = orch
                .send_input(
                    pb::SendInputRequest {
                        session_id: session.id.clone(),
                        idempotency_key: format!("maxsteps-{case_idx}"),
                        origin: None,
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text("read a.txt".into())),
                        }],
                        busy_policy: pb::BusyPolicy::Reject as i32,
                        model_override: None,
                    },
                    "user_input",
                )
                .unwrap();
            let run_id = resp.run_id.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if let Ok(Some(status)) = store.get_session_run_status(&session.id, &run_id) {
                        if status.state == pb::RunState::MaxSteps as i32
                            && !orch.is_active(&session.id)
                        {
                            break;
                        }
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("timed out waiting for max_steps run");

            let page = store
                .get_timeline(&pb::GetTimelineRequest {
                    session_id: session.id,
                    before_seq: None,
                    after_seq: None,
                    limit: 50,
                })
                .unwrap();
            let msgs: Vec<String> = page
                .items
                .into_iter()
                .filter_map(|item| match item.body {
                    Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                        let t = join_text_parts(&a.parts);
                        (!t.is_empty()).then_some(t)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                msgs,
                vec!["Checking a.txt."],
                "empty_synth={empty_synth} must not duplicate flushed prose"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn post_tool_error_does_not_dump_stale_partial_text_or_raw_tool_json() {
        struct FailAfterToolBackend;
        impl AgentBackend for FailAfterToolBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                on_chunk: &mut dyn FnMut(&str),
            ) -> std::result::Result<String, String> {
                let s = "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```";
                on_chunk(s);
                Ok(s.into())
            }
            fn set_step_artifacts(&mut self, _: &[String]) -> std::result::Result<(), String> {
                Err("artifact sync failed".into())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "hello").unwrap();
        let store = Store::open(dir.path()).unwrap();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let factory: BackendFactory = Arc::new(|_| Ok(Box::new(FailAfterToolBackend)));
        let orch = Arc::new(SessionOrchestrator::new(
            store.clone(),
            Arc::clone(&session_bus),
            global_bus,
            interactions,
            factory,
        ));
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "post-tool-err-ws".into(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                ..Default::default()
            })
            .unwrap();
        let session = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id.clone(),
                    profile_id: Some("coding".into()),
                    title: Some("post-tool-err".into()),
                    temporary: false,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        let resp = orch
            .send_input(
                pb::SendInputRequest {
                    session_id: session.id.clone(),
                    idempotency_key: "post-tool-err-1".into(),
                    origin: None,
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("read a.txt".into())),
                    }],
                    busy_policy: pb::BusyPolicy::Reject as i32,
                    model_override: None,
                },
                "user_input",
            )
            .unwrap();
        let run_id = resp.run_id.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(Some(status)) = store.get_session_run_status(&session.id, &run_id) {
                    if status.state == pb::RunState::Failed as i32 && !orch.is_active(&session.id) {
                        break;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for failed run");

        let page = store
            .get_timeline(&pb::GetTimelineRequest {
                session_id: session.id,
                before_seq: None,
                after_seq: None,
                limit: 50,
            })
            .unwrap();
        let msgs: Vec<String> = page
            .items
            .into_iter()
            .filter_map(|item| match item.body {
                Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                    Some(join_text_parts(&a.parts))
                }
                _ => None,
            })
            .collect();
        assert_eq!(msgs, vec!["Checking a.txt."]);
    }
}
