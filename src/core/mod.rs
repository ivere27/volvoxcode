//! Volvox Core Control Plane: orthogonal Workspace -> Session -> Run/Timeline engine.
pub mod auth;
pub mod event_bus;
pub mod interaction_gate;
pub mod model;
pub mod orchestrator;
pub(crate) mod prompt_transport;
pub mod service_backend;
pub mod store;
pub mod subagent;
pub mod triggers;
pub mod worktree;

use crate::{agent::CancelToken, domain::Result, rpc::pb, store::Store};
use auth::CallerIdentity;
use event_bus::{GlobalEventBus, SessionEventBus};
use interaction_gate::InteractionGate;
use orchestrator::{BackendFactory, RuntimeToolBridges, SessionOrchestrator};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use triggers::TriggerEngine;

/// Single source of truth (SSOT) for the Volvox Core Daemon.
pub struct VolvoxCore {
    pub store: Store,
    pub session_bus: Arc<SessionEventBus>,
    pub global_bus: Arc<GlobalEventBus>,
    pub interactions: Arc<InteractionGate>,
    pub orchestrator: Arc<SessionOrchestrator>,
    pub triggers: Arc<TriggerEngine>,
    policy_lock: Mutex<()>,
    shutdown: CancelToken,
}

impl VolvoxCore {
    pub fn new(store: Store, backend_factory: BackendFactory) -> Arc<Self> {
        Self::new_with_bridges(store, backend_factory, None)
    }

    pub fn new_with_bridges(
        store: Store,
        backend_factory: BackendFactory,
        bridges: Option<Arc<RuntimeToolBridges>>,
    ) -> Arc<Self> {
        let _ = store.recover_core_state();
        let session_bus = Arc::new(SessionEventBus::new(store.clone()));
        let global_bus = Arc::new(GlobalEventBus::new());
        let interactions = Arc::new(InteractionGate::new(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
        ));
        let orchestrator = Arc::new(SessionOrchestrator::new_with_bridges(
            store.clone(),
            Arc::clone(&session_bus),
            Arc::clone(&global_bus),
            Arc::clone(&interactions),
            backend_factory,
            bridges,
        ));
        let triggers = Arc::new(TriggerEngine::new(
            store.clone(),
            Arc::clone(&orchestrator),
            Arc::clone(&global_bus),
        ));
        let shutdown = CancelToken::new();
        Arc::new(Self {
            store,
            session_bus,
            global_bus,
            interactions,
            orchestrator,
            triggers,
            policy_lock: Mutex::new(()),
            shutdown,
        })
    }

    pub fn start_background_tasks(&self) {
        self.triggers.spawn_cron_loop(self.shutdown.clone());
        let wt_base = worktree::worktree_base_dir(self.store.root());
        let _ =
            worktree::prune_worktrees(&self.store, &wt_base, worktree::DEFAULT_WORKTREE_KEEP_COUNT);
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
        self.orchestrator.cancel_all();
    }

    // --- Authorized High-Level Entry Points ---

    fn resolve_policy_for_check(
        &self,
        profile_id: &str,
        workspace_override: Option<&pb::ExecutionPolicy>,
        session_override: Option<&pb::ExecutionPolicy>,
    ) -> crate::agent::sandbox::ExecutionPolicy {
        let profile = self
            .store
            .get_profile(profile_id)
            .unwrap_or_else(|_| model::builtin_profiles().remove(0));
        let eff = model::effective_policy(&profile, workspace_override, session_override);
        crate::agent::sandbox::ExecutionPolicy::from_proto(&eff)
    }

    fn enforce_policy_change_guard(
        caller: &CallerIdentity,
        action: &str,
        baseline: &crate::agent::sandbox::ExecutionPolicy,
        candidate: &crate::agent::sandbox::ExecutionPolicy,
    ) -> Result<()> {
        if candidate.requires_local_owner() || candidate.widens_sandbox_compared_to(baseline) {
            caller.require_local_owner(action)?;
        }
        if candidate.widens_approvals_compared_to(baseline) {
            caller.require_approvals()?;
        }
        Ok(())
    }

    pub fn create_workspace(
        &self,
        caller: &CallerIdentity,
        req: pb::CreateWorkspaceRequest,
    ) -> Result<pb::Workspace> {
        caller.require_admin("CreateWorkspace")?;
        if req
            .root_path
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            caller.require_local_owner("CreateWorkspace(root_path)")?;
        }
        if let Some(override_pb) = req.policy_override.as_ref() {
            let prof_id = if req.default_profile_id.trim().is_empty() {
                let kind =
                    pb::WorkspaceKind::try_from(req.kind).unwrap_or(pb::WorkspaceKind::Unspecified);
                model::default_profile_for_kind(kind)
            } else {
                req.default_profile_id.as_str()
            };
            let baseline = self.resolve_policy_for_check(prof_id, None, None);
            let candidate = crate::agent::sandbox::ExecutionPolicy::from_proto(override_pb);
            Self::enforce_policy_change_guard(
                caller,
                "CreateWorkspace(policy_override)",
                &baseline,
                &candidate,
            )?;
        }
        let ws = self.store.create_workspace(req)?;
        self.global_bus
            .publish(pb::global_event::Payload::WorkspaceChanged(ws.clone()));
        Ok(ws)
    }

    pub fn update_workspace(
        &self,
        caller: &CallerIdentity,
        req: pb::UpdateWorkspaceRequest,
    ) -> Result<pb::Workspace> {
        caller.require_workspace_access(&req.id)?;
        let ws = {
            let _policy_guard = self.policy_lock.lock().unwrap_or_else(|e| e.into_inner());
            let existing = self.store.get_workspace(&req.id)?;
            let old_policy = self.resolve_policy_for_check(
                &existing.default_profile_id,
                existing.policy_override.as_ref(),
                None,
            );
            let new_profile_id = req
                .default_profile_id
                .as_deref()
                .unwrap_or(&existing.default_profile_id);
            let new_override = if req.clear_policy_override {
                None
            } else if req.policy_override.is_some() {
                req.policy_override.as_ref()
            } else {
                existing.policy_override.as_ref()
            };
            let new_policy = self.resolve_policy_for_check(new_profile_id, new_override, None);
            Self::enforce_policy_change_guard(
                caller,
                "UpdateWorkspace(policy_override)",
                &old_policy,
                &new_policy,
            )?;
            self.store.update_workspace(req)?
        };
        self.global_bus
            .publish(pb::global_event::Payload::WorkspaceChanged(ws.clone()));
        Ok(ws)
    }

    pub fn upsert_profile(
        &self,
        caller: &CallerIdentity,
        req: pb::AgentProfile,
    ) -> Result<pb::AgentProfile> {
        caller.require_admin("UpsertProfile")?;
        if let Some(pol) = req.default_policy.as_ref() {
            let candidate = crate::agent::sandbox::ExecutionPolicy::from_proto(pol);
            let baseline = self
                .store
                .get_profile(&req.id)
                .ok()
                .and_then(|p| p.default_policy)
                .map(|p| crate::agent::sandbox::ExecutionPolicy::from_proto(&p))
                .unwrap_or_else(crate::agent::sandbox::ExecutionPolicy::default_coding);
            Self::enforce_policy_change_guard(
                caller,
                "UpsertProfile(default_policy)",
                &baseline,
                &candidate,
            )?;
        }
        self.store.upsert_profile(req)
    }

    pub fn resolve_local_workspace(
        &self,
        caller: &CallerIdentity,
        req: pb::ResolveLocalWorkspaceRequest,
    ) -> Result<pb::Workspace> {
        caller.require_local_owner("ResolveLocalWorkspace")?;
        let ws = self
            .store
            .resolve_local_workspace(&req.root_path, req.create_if_missing)?;
        self.global_bus
            .publish(pb::global_event::Payload::WorkspaceChanged(ws.clone()));
        Ok(ws)
    }

    pub fn delete_workspace(&self, caller: &CallerIdentity, workspace_id: &str) -> Result<()> {
        caller.require_admin("DeleteWorkspace")?;
        let ws = self.store.get_workspace(workspace_id)?;
        let sessions = self.store.list_sessions(&pb::ListSessionsRequest {
            workspace_id: Some(workspace_id.to_string()),
            include_archived: true,
            limit: 500,
            cursor: None,
        })?;
        for s in &sessions {
            if self.orchestrator.is_active(&s.id) {
                return Err(crate::domain::ServiceError::conflict(format!(
                    "cannot delete workspace while session {} has an active run; cancel it first",
                    s.id
                )));
            }
        }
        for s in &sessions {
            self.orchestrator.close_provider_session_for(&s.id);
        }
        self.store.delete_workspace(workspace_id)?;
        let _ = self
            .store
            .delete_knowledge_source(&format!("ws:{workspace_id}:notes"));
        for s in &sessions {
            self.session_bus.remove_session(&s.id);
            if let (Some(root), Some(wt)) = (ws.root_path.as_deref(), s.worktree_path.as_deref()) {
                worktree::remove_worktree(
                    Path::new(root),
                    Path::new(wt),
                    s.worktree_branch.as_deref(),
                );
            }
        }
        if let Some(space_dir) = self.store.workspace_notes_dir(workspace_id).parent() {
            let _ = std::fs::remove_dir_all(space_dir);
        }
        Ok(())
    }

    pub fn create_session(
        &self,
        caller: &CallerIdentity,
        req: pb::CreateSessionRequest,
    ) -> Result<pb::Session> {
        caller.require_workspace_access(&req.workspace_id)?;
        let ws = self.store.get_workspace(&req.workspace_id)?;
        let profile_id = req
            .profile_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&ws.default_profile_id);
        let baseline = self.resolve_policy_for_check(
            &ws.default_profile_id,
            ws.policy_override.as_ref(),
            None,
        );
        let candidate = self.resolve_policy_for_check(
            profile_id,
            ws.policy_override.as_ref(),
            req.policy_override.as_ref(),
        );
        Self::enforce_policy_change_guard(
            caller,
            "CreateSession(policy_override)",
            &baseline,
            &candidate,
        )?;
        let (wt_path, wt_branch) = if req.isolation == pb::SessionIsolation::GitWorktree as i32 {
            let root = ws.root_path.as_deref().ok_or_else(|| {
                crate::domain::ServiceError::invalid(
                    "GIT_WORKTREE requires a coding workspace with root_path",
                )
            })?;
            let temp_id = crate::domain::id("wt");
            let wt_base = worktree::worktree_base_dir(self.store.root());
            let handle =
                worktree::create_worktree_in_base(Path::new(root), &ws.id, &temp_id, &wt_base)?;
            (
                Some(handle.path.to_string_lossy().into_owned()),
                Some(handle.branch),
            )
        } else {
            (None, None)
        };
        let session = match self
            .store
            .create_session(req, wt_path.clone(), wt_branch.clone())
        {
            Ok(s) => s,
            Err(err) => {
                if let (Some(root), Some(wt)) = (ws.root_path.as_deref(), wt_path.as_deref()) {
                    worktree::remove_worktree(Path::new(root), Path::new(wt), wt_branch.as_deref());
                }
                return Err(err);
            }
        };
        self.global_bus
            .publish(pb::global_event::Payload::SessionChanged(session.clone()));
        Ok(session)
    }

    pub fn update_session(
        &self,
        caller: &CallerIdentity,
        req: pb::UpdateSessionRequest,
    ) -> Result<pb::Session> {
        let (updated, policy_changed) = {
            let _policy_guard = self.policy_lock.lock().unwrap_or_else(|e| e.into_inner());
            let existing = self.store.get_session(&req.id)?;
            caller.require_workspace_access(&existing.workspace_id)?;
            let ws = self.store.get_workspace(&existing.workspace_id)?;
            let old_policy = self.resolve_policy_for_check(
                &existing.profile_id,
                ws.policy_override.as_ref(),
                existing.policy_override.as_ref(),
            );
            let new_profile_id = req.profile_id.as_deref().unwrap_or(&existing.profile_id);
            let new_override = if req.clear_policy_override {
                None
            } else if req.policy_override.is_some() {
                req.policy_override.as_ref()
            } else {
                existing.policy_override.as_ref()
            };
            let new_policy = self.resolve_policy_for_check(
                new_profile_id,
                ws.policy_override.as_ref(),
                new_override,
            );
            Self::enforce_policy_change_guard(
                caller,
                "UpdateSession(policy_override)",
                &old_policy,
                &new_policy,
            )?;
            let updated = self.store.update_session(req)?;
            let changed = new_policy != old_policy;
            if changed {
                self.orchestrator
                    .update_active_policy(&updated.id, &new_policy);
                self.session_bus.publish(pb::SessionEvent {
                    session_id: updated.id.clone(),
                    seq: updated.last_seq,
                    at_ms: crate::domain::now_ms(),
                    ephemeral: false,
                    payload: Some(pb::session_event::Payload::SessionUpdated(updated.clone())),
                });
            }
            (updated, changed)
        };
        if policy_changed {
            self.orchestrator.reevaluate_pending_approvals(&updated.id);
        }
        self.global_bus
            .publish(pb::global_event::Payload::SessionChanged(updated.clone()));
        Ok(updated)
    }

    /// Single policy-aware gateway for resolving Interactions across TUI, App, Telegram, and Slack.
    ///
    /// Enforces `CallerIdentity` auth/widening guards and `confirm_unsandboxed` BEFORE CAS,
    /// persists and applies any `ALLOW_SESSION`/`ALLOW_WORKSPACE` grant atomically BEFORE waking
    /// the suspended worker, broadcasts `SessionUpdated`/`SessionChanged`, and re-evaluates
    /// any remaining pending approval prompts in the session.
    pub fn respond_interaction(
        &self,
        caller: &CallerIdentity,
        mut req: pb::RespondInteractionRequest,
    ) -> Result<pb::Interaction> {
        let ix = self.store.get_interaction(&req.interaction_id)?;
        caller.require_workspace_access(&ix.workspace_id)?;

        struct PendingGrantApply {
            session_id: String,
            workspace_id: String,
            grant: pb::PolicyGrant,
            apply_to_workspace: bool,
        }

        let mut pending_grant: Option<PendingGrantApply> = None;

        if let Some(pb::respond_interaction_request::Decision::ToolApproval(ref mut decision)) =
            req.decision
        {
            caller.require_approvals()?;
            if decision.confirm_unsandboxed {
                caller.require_local_owner("RespondInteraction(confirm_unsandboxed)")?;
            }
            let prompt = match ix.prompt.as_ref() {
                Some(pb::interaction::Prompt::ToolApproval(p)) => p,
                _ => {
                    return Err(crate::domain::ServiceError::invalid(
                        "interaction is not a tool approval prompt",
                    ));
                }
            };

            let is_allow_action = |act: i32| {
                matches!(
                    pb::ApprovalAction::try_from(act),
                    Ok(pb::ApprovalAction::AllowOnce)
                        | Ok(pb::ApprovalAction::AllowSession)
                        | Ok(pb::ApprovalAction::AllowWorkspace)
                )
            };
            let mut has_session_action = false;
            let mut has_workspace_action = false;
            for call in &prompt.calls {
                let eff = decision
                    .per_call_actions
                    .get(&call.call_id)
                    .copied()
                    .unwrap_or(decision.action);
                if eff == pb::ApprovalAction::AllowSession as i32 {
                    has_session_action = true;
                } else if eff == pb::ApprovalAction::AllowWorkspace as i32 {
                    has_workspace_action = true;
                }
                if is_allow_action(eff)
                    && call.escalation_kind == pb::EscalationKind::UnsandboxedCommand as i32
                    && !decision.confirm_unsandboxed
                {
                    return Err(crate::domain::ServiceError::invalid(
                        "approving an unsandboxed command requires confirm_unsandboxed=true",
                    ));
                }
            }

            if !has_session_action && !has_workspace_action {
                // Invariant: ALLOW_ONCE / DENY (or empty calls / all per-call Deny) never mutates policy.
                decision.grant = None;
            } else {
                if decision.grant.is_none() {
                    decision.grant = prompt
                        .always_allow
                        .as_ref()
                        .and_then(crate::agent::grant_from_always_allow_hint);
                }

                if let Some(grant) = decision.grant.clone() {
                    // Pre-CAS validation so unauthorized/widening grants fail BEFORE CAS commits.
                    let _policy_guard = self.policy_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let ws = self.store.get_workspace(&ix.workspace_id)?;
                    let session = self.store.get_session(&ix.session_id)?;
                    let old_session_policy = self.resolve_policy_for_check(
                        &session.profile_id,
                        ws.policy_override.as_ref(),
                        session.policy_override.as_ref(),
                    );
                    let mut new_session_policy = old_session_policy.clone();
                    if new_session_policy.apply_grant(&grant) {
                        Self::enforce_policy_change_guard(
                            caller,
                            "RespondInteraction(policy_grant)",
                            &old_session_policy,
                            &new_session_policy,
                        )?;
                    }
                    if has_workspace_action {
                        let old_ws_policy = self.resolve_policy_for_check(
                            &ws.default_profile_id,
                            ws.policy_override.as_ref(),
                            None,
                        );
                        let mut cand_ws = old_ws_policy.clone();
                        if cand_ws.apply_grant(&grant) {
                            Self::enforce_policy_change_guard(
                                caller,
                                "RespondInteraction(workspace_policy_grant)",
                                &old_ws_policy,
                                &cand_ws,
                            )?;
                        }
                    }
                    pending_grant = Some(PendingGrantApply {
                        session_id: ix.session_id.clone(),
                        workspace_id: ix.workspace_id.clone(),
                        grant,
                        apply_to_workspace: has_workspace_action,
                    });
                }
            }
        }

        let mut policy_updated = false;
        let resolved = self.interactions.respond_with(req, |_| {
            let Some(pending) = pending_grant.take() else {
                return;
            };
            // Serialize against concurrent UpdateSession/UpdateWorkspace/RespondInteraction
            // and re-read latest DB state to prevent lost updates.
            let _policy_guard = self.policy_lock.lock().unwrap_or_else(|e| e.into_inner());

            let Ok(ws) = self.store.get_workspace(&pending.workspace_id) else {
                eprintln!(
                    "warn: respond_interaction failed to reload workspace {} for policy grant",
                    pending.workspace_id
                );
                return;
            };
            let ws_before_override = ws.policy_override.clone();
            if pending.apply_to_workspace {
                let old_ws_policy = self.resolve_policy_for_check(
                    &ws.default_profile_id,
                    ws.policy_override.as_ref(),
                    None,
                );
                let mut new_ws_policy = old_ws_policy.clone();
                if new_ws_policy.apply_grant(&pending.grant) {
                    if let Err(err) = Self::enforce_policy_change_guard(
                        caller,
                        "RespondInteraction(workspace_policy_grant)",
                        &old_ws_policy,
                        &new_ws_policy,
                    ) {
                        eprintln!(
                            "warn: respond_interaction skipped workspace grant after concurrent change: {err}"
                        );
                    } else {
                        match self.store.update_workspace(pb::UpdateWorkspaceRequest {
                            id: pending.workspace_id.clone(),
                            name: None,
                            description: None,
                            default_profile_id: None,
                            default_model: None,
                            policy_override: Some(new_ws_policy.to_proto()),
                            mcp_servers: Vec::new(),
                            replace_mcp_servers: false,
                            instructions: None,
                            archived: None,
                            clear_default_model: false,
                            clear_policy_override: false,
                        }) {
                            Ok(updated_ws) => {
                                self.global_bus
                                    .publish(pb::global_event::Payload::WorkspaceChanged(updated_ws));
                            }
                            Err(err) => {
                                eprintln!(
                                    "warn: respond_interaction failed to persist workspace policy grant: {err}"
                                );
                            }
                        }
                    }
                }
            }

            let Ok(session) = self.store.get_session(&pending.session_id) else {
                eprintln!(
                    "warn: respond_interaction failed to reload session {} for policy grant",
                    pending.session_id
                );
                return;
            };
            // Resolve `old_session_policy` against `ws_before_override` so that even when
            // `session.policy_override` is `None` (inheriting workspace policy) and
            // `AllowWorkspace` just updated the workspace, we still detect the delta and
            // update LivePolicy, broadcast SessionUpdated, and re-evaluate pending approvals.
            let old_session_policy = self.resolve_policy_for_check(
                &session.profile_id,
                ws_before_override.as_ref(),
                session.policy_override.as_ref(),
            );
            let mut new_session_policy = old_session_policy.clone();
            if !new_session_policy.apply_grant(&pending.grant) {
                return;
            }
            if let Err(err) = Self::enforce_policy_change_guard(
                caller,
                "RespondInteraction(policy_grant)",
                &old_session_policy,
                &new_session_policy,
            ) {
                eprintln!(
                    "warn: respond_interaction skipped session grant after concurrent change: {err}"
                );
                return;
            }
            match self.store.update_session(pb::UpdateSessionRequest {
                id: pending.session_id.clone(),
                title: None,
                profile_id: None,
                model: None,
                policy_override: Some(new_session_policy.to_proto()),
                archived: None,
                clear_model: false,
                clear_policy_override: false,
            }) {
                Ok(updated_session) => {
                    self.orchestrator
                        .update_active_policy(&pending.session_id, &new_session_policy);
                    self.session_bus.publish(pb::SessionEvent {
                        session_id: updated_session.id.clone(),
                        seq: updated_session.last_seq,
                        at_ms: crate::domain::now_ms(),
                        ephemeral: false,
                        payload: Some(pb::session_event::Payload::SessionUpdated(
                            updated_session.clone(),
                        )),
                    });
                    self.global_bus
                        .publish(pb::global_event::Payload::SessionChanged(updated_session));
                    policy_updated = true;
                }
                Err(err) => {
                    eprintln!(
                        "warn: respond_interaction failed to persist session policy grant: {err}"
                    );
                }
            }
        })?;

        if policy_updated {
            self.orchestrator
                .reevaluate_pending_approvals(&ix.session_id);
        }

        Ok(resolved)
    }

    pub fn fork_session(
        &self,
        caller: &CallerIdentity,
        req: pb::ForkSessionRequest,
    ) -> Result<pb::Session> {
        let source = self.store.get_session(&req.source_session_id)?;
        caller.require_workspace_access(&source.workspace_id)?;
        let ws = self.store.get_workspace(&source.workspace_id)?;
        let baseline = self.resolve_policy_for_check(
            &ws.default_profile_id,
            ws.policy_override.as_ref(),
            None,
        );
        let source_policy = self.resolve_policy_for_check(
            &source.profile_id,
            ws.policy_override.as_ref(),
            source.policy_override.as_ref(),
        );
        Self::enforce_policy_change_guard(
            caller,
            "ForkSession(policy_override)",
            &baseline,
            &source_policy,
        )?;
        let effective_isolation = if req.isolation == pb::SessionIsolation::Unspecified as i32 {
            source.isolation
        } else {
            req.isolation
        };
        let (wt_path, wt_branch) =
            if effective_isolation == pb::SessionIsolation::GitWorktree as i32 {
                let root = ws.root_path.as_deref().ok_or_else(|| {
                    crate::domain::ServiceError::invalid(
                        "GIT_WORKTREE requires a coding workspace with root_path",
                    )
                })?;
                let temp_id = crate::domain::id("wt");
                let wt_base = worktree::worktree_base_dir(self.store.root());
                let handle =
                    worktree::create_worktree_in_base(Path::new(root), &ws.id, &temp_id, &wt_base)?;
                (
                    Some(handle.path.to_string_lossy().into_owned()),
                    Some(handle.branch),
                )
            } else {
                (None, None)
            };
        let forked = match self
            .store
            .fork_session(req, wt_path.clone(), wt_branch.clone())
        {
            Ok(s) => s,
            Err(err) => {
                if let (Some(root), Some(wt)) = (ws.root_path.as_deref(), wt_path.as_deref()) {
                    worktree::remove_worktree(Path::new(root), Path::new(wt), wt_branch.as_deref());
                }
                return Err(err);
            }
        };
        self.global_bus
            .publish(pb::global_event::Payload::SessionChanged(forked.clone()));
        Ok(forked)
    }

    pub fn delete_session(&self, caller: &CallerIdentity, session_id: &str) -> Result<()> {
        let session = self.store.get_session(session_id)?;
        caller.require_workspace_access(&session.workspace_id)?;
        if self.orchestrator.is_active(session_id) {
            return Err(crate::domain::ServiceError::conflict(
                "cannot delete session while a run is active; cancel the run first",
            ));
        }
        let ws = self.store.get_workspace(&session.workspace_id)?;
        self.orchestrator.close_provider_session_for(session_id);
        self.orchestrator.remove_session_subagents(session_id);
        self.store.delete_session(session_id)?;
        self.session_bus.remove_session(session_id);
        if let (Some(root), Some(wt)) = (ws.root_path.as_deref(), session.worktree_path.as_deref())
        {
            worktree::remove_worktree(
                Path::new(root),
                Path::new(wt),
                session.worktree_branch.as_deref(),
            );
        }
        Ok(())
    }

    pub fn get_session_diff(
        &self,
        caller: &CallerIdentity,
        req: pb::GetSessionDiffRequest,
    ) -> Result<pb::SessionDiff> {
        const DEFAULT_MAX_DIFF_BYTES: usize = 256 * 1024;
        let session = self.store.get_session(&req.session_id)?;
        caller.require_workspace_access(&session.workspace_id)?;
        let ws = self.store.get_workspace(&session.workspace_id)?;
        let target_dir = session
            .worktree_path
            .as_deref()
            .or(ws.root_path.as_deref())
            .ok_or_else(|| {
                crate::domain::ServiceError::invalid(
                    "GetSessionDiff requires a workspace with a git root_path or worktree",
                )
            })?;
        let path = Path::new(target_dir);
        let files_changed = worktree::worktree_changed_files(path)?;
        if req.stat_only {
            return Ok(pb::SessionDiff {
                session_id: session.id,
                branch: session.worktree_branch,
                diff: String::new(),
                has_changes: !files_changed.is_empty(),
                files_changed,
                truncated: false,
                diff_artifact_id: None,
            });
        }
        let full_diff = worktree::worktree_diff(path)?;
        let has_changes = !full_diff.trim().is_empty() || !files_changed.is_empty();
        let max_bytes = if req.max_bytes == 0 {
            DEFAULT_MAX_DIFF_BYTES
        } else {
            req.max_bytes as usize
        };
        let (diff, truncated, diff_artifact_id) = if full_diff.len() > max_bytes {
            let mut cut = max_bytes;
            while cut > 0 && !full_diff.is_char_boundary(cut) {
                cut -= 1;
            }
            let art = self.store.artifact(
                &session.workspace_id,
                &format!("{}.diff", session.id),
                "text/x-diff",
                full_diff.as_bytes(),
                "tool_output",
            )?;
            (full_diff[..cut].to_string(), true, Some(art.id))
        } else {
            (full_diff, false, None)
        };
        Ok(pb::SessionDiff {
            session_id: session.id,
            branch: session.worktree_branch,
            diff,
            files_changed,
            has_changes,
            truncated,
            diff_artifact_id,
        })
    }

    pub fn merge_worktree(
        &self,
        caller: &CallerIdentity,
        req: pb::MergeWorktreeRequest,
    ) -> Result<pb::MergeWorktreeResult> {
        let session = self.store.get_session(&req.session_id)?;
        caller.require_workspace_access(&session.workspace_id)?;
        let ws = self.store.get_workspace(&session.workspace_id)?;
        let (Some(root), Some(wt), Some(branch)) = (
            ws.root_path.as_deref(),
            session.worktree_path.as_deref(),
            session.worktree_branch.as_deref(),
        ) else {
            return Err(crate::domain::ServiceError::invalid(
                "session does not have an active GIT_WORKTREE",
            ));
        };
        let strategy =
            pb::MergeStrategy::try_from(req.strategy).unwrap_or(pb::MergeStrategy::Merge);
        let (merged, summary, conflict_files, commit_sha) = worktree::merge_worktree(
            Path::new(root),
            Path::new(wt),
            branch,
            req.commit_message.as_deref(),
            strategy,
        )?;
        if merged && req.delete_after_merge {
            worktree::remove_worktree(Path::new(root), Path::new(wt), Some(branch));
            let _ = self.store.clear_session_worktree(&session.id);
        }
        Ok(pb::MergeWorktreeResult {
            merged,
            summary,
            conflict_files,
            commit_sha,
        })
    }

    pub fn discard_worktree(&self, caller: &CallerIdentity, session_id: &str) -> Result<()> {
        let session = self.store.get_session(session_id)?;
        caller.require_workspace_access(&session.workspace_id)?;
        let ws = self.store.get_workspace(&session.workspace_id)?;
        if let (Some(root), Some(wt)) = (ws.root_path.as_deref(), session.worktree_path.as_deref())
        {
            worktree::remove_worktree(
                Path::new(root),
                Path::new(wt),
                session.worktree_branch.as_deref(),
            );
            self.store.clear_session_worktree(&session.id)?;
        }
        Ok(())
    }
}
