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
pub(in crate::tui) struct RunTracker {
    pub run_id: Option<String>,
    pub start_seq: i64,
    pub last_run: Option<pb::RunStatusChanged>,
    pub final_response: String,
    pub files_changed: Vec<String>,
    pub last_usage: Option<pb::TokenUsage>,
    pub tool_finished_count: usize,
    pub seen_tool_item_ids: std::collections::HashSet<String>,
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
    pub(in crate::tui) fn observe(&mut self, ev: &pb::SessionEvent) -> (bool, bool) {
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
            pb::session_event::Payload::ToolFinished(t) => {
                let matched = self.matches_run(&t.run_id);
                if matched && t.parent_call_id.is_none() {
                    self.tool_finished_count = self.tool_finished_count.saturating_add(1);
                }
                (matched, false)
            }
            pb::session_event::Payload::SubagentStatus(s) => (self.matches_run(&s.run_id), false),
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
                    Some(pb::timeline_item::Body::ToolExecution(_)) => {
                        if !item.id.is_empty() {
                            self.seen_tool_item_ids.insert(item.id.clone());
                        }
                        (true, false)
                    }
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
        let needs_backfill = tracker.final_response.is_empty()
            || tracker.seen_tool_item_ids.len() < tracker.tool_finished_count;
        if needs_backfill {
            let mut after_seq = Some(tracker.start_seq.max(0));
            let mut last_assistant: Option<pb::AssistantMessageItem> = None;
            loop {
                let Ok(page) = client
                    .rpc
                    .session()
                    .get_timeline(pb::GetTimelineRequest {
                        session_id: id.to_owned(),
                        before_seq: None,
                        after_seq,
                        limit: crate::session_restore::TIMELINE_PAGE_LIMIT,
                    })
                    .await
                else {
                    break;
                };
                let last_page_seq = page.items.last().map(|i| i.seq);
                for item in page.items {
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
                    match &item.body {
                        Some(pb::timeline_item::Body::ToolExecution(_)) => {
                            let unseen = item.id.is_empty()
                                || tracker.seen_tool_item_ids.insert(item.id.clone());
                            if unseen {
                                let seq = item.seq;
                                let at_ms = item.created_at_ms;
                                let _ = tx
                                    .send(Update::SessionEvent(pb::SessionEvent {
                                        session_id: id.to_owned(),
                                        seq,
                                        at_ms,
                                        ephemeral: false,
                                        payload: Some(pb::session_event::Payload::ItemAdded(item)),
                                    }))
                                    .await;
                            }
                        }
                        Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                            last_assistant = Some(a.clone());
                        }
                        _ => {}
                    }
                }
                if !page.has_more {
                    break;
                }
                match last_page_seq {
                    Some(seq) if after_seq.is_none_or(|prev| seq > prev) => after_seq = Some(seq),
                    _ => break,
                }
            }
            if tracker.final_response.is_empty() {
                if let Some(a) = last_assistant {
                    tracker.final_response = join_part_texts(&a.parts);
                    if tracker.files_changed.is_empty() {
                        tracker.files_changed = a.files_changed;
                    }
                    if tracker.last_usage.is_none() {
                        tracker.last_usage = a.usage;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_tracker_ignores_child_tool_finished_for_top_level_count() {
        let mut tracker = RunTracker {
            run_id: Some("run_1".into()),
            ..RunTracker::default()
        };
        let child_ev = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 0,
            at_ms: 1,
            ephemeral: true,
            payload: Some(pb::session_event::Payload::ToolFinished(pb::ToolFinished {
                run_id: "run_1".into(),
                call_id: "s1_c0/s1_c0".into(),
                ok: true,
                output: "ok".into(),
                elapsed_ms: 5,
                output_truncated: false,
                parent_call_id: Some("s1_c0".into()),
                summary: Some("1 lines".into()),
            })),
        };
        let (forward, terminal) = tracker.observe(&child_ev);
        assert!(forward);
        assert!(!terminal);
        assert_eq!(tracker.tool_finished_count, 0);

        let parent_ev = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 0,
            at_ms: 2,
            ephemeral: true,
            payload: Some(pb::session_event::Payload::ToolFinished(pb::ToolFinished {
                run_id: "run_1".into(),
                call_id: "s1_c0".into(),
                ok: true,
                output: "summary".into(),
                elapsed_ms: 50,
                output_truncated: false,
                parent_call_id: None,
                summary: Some("explore · 1 tool · 50ms".into()),
            })),
        };
        let (forward, terminal) = tracker.observe(&parent_ev);
        assert!(forward);
        assert!(!terminal);
        assert_eq!(tracker.tool_finished_count, 1);
    }
}
