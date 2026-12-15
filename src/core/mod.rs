//! Volvox Core Control Plane: orthogonal Workspace -> Session -> Run/Timeline engine.
pub mod auth;
pub mod event_bus;
pub mod interaction_gate;
pub mod model;
pub mod orchestrator;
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
use std::{path::Path, sync::Arc};
use triggers::TriggerEngine;

/// Single source of truth (SSOT) for the Volvox Core Daemon.
pub struct VolvoxCore {
    pub store: Store,
    pub session_bus: Arc<SessionEventBus>,
    pub global_bus: Arc<GlobalEventBus>,
    pub interactions: Arc<InteractionGate>,
    pub orchestrator: Arc<SessionOrchestrator>,
    pub triggers: Arc<TriggerEngine>,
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
        let ws = self.store.update_workspace(req)?;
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
        if new_policy != old_policy {
            self.orchestrator
                .update_active_policy(&updated.id, &new_policy.to_proto());
        }
        self.global_bus
            .publish(pb::global_event::Payload::SessionChanged(updated.clone()));
        Ok(updated)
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
