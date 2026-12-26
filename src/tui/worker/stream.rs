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
    pub last_seen_seq: i64,
    pub saw_gap: bool,
    pub last_run: Option<pb::RunStatusChanged>,
    pub final_response: String,
    pub files_changed: Vec<String>,
    pub last_usage: Option<pb::TokenUsage>,
    pub tool_finished_count: usize,
    pub seen_tool_item_ids: std::collections::HashSet<String>,
    pub seen_assistant_item_ids: std::collections::HashSet<String>,
}

#[derive(Default)]
struct BackfillAccumulator {
    last_assistant_text: Option<String>,
    last_files_changed: Vec<String>,
    last_usage: Option<pb::TokenUsage>,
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
                if item.seq > self.last_seen_seq {
                    self.last_seen_seq = item.seq;
                }
                match item.body.as_ref() {
                    Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                        if !item.id.is_empty() {
                            self.seen_assistant_item_ids.insert(item.id.clone());
                        }
                        let text = join_part_texts(&a.parts);
                        let has_model = a.model.as_deref().is_some_and(|m| !m.is_empty());
                        if !text.is_empty() {
                            self.final_response = text.clone();
                        }
                        if !a.files_changed.is_empty() {
                            self.files_changed = a.files_changed.clone();
                        }
                        if a.usage.is_some() {
                            self.last_usage = a.usage;
                        }
                        (!text.is_empty() || has_model, false)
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
            pb::session_event::Payload::GapNotice(_) => {
                self.saw_gap = true;
                (false, false)
            }
            pb::session_event::Payload::SessionUpdated(_) => (false, false),
        }
    }

    pub(super) fn needs_backfill(&self, session_last_seq: i64) -> bool {
        let cursor_seq = self.last_seen_seq.max(self.start_seq);
        self.final_response.is_empty()
            || self.saw_gap
            || (session_last_seq > 0 && session_last_seq > cursor_seq)
            || self.seen_tool_item_ids.len() < self.tool_finished_count
    }

    fn collect_backfill_page(
        &mut self,
        session_id: &str,
        items: Vec<pb::TimelineItem>,
        acc: &mut BackfillAccumulator,
    ) -> Vec<pb::SessionEvent> {
        let mut to_forward = Vec::new();
        for item in items {
            if item.seq > 0 && item.seq <= self.start_seq {
                continue;
            }
            if item
                .run_id
                .as_deref()
                .is_some_and(|rid| !self.matches_run(rid))
            {
                continue;
            }
            let seq = item.seq;
            let at_ms = item.created_at_ms;
            match &item.body {
                Some(pb::timeline_item::Body::ToolExecution(_)) => {
                    let unseen =
                        item.id.is_empty() || self.seen_tool_item_ids.insert(item.id.clone());
                    if unseen {
                        to_forward.push(pb::SessionEvent {
                            session_id: session_id.to_owned(),
                            seq,
                            at_ms,
                            ephemeral: false,
                            payload: Some(pb::session_event::Payload::ItemAdded(item)),
                        });
                    }
                }
                Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                    let text = join_part_texts(&a.parts);
                    let has_model = a.model.as_deref().is_some_and(|m| !m.is_empty());
                    if !text.is_empty() {
                        acc.last_assistant_text = Some(text.clone());
                    }
                    if !a.files_changed.is_empty() {
                        acc.last_files_changed = a.files_changed.clone();
                    }
                    if a.usage.is_some() {
                        acc.last_usage = a.usage;
                    }
                    let unseen = if !item.id.is_empty() {
                        self.seen_assistant_item_ids.insert(item.id.clone())
                    } else {
                        seq > self.last_seen_seq
                    };
                    if unseen && (!text.is_empty() || has_model) {
                        to_forward.push(pb::SessionEvent {
                            session_id: session_id.to_owned(),
                            seq,
                            at_ms,
                            ephemeral: false,
                            payload: Some(pb::session_event::Payload::ItemAdded(item)),
                        });
                    }
                }
                _ => {}
            }
            if seq > self.last_seen_seq {
                self.last_seen_seq = seq;
            }
        }
        to_forward
    }

    fn apply_backfill(&mut self, acc: BackfillAccumulator) {
        if let Some(text) = acc.last_assistant_text {
            self.final_response = text;
        }
        if !acc.last_files_changed.is_empty() {
            self.files_changed = acc.last_files_changed;
        }
        if acc.last_usage.is_some() {
            self.last_usage = acc.last_usage;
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
        if tracker.needs_backfill(session.last_seq) {
            let mut after_seq = Some(tracker.start_seq.max(0));
            let mut acc = BackfillAccumulator::default();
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
                for ev in tracker.collect_backfill_page(id, page.items, &mut acc) {
                    let _ = tx.send(Update::SessionEvent(ev)).await;
                }
                if !page.has_more {
                    break;
                }
                match last_page_seq {
                    Some(seq) if after_seq.is_none_or(|prev| seq > prev) => after_seq = Some(seq),
                    _ => break,
                }
            }
            tracker.apply_backfill(acc);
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

    #[test]
    fn run_tracker_backfills_missed_final_message_and_trailing_metadata_after_intermediate_prose() {
        let mut tracker = RunTracker {
            run_id: Some("run_1".into()),
            start_seq: 1,
            ..RunTracker::default()
        };

        // Step 1 intermediate prose observed live on the stream.
        let step1_msg = pb::TimelineItem {
            id: "ti_2".into(),
            session_id: "ses_1".into(),
            seq: 2,
            run_id: Some("run_1".into()),
            created_at_ms: 10,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("Checking a.txt.".into())),
                    }],
                    ..Default::default()
                },
            )),
        };
        assert_eq!(
            tracker.observe(&pb::SessionEvent {
                session_id: "ses_1".into(),
                seq: 2,
                at_ms: 10,
                ephemeral: false,
                payload: Some(pb::session_event::Payload::ItemAdded(step1_msg.clone())),
            }),
            (true, false)
        );
        assert_eq!(tracker.final_response, "Checking a.txt.");
        assert_eq!(tracker.last_seen_seq, 2);

        // Stream disconnected before seq 3..=5 arrived; session.last_seq is now 5.
        assert!(tracker.needs_backfill(5));
        assert!(!tracker.needs_backfill(2));

        let step2_final = pb::TimelineItem {
            id: "ti_4".into(),
            session_id: "ses_1".into(),
            seq: 4,
            run_id: Some("run_1".into()),
            created_at_ms: 20,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text("Checked a.txt.".into())),
                    }],
                    ..Default::default()
                },
            )),
        };
        let trailing_meta = pb::TimelineItem {
            id: "ti_5".into(),
            session_id: "ses_1".into(),
            seq: 5,
            run_id: Some("run_1".into()),
            created_at_ms: 21,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![],
                    model: Some("gemini-pro".into()),
                    files_changed: vec!["a.txt".into()],
                    ..Default::default()
                },
            )),
        };

        let mut acc = BackfillAccumulator::default();
        let forwarded = tracker.collect_backfill_page(
            "ses_1",
            vec![step1_msg, step2_final, trailing_meta],
            &mut acc,
        );
        tracker.apply_backfill(acc);

        // Already-seen step 1 prose must not be re-forwarded; missed final + metadata model are.
        assert_eq!(forwarded.len(), 2);
        assert_eq!(forwarded[0].seq, 4);
        assert_eq!(forwarded[1].seq, 5);
        // Final response must be updated to step 2 text and NOT wiped by trailing empty parts.
        assert_eq!(tracker.final_response, "Checked a.txt.");
        assert_eq!(tracker.files_changed, vec!["a.txt"]);
        assert!(!tracker.needs_backfill(5));
    }

    #[test]
    fn run_tracker_marks_gap_notice_for_backfill_even_when_last_seq_matches() {
        let mut tracker = RunTracker {
            run_id: Some("run_1".into()),
            start_seq: 1,
            ..RunTracker::default()
        };
        let gap = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 2,
            at_ms: 15,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::GapNotice(pb::GapNotice {
                evicted_through_seq: 2,
                reason: "lagged".into(),
            })),
        };
        assert_eq!(tracker.observe(&gap), (false, false));
        assert!(tracker.saw_gap);
        assert!(tracker.needs_backfill(2));
    }
}
