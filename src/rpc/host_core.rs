//! Volvox Core RPC dispatch handlers (Workspace, Session, Interaction, Event, Trigger, Channel, Principal).
use super::{host::Host, pb};
use crate::{
    core::auth::CallerIdentity,
    domain::{ErrorCode, Result, ServiceError},
};
use futures_util::{Stream, StreamExt};
use prost::Message;
use std::sync::Arc;

fn decode<M: Message + Default>(bytes: &[u8]) -> Result<M> {
    M::decode(bytes).map_err(|e| ServiceError::invalid(format!("invalid protobuf request: {e}")))
}

impl Host {
    /// Attempts to handle a Volvox Core Control Plane RPC. Returns `Ok(Some(bytes))` if handled,
    /// or `Ok(None)` if the path belongs to low-level runtime services.
    pub async fn hold_sessions(
        self: &Arc<Self>,
        stream: impl Stream<Item = Result<pb::SessionLeaseUpdate>> + Send,
    ) -> Result<pb::Empty> {
        self.hold_sessions_as(&CallerIdentity::LocalOwner, stream)
            .await
    }

    pub async fn hold_sessions_as(
        self: &Arc<Self>,
        caller: &CallerIdentity,
        stream: impl Stream<Item = Result<pb::SessionLeaseUpdate>> + Send,
    ) -> Result<pb::Empty> {
        struct ClientLeaseGuard {
            leases: Arc<super::session_leases::WorkspaceLeaseAggregator>,
            store: crate::store::Store,
            lease_id: super::session_leases::ClientLeaseId,
        }
        impl Drop for ClientLeaseGuard {
            fn drop(&mut self) {
                self.leases.unregister(&self.store, self.lease_id);
            }
        }
        let ws = self.workspace_state().ok_or_else(|| {
            ServiceError::invalid("HoldSessions is only supported on a workspace host")
        })?;
        let lease_id = ws.session_leases.register();
        let _guard = ClientLeaseGuard {
            leases: Arc::clone(&ws.session_leases),
            store: self.service.store.clone(),
            lease_id,
        };
        let cancel = self.cache_cancel.clone();
        tokio::pin!(stream);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                maybe_item = stream.next() => {
                    let Some(item) = maybe_item else {
                        break;
                    };
                    let update = item?;
                    let mut allowed = Vec::with_capacity(update.session_ids.len());
                    for sid in update.session_ids {
                        if sid.trim().is_empty() {
                            continue;
                        }
                        match self.core.store.get_session(&sid) {
                            Ok(session) => {
                                caller.require_workspace_access(&session.workspace_id)?;
                                allowed.push(sid);
                            }
                            Err(err) if err.code == ErrorCode::NotFound => {
                                // Session may have been deleted concurrently before the client updated its snapshot.
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    ws.session_leases
                        .update(&self.service.store, lease_id, allowed);
                }
            }
        }
        Ok(pb::Empty {})
    }

    pub(super) async fn dispatch_core(
        self: &Arc<Self>,
        caller: &CallerIdentity,
        path: &str,
        bytes: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let out = match path {
            // =================================================================
            // WorkspaceService
            // =================================================================
            "/volvox.v1.WorkspaceService/CreateWorkspace" => {
                let req: pb::CreateWorkspaceRequest = decode(bytes)?;
                self.core.create_workspace(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/GetWorkspace" => {
                let req: pb::WorkspaceRef = decode(bytes)?;
                caller.require_workspace_access(&req.id)?;
                self.core.store.get_workspace(&req.id)?.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/ListWorkspaces" => {
                let req: pb::ListWorkspacesRequest = decode(bytes)?;
                let allowed = caller.allowed_workspace_set();
                let workspaces = self
                    .core
                    .store
                    .list_workspaces(req.include_archived)?
                    .into_iter()
                    .filter(|w| allowed.as_ref().is_none_or(|set| set.contains(&w.id)))
                    .collect();
                pb::WorkspaceList { workspaces }.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/UpdateWorkspace" => {
                let req: pb::UpdateWorkspaceRequest = decode(bytes)?;
                self.core.update_workspace(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/DeleteWorkspace" => {
                let req: pb::WorkspaceRef = decode(bytes)?;
                self.core.delete_workspace(caller, &req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/ResolveLocalWorkspace" => {
                let req: pb::ResolveLocalWorkspaceRequest = decode(bytes)?;
                self.core
                    .resolve_local_workspace(caller, req)?
                    .encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/ListProfiles" => pb::ProfileList {
                profiles: self.core.store.list_profiles()?,
            }
            .encode_to_vec(),
            "/volvox.v1.WorkspaceService/UpsertProfile" => {
                let req: pb::AgentProfile = decode(bytes)?;
                self.core.upsert_profile(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/DeleteProfile" => {
                caller.require_admin("DeleteProfile")?;
                let req: pb::ProfileRef = decode(bytes)?;
                self.core.store.delete_profile(&req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/QueryKnowledge" => {
                let req: pb::KnowledgeQuery = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                if let Some(src) = req.source.as_deref() {
                    if let Some(rest) = src.strip_prefix("ws:") {
                        let target_ws = rest.split(':').next().unwrap_or("");
                        if !target_ws.is_empty() {
                            caller.require_workspace_access(target_ws)?;
                        }
                    } else if !caller.is_admin() {
                        return Err(ServiceError::permission_denied(
                            "querying non-workspace knowledge sources requires admin scope",
                        ));
                    }
                }
                let default_src = req.workspace_id.as_deref().map(|w| format!("ws:{w}:notes"));
                let src = req.source.as_deref().or(default_src.as_deref());
                let limit = if req.limit == 0 {
                    8
                } else {
                    req.limit as usize
                };
                let allowed = caller.allowed_workspace_set();
                let excerpts = crate::knowledge::query(&self.core.store, &req.query, src, limit)?
                    .into_iter()
                    .filter(|e| {
                        let Some(set) = allowed.as_ref() else {
                            return true;
                        };
                        e.source
                            .strip_prefix("ws:")
                            .and_then(|r| r.split(':').next())
                            .is_some_and(|ws| set.contains(ws))
                    })
                    .map(|e| pb::KnowledgeExcerpt {
                        source: e.source,
                        path: e.path,
                        line: e.line as u64,
                        text: e.text,
                        hash: e.hash,
                        citation: e.citation,
                    })
                    .collect();
                pb::KnowledgeResults { excerpts }.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/SaveNote" => {
                let req: pb::SaveNoteRequest = decode(bytes)?;
                caller.require_workspace_access(&req.workspace_id)?;
                self.core.store.save_note(req)?.encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/ListNotes" => {
                let req: pb::WorkspaceRef = decode(bytes)?;
                caller.require_workspace_access(&req.id)?;
                pb::NoteList {
                    notes: self.core.store.list_notes(&req.id)?,
                }
                .encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/ListThoughts" => {
                let req: pb::ListThoughtsRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let filter = crate::domain::ListThoughtsFilter {
                    conversation_id: req.session_id,
                    workspace: req.workspace_id,
                    model: req.model,
                    query: req.query,
                    days: req.days,
                    only_outliers: req.only_outliers,
                    limit: req.limit,
                    offset: req.offset,
                };
                let (items, total) = self
                    .core
                    .store
                    .list_thoughts_scoped(&filter, allowed.as_ref())?;
                pb::ThoughtList {
                    items: items
                        .into_iter()
                        .map(super::codec::thought_summary_to)
                        .collect(),
                    total,
                }
                .encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/GetThought" => {
                let req: pb::ThoughtRef = decode(bytes)?;
                let detail = self.core.store.get_thought(&req.id)?;
                caller.require_workspace_access(&detail.summary.workspace)?;
                super::codec::thought_detail_to(detail).encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/GetThoughtStats" => {
                let req: pb::ThoughtStatsRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let stats = self.core.store.thought_stats_scoped(
                    req.workspace_id.as_deref(),
                    req.days,
                    allowed.as_ref(),
                )?;
                super::codec::thought_stats_to(stats).encode_to_vec()
            }
            "/volvox.v1.WorkspaceService/PruneThoughts" => {
                caller.require_admin("PruneThoughts")?;
                let req: pb::PruneThoughtsRequest = decode(bytes)?;
                let res = self.core.store.prune_thoughts(req.days, req.dry_run)?;
                pb::PruneThoughtsResult {
                    effective_days: res.effective_days,
                    eligible_steps: res.eligible_steps,
                    pruned_steps: res.pruned_steps,
                    reclaimed_bytes: res.reclaimed_bytes,
                    dry_run: res.dry_run,
                }
                .encode_to_vec()
            }

            // =================================================================
            // SessionService
            // =================================================================
            "/volvox.v1.SessionService/CreateSession" => {
                let req: pb::CreateSessionRequest = decode(bytes)?;
                self.core.create_session(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/GetSession" => {
                let req: pb::SessionRef = decode(bytes)?;
                let session = self.core.store.get_session(&req.id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                session.encode_to_vec()
            }
            "/volvox.v1.SessionService/ListSessions" => {
                let req: pb::ListSessionsRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let sessions = self
                    .core
                    .store
                    .list_sessions(&req)?
                    .into_iter()
                    .filter(|s| {
                        allowed
                            .as_ref()
                            .is_none_or(|set| set.contains(&s.workspace_id))
                    })
                    .collect();
                pb::SessionList {
                    sessions,
                    next_cursor: None,
                }
                .encode_to_vec()
            }
            "/volvox.v1.SessionService/UpdateSession" => {
                let req: pb::UpdateSessionRequest = decode(bytes)?;
                self.core.update_session(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/ForkSession" => {
                let req: pb::ForkSessionRequest = decode(bytes)?;
                self.core.fork_session(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/DeleteSession" => {
                let req: pb::SessionRef = decode(bytes)?;
                self.core.delete_session(caller, &req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.SessionService/SendInput" => {
                let req: pb::SendInputRequest = decode(bytes)?;
                let session = self.core.store.get_session(&req.session_id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                self.core
                    .orchestrator
                    .send_input(req, "user_input")?
                    .encode_to_vec()
            }
            "/volvox.v1.SessionService/CancelRun" => {
                let req: pb::CancelRunRequest = decode(bytes)?;
                let session = self.core.store.get_session(&req.session_id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                self.core
                    .orchestrator
                    .cancel_run(&req.session_id, req.run_id.as_deref())?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.SessionService/ListQueuedInputs" => {
                let req: pb::SessionRef = decode(bytes)?;
                let session = self.core.store.get_session(&req.id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                pb::QueuedInputList {
                    items: self.core.orchestrator.list_queued_inputs(&req.id),
                }
                .encode_to_vec()
            }
            "/volvox.v1.SessionService/CancelQueuedInput" => {
                let req: pb::CancelQueuedInputRequest = decode(bytes)?;
                let session = self.core.store.get_session(&req.session_id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                self.core
                    .orchestrator
                    .cancel_queued_input(&req.session_id, &req.item_id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.SessionService/GetSessionDiff" => {
                let req: pb::GetSessionDiffRequest = decode(bytes)?;
                self.core.get_session_diff(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/MergeWorktree" => {
                let req: pb::MergeWorktreeRequest = decode(bytes)?;
                self.core.merge_worktree(caller, req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/DiscardWorktree" => {
                let req: pb::SessionRef = decode(bytes)?;
                self.core.discard_worktree(caller, &req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.SessionService/GetTimeline" => {
                let req: pb::GetTimelineRequest = decode(bytes)?;
                let session = self.core.store.get_session(&req.session_id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                self.core.store.get_timeline(&req)?.encode_to_vec()
            }
            "/volvox.v1.SessionService/GetTimelineItem" => {
                let req: pb::TimelineItemRef = decode(bytes)?;
                let session = self.core.store.get_session(&req.session_id)?;
                caller.require_workspace_access(&session.workspace_id)?;
                self.core
                    .store
                    .get_timeline_item(&req.session_id, &req.item_id)?
                    .encode_to_vec()
            }

            // =================================================================
            // InteractionService
            // =================================================================
            "/volvox.v1.InteractionService/ListPending" => {
                let req: pb::ListPendingRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let interactions = self
                    .core
                    .interactions
                    .list_pending(req.workspace_id.as_deref(), req.session_id.as_deref())?
                    .into_iter()
                    .filter(|i| {
                        allowed
                            .as_ref()
                            .is_none_or(|set| set.contains(&i.workspace_id))
                    })
                    .collect();
                pb::InteractionList { interactions }.encode_to_vec()
            }
            "/volvox.v1.InteractionService/Respond" => {
                let req: pb::RespondInteractionRequest = decode(bytes)?;
                let ix = self.core.store.get_interaction(&req.interaction_id)?;
                caller.require_workspace_access(&ix.workspace_id)?;
                if matches!(
                    req.decision,
                    Some(pb::respond_interaction_request::Decision::ToolApproval(_))
                ) {
                    caller.require_approvals()?;
                }
                self.core.interactions.respond(req)?.encode_to_vec()
            }

            // =================================================================
            // TriggerService
            // =================================================================
            "/volvox.v1.TriggerService/UpsertTrigger" => {
                let req: pb::UpsertTriggerRequest = decode(bytes)?;
                caller.require_workspace_access(&req.workspace_id)?;
                self.core.store.upsert_trigger(req)?.encode_to_vec()
            }
            "/volvox.v1.TriggerService/ListTriggers" => {
                let req: pb::ListTriggersRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let triggers = self
                    .core
                    .store
                    .list_triggers(req.workspace_id.as_deref())?
                    .into_iter()
                    .filter(|t| {
                        allowed
                            .as_ref()
                            .is_none_or(|set| set.contains(&t.workspace_id))
                    })
                    .collect();
                pb::TriggerList { triggers }.encode_to_vec()
            }
            "/volvox.v1.TriggerService/DeleteTrigger" => {
                let req: pb::TriggerRef = decode(bytes)?;
                let existing = self.core.store.get_trigger(&req.id)?;
                caller.require_workspace_access(&existing.workspace_id)?;
                self.core.store.delete_trigger(&req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.TriggerService/FireTriggerNow" => {
                let req: pb::TriggerRef = decode(bytes)?;
                let existing = self.core.store.get_trigger(&req.id)?;
                caller.require_workspace_access(&existing.workspace_id)?;
                self.core.triggers.fire_now(&req.id)?.encode_to_vec()
            }

            // =================================================================
            // ChannelService
            // =================================================================
            "/volvox.v1.ChannelService/RegisterChannel" => {
                caller.require_channel_or_admin("RegisterChannel")?;
                let req: pb::RegisterChannelRequest = decode(bytes)?;
                self.core.store.register_channel(req)?.encode_to_vec()
            }
            "/volvox.v1.ChannelService/HeartbeatChannel" => {
                caller.require_channel_or_admin("HeartbeatChannel")?;
                let req: pb::ChannelRef = decode(bytes)?;
                self.core.store.heartbeat_channel(&req.id)?.encode_to_vec()
            }
            "/volvox.v1.ChannelService/UnregisterChannel" => {
                caller.require_channel_or_admin("UnregisterChannel")?;
                let req: pb::ChannelRef = decode(bytes)?;
                self.core.store.unregister_channel(&req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.ChannelService/ListChannels" => {
                caller.require_channel_or_admin("ListChannels")?;
                pb::ChannelList {
                    channels: self.core.store.list_channels()?,
                }
                .encode_to_vec()
            }
            "/volvox.v1.ChannelService/UpsertBinding" => {
                let req: pb::UpsertBindingRequest = decode(bytes)?;
                caller.require_workspace_access(&req.workspace_id)?;
                if let Some(existing_id) = req.id.as_deref().filter(|s| !s.is_empty()) {
                    if let Ok(existing) = self.core.store.get_binding(existing_id) {
                        caller.require_workspace_access(&existing.workspace_id)?;
                    }
                }
                self.core.store.upsert_binding(req)?.encode_to_vec()
            }
            "/volvox.v1.ChannelService/ListBindings" => {
                let req: pb::ListBindingsRequest = decode(bytes)?;
                if let Some(ws_id) = &req.workspace_id {
                    caller.require_workspace_access(ws_id)?;
                }
                let allowed = caller.allowed_workspace_set();
                let bindings = self
                    .core
                    .store
                    .list_bindings(&req)?
                    .into_iter()
                    .filter(|b| {
                        allowed
                            .as_ref()
                            .is_none_or(|set| set.contains(&b.workspace_id))
                    })
                    .collect();
                pb::ChannelBindingList { bindings }.encode_to_vec()
            }
            "/volvox.v1.ChannelService/DeleteBinding" => {
                let req: pb::BindingRef = decode(bytes)?;
                let existing = self.core.store.get_binding(&req.id)?;
                caller.require_workspace_access(&existing.workspace_id)?;
                self.core.store.delete_binding(&req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.ChannelService/AckDelivery" => {
                let req: pb::AckDeliveryRequest = decode(bytes)?;
                let existing = self.core.store.get_binding(&req.binding_id)?;
                caller.require_workspace_access(&existing.workspace_id)?;
                self.core.store.ack_delivery(
                    &req.binding_id,
                    &req.session_id,
                    req.delivered_seq,
                )?;
                pb::Empty {}.encode_to_vec()
            }

            // =================================================================
            // PlatformService: Principal Management
            // =================================================================
            "/volvox.v1.PlatformService/ListPrincipals" => {
                caller.require_admin("ListPrincipals")?;
                pb::PrincipalList {
                    principals: self.core.store.list_principals()?,
                }
                .encode_to_vec()
            }
            "/volvox.v1.PlatformService/CreatePrincipal" => {
                caller.require_admin("CreatePrincipal")?;
                let req: pb::CreatePrincipalRequest = decode(bytes)?;
                self.core.store.create_principal(req)?.encode_to_vec()
            }
            "/volvox.v1.PlatformService/RevokePrincipal" => {
                caller.require_admin("RevokePrincipal")?;
                let req: pb::PrincipalRef = decode(bytes)?;
                self.core.store.revoke_principal(&req.id)?;
                pb::Empty {}.encode_to_vec()
            }
            "/volvox.v1.PlatformService/GetSubagentConfig" => self
                .core
                .store
                .get_subagent_config()?
                .to_proto()
                .encode_to_vec(),
            "/volvox.v1.PlatformService/SetSubagentConfig" => {
                caller.require_admin("SetSubagentConfig")?;
                let req: pb::SubagentConfig = decode(bytes)?;
                let cfg = crate::store::SubagentConfig::from_proto(req);
                self.core
                    .store
                    .set_subagent_config(&cfg)?
                    .to_proto()
                    .encode_to_vec()
            }

            _ => return Ok(None),
        };
        Ok(Some(out))
    }

    pub async fn subscribe_session(
        &self,
        caller: &CallerIdentity,
        req: pb::SubscribeSessionRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::SessionEvent>>> {
        let session = self.core.store.get_session(&req.session_id)?;
        caller.require_workspace_access(&session.workspace_id)?;
        self.core.session_bus.subscribe(req)
    }

    pub async fn subscribe_global(
        &self,
        caller: &CallerIdentity,
        req: pb::SubscribeGlobalRequest,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::GlobalEvent>>> {
        Ok(self
            .core
            .global_bus
            .subscribe(req, caller.allowed_workspace_set()))
    }
}
