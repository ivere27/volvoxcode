//! Unified Human-in-the-Loop InteractionGate (ToolApproval + AskUser + AuthChallenge).
//! Guarantees atomic first-responder-wins resolution across all channels via SQLite CAS.
use crate::{
    agent::CancelToken,
    core::event_bus::{GlobalEventBus, SessionEventBus},
    domain::{id, now_ms, Result, ServiceError},
    rpc::pb,
    store::Store,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;

pub struct InteractionGate {
    store: Store,
    session_bus: Arc<SessionEventBus>,
    global_bus: Arc<GlobalEventBus>,
    waiters: Mutex<HashMap<String, oneshot::Sender<pb::Interaction>>>,
}

impl InteractionGate {
    pub fn new(
        store: Store,
        session_bus: Arc<SessionEventBus>,
        global_bus: Arc<GlobalEventBus>,
    ) -> Self {
        Self {
            store,
            session_bus,
            global_bus,
            waiters: Mutex::new(HashMap::new()),
        }
    }

    /// Creates a durable pending Interaction, publishes it to Session & Global buses,
    /// and suspends until resolved by any channel or cancelled.
    pub async fn request_and_wait(
        &self,
        workspace_id: &str,
        session_id: &str,
        run_id: &str,
        prompt: pb::interaction::Prompt,
        cancel: &CancelToken,
    ) -> Result<pb::Interaction> {
        let ix = self.store.create_interaction(pb::Interaction {
            id: id("ix"),
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
            run_id: run_id.to_string(),
            state: pb::InteractionState::Pending as i32,
            created_at_ms: now_ms(),
            expires_at_ms: None,
            prompt: Some(prompt),
            resolution: None,
        })?;

        let (tx, rx) = oneshot::channel();
        self.waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ix.id.clone(), tx);

        // Update session status to WAITING_INTERACTION
        if let Ok(updated_session) = self.store.set_session_runtime_state(
            session_id,
            pb::SessionStatus::WaitingInteraction,
            Some(run_id),
        ) {
            self.session_bus.publish(pb::SessionEvent {
                session_id: session_id.to_string(),
                seq: updated_session.last_seq,
                at_ms: now_ms(),
                ephemeral: false,
                payload: Some(pb::session_event::Payload::SessionUpdated(
                    updated_session.clone(),
                )),
            });
            self.global_bus
                .publish(pb::global_event::Payload::SessionChanged(updated_session));
        }

        // Broadcast InteractionRequested to both buses
        self.session_bus.publish(pb::SessionEvent {
            session_id: session_id.to_string(),
            seq: 0,
            at_ms: ix.created_at_ms,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::InteractionRequested(ix.clone())),
        });
        self.global_bus
            .publish(pb::global_event::Payload::InteractionRequested(ix.clone()));

        let ix_id = ix.id.clone();
        let outcome = tokio::select! {
            res = rx => match res {
                Ok(resolved) => Ok(resolved),
                Err(_) => Err(ServiceError::new(
                    crate::domain::ErrorCode::Cancelled,
                    "interaction",
                    "interaction cancelled",
                )),
            },
            _ = cancel.cancelled() => {
                self.waiters
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&ix_id);
                let _ = self.store.cancel_interaction(&ix_id);
                Err(ServiceError::new(
                    crate::domain::ErrorCode::Cancelled,
                    "interaction",
                    "run cancelled while awaiting interaction",
                ))
            }
        };

        // Restore session status to RUNNING only if no other pending interactions remain.
        if outcome.is_ok() {
            let still_pending = self
                .store
                .list_pending_interactions(None, Some(session_id))
                .map(|list| !list.is_empty())
                .unwrap_or(false);
            if !still_pending {
                if let Ok(updated_session) = self.store.set_session_runtime_state(
                    session_id,
                    pb::SessionStatus::Running,
                    Some(run_id),
                ) {
                    self.session_bus.publish(pb::SessionEvent {
                        session_id: session_id.to_string(),
                        seq: updated_session.last_seq,
                        at_ms: now_ms(),
                        ephemeral: false,
                        payload: Some(pb::session_event::Payload::SessionUpdated(
                            updated_session.clone(),
                        )),
                    });
                    self.global_bus
                        .publish(pb::global_event::Payload::SessionChanged(updated_session));
                }
            }
        }
        outcome
    }

    /// Resolves a pending interaction atomically via SQLite CAS.
    /// Concurrent responders receive `ErrorCode::Conflict`.
    pub fn respond(&self, req: pb::RespondInteractionRequest) -> Result<pb::Interaction> {
        self.respond_with(req, |_| {})
    }

    /// Resolves a pending interaction atomically via SQLite CAS, invoking `on_before_wake`
    /// AFTER CAS succeeds and BEFORE publishing `InteractionResolved` or waking suspended
    /// agent workers (so policy updates/grants are guaranteed visible on wake).
    pub fn respond_with(
        &self,
        req: pb::RespondInteractionRequest,
        on_before_wake: impl FnOnce(&pb::Interaction),
    ) -> Result<pb::Interaction> {
        let decision = match req.decision {
            Some(pb::respond_interaction_request::Decision::ToolApproval(d)) => {
                pb::interaction_resolution::Decision::ToolApproval(d)
            }
            Some(pb::respond_interaction_request::Decision::UserQuestion(a)) => {
                pb::interaction_resolution::Decision::UserQuestion(a)
            }
            Some(pb::respond_interaction_request::Decision::AuthChallenge(a)) => {
                pb::interaction_resolution::Decision::AuthChallenge(a)
            }
            None => {
                return Err(ServiceError::invalid(
                    "interaction response must include a decision",
                ))
            }
        };
        let resolution = pb::InteractionResolution {
            resolved_by: req.actor,
            resolved_at_ms: now_ms(),
            decision: Some(decision),
        };
        let resolved = self
            .store
            .resolve_interaction_cas(&req.interaction_id, resolution)?;

        // Run caller hook (e.g. persist & apply live policy grant) BEFORE waking workers.
        on_before_wake(&resolved);

        // Append durable InteractionItem to the session timeline
        if let Ok(item) = self.store.append_timeline_item(pb::TimelineItem {
            id: String::new(),
            session_id: resolved.session_id.clone(),
            seq: 0,
            run_id: Some(resolved.run_id.clone()),
            created_at_ms: now_ms(),
            body: Some(pb::timeline_item::Body::Interaction(pb::InteractionItem {
                interaction: Some(resolved.clone()),
            })),
        }) {
            self.session_bus.publish_item(item);
        }

        // Broadcast InteractionResolved to all channels
        self.session_bus.publish(pb::SessionEvent {
            session_id: resolved.session_id.clone(),
            seq: 0,
            at_ms: now_ms(),
            ephemeral: false,
            payload: Some(pb::session_event::Payload::InteractionResolved(
                resolved.clone(),
            )),
        });
        self.global_bus
            .publish(pb::global_event::Payload::InteractionResolved(
                resolved.clone(),
            ));

        // Wake the suspended run
        if let Some(waiter) = self
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&resolved.id)
        {
            let _ = waiter.send(resolved.clone());
        }
        Ok(resolved)
    }

    pub fn list_pending(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Vec<pb::Interaction>> {
        self.store
            .list_pending_interactions(workspace_id, session_id)
    }
}
