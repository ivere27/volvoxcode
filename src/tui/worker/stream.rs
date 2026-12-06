//! Session & global event stream tracking and reconnect backoff for the TUI worker.
use crate::{
    cli::Client,
    domain::*,
    rpc::{
        client::{GlobalEventStream, SessionEventStream},
        pb,
    },
};
use tokio::{sync::mpsc, time::Duration};

use super::{TurnFinished, Update};

/// Exponential reconnect backoff if `SubscribeSession` disconnects while a turn is active.
pub(super) const STREAM_RECONNECT_MIN: Duration = Duration::from_millis(50);
pub(super) const STREAM_RECONNECT_MAX: Duration = Duration::from_secs(2);

pub(super) fn next_reconnect_delay(current: Duration) -> Duration {
    (current * 2).min(STREAM_RECONNECT_MAX)
}

#[derive(Default)]
pub(super) struct RunTracker {
    pub run_id: Option<String>,
    pub start_seq: i64,
    pub last_run: Option<pb::RunStatusChanged>,
    pub final_response: String,
    pub files_changed: Vec<String>,
    pub last_usage: Option<pb::TokenUsage>,
}

impl RunTracker {
    pub(super) fn matches_run(&self, run_id: &str) -> bool {
        match self.run_id.as_deref() {
            Some(expected) if !expected.is_empty() && !run_id.is_empty() => run_id == expected,
            _ => true,
        }
    }

    /// Inspects a typed `pb::SessionEvent` from `SubscribeSession`, updates
    /// terminal-turn tracking, and returns `(should_forward_to_tui, is_terminal_run)`.
    pub(super) fn observe(&mut self, ev: &pb::SessionEvent) -> (bool, bool) {
        let Some(payload) = ev.payload.as_ref() else {
            return (false, false);
        };
        match payload {
            pb::session_event::Payload::TextDelta(d) => (self.matches_run(&d.run_id), false),
            pb::session_event::Payload::ThoughtDelta(d) => (self.matches_run(&d.run_id), false),
            pb::session_event::Payload::ThoughtRedacted(d) => (self.matches_run(&d.run_id), false),
            pb::session_event::Payload::StageUpdate(s) => (self.matches_run(&s.run_id), false),
            pb::session_event::Payload::ToolStarted(t) => (self.matches_run(&t.run_id), false),
            pb::session_event::Payload::ToolOutputDelta(d) => (self.matches_run(&d.run_id), false),
            pb::session_event::Payload::ToolFinished(t) => (self.matches_run(&t.run_id), false),
            pb::session_event::Payload::SubagentProgress(p) => (self.matches_run(&p.run_id), false),
            pb::session_event::Payload::InteractionRequested(_)
            | pb::session_event::Payload::InteractionResolved(_) => (true, false),
            pb::session_event::Payload::ItemAdded(item) => {
                if item.seq > 0 && item.seq <= self.start_seq {
                    return (false, false);
                }
                if item
                    .run_id
                    .as_deref()
                    .is_some_and(|rid| !self.matches_run(rid))
                {
                    return (false, false);
                }
                match item.body.as_ref() {
                    Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                        let text = join_part_texts(&a.parts);
                        if !text.is_empty() {
                            self.final_response = text.clone();
                        }
                        if !a.files_changed.is_empty() {
                            self.files_changed = a.files_changed.clone();
                        }
                        if a.usage.is_some() {
                            self.last_usage = a.usage;
                        }
                        (!text.is_empty(), false)
                    }
                    Some(pb::timeline_item::Body::UserMessage(_))
                    | Some(pb::timeline_item::Body::SystemNotice(_)) => (true, false),
                    _ => (false, false),
                }
            }
            pb::session_event::Payload::RunChanged(r) => {
                if !self.matches_run(&r.run_id) {
                    return (false, false);
                }
                let terminal = is_terminal_run_state(r.state);
                let has_usage = r.usage.is_some();
                if let Some(u) = r.usage {
                    self.last_usage = Some(u);
                }
                self.last_run = Some(r.clone());
                (has_usage, terminal)
            }
            pb::session_event::Payload::SessionUpdated(_)
            | pb::session_event::Payload::GapNotice(_) => (false, false),
        }
    }
}

pub(super) fn is_terminal_run_state(state: i32) -> bool {
    matches!(
        pb::RunState::try_from(state),
        Ok(pb::RunState::Completed)
            | Ok(pb::RunState::MaxSteps)
            | Ok(pb::RunState::Cancelled)
            | Ok(pb::RunState::Failed)
            | Ok(pb::RunState::Interrupted)
    )
}

pub(in crate::tui) fn join_part_texts(parts: &[pb::ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p.kind.as_ref() {
            Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) async fn open_agent_stream(
    client: &Client,
    id: &str,
    after: i64,
    run_id: Option<&str>,
) -> Result<SessionEventStream> {
    client
        .rpc
        .subscribe_session(pb::SubscribeSessionRequest {
            session_id: id.to_owned(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(after)),
            include_ephemeral: true,
            run_id: run_id.map(str::to_owned),
        })
        .await
}

pub(super) async fn open_global_stream(
    client: &Client,
    after_global_seq: i64,
) -> Result<GlobalEventStream> {
    client
        .rpc
        .subscribe_global(pb::SubscribeGlobalRequest {
            workspace_ids: Vec::new(),
            after_global_seq: (after_global_seq > 0).then_some(after_global_seq),
        })
        .await
}

pub(super) async fn finish_if_terminal(
    client: &Client,
    id: &str,
    tracker: &mut RunTracker,
    tx: &mpsc::Sender<Update>,
) -> Result<bool> {
    let session = client.agent_async(id).await?;
    let run_terminal = tracker
        .last_run
        .as_ref()
        .is_some_and(|r| is_terminal_run_state(r.state));
    if run_terminal
        || (session.status != pb::SessionStatus::Running as i32
            && session.status != pb::SessionStatus::WaitingInteraction as i32)
    {
        if tracker.final_response.is_empty() {
            if let Ok(page) = client
                .rpc
                .session()
                .get_timeline(pb::GetTimelineRequest {
                    session_id: id.to_owned(),
                    before_seq: None,
                    after_seq: (tracker.start_seq > 0).then_some(tracker.start_seq),
                    limit: 20,
                })
                .await
            {
                for item in page.items.into_iter().rev() {
                    if item.seq > 0 && item.seq <= tracker.start_seq {
                        continue;
                    }
                    if item
                        .run_id
                        .as_deref()
                        .is_some_and(|rid| !tracker.matches_run(rid))
                    {
                        continue;
                    }
                    if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                        tracker.final_response = join_part_texts(&a.parts);
                        if tracker.files_changed.is_empty() {
                            tracker.files_changed = a.files_changed;
                        }
                        if tracker.last_usage.is_none() {
                            tracker.last_usage = a.usage;
                        }
                        break;
                    }
                }
            }
        }
        let state = match tracker.last_run.as_ref() {
            Some(r) => crate::core::model::run_state_str(r.state).to_string(),
            None if session.status == pb::SessionStatus::Error as i32 => "failed".to_string(),
            None => "completed".to_string(),
        };
        let error = tracker
            .last_run
            .as_ref()
            .and_then(|r| r.error.as_ref())
            .map(|e| e.message.clone());
        let finished = TurnFinished {
            id: session.id.clone(),
            conversation_id: session.id,
            state,
            temporary: Some(session.temporary),
            final_response: std::mem::take(&mut tracker.final_response),
            files_changed: std::mem::take(&mut tracker.files_changed),
            error,
        };
        let _ = tx.send(Update::Finished(finished)).await;
        return Ok(true);
    }
    Ok(false)
}
