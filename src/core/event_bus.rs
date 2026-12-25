//! Dual-pipeline EventBus: durable SQLite backfill + 2 MiB RAM ringbuffer for ephemeral streams.
use crate::{
    domain::{now_ms, Result},
    rpc::pb,
    store::Store,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicI64, Ordering},
        Mutex,
    },
};
use tokio::sync::{broadcast, mpsc};

const RING_MAX_BYTES: usize = 2 * 1024 * 1024;
const BROADCAST_CAP: usize = 1024;
const GLOBAL_RING_CAP: usize = 512;

struct RingEntry {
    event: pb::SessionEvent,
    bytes: usize,
}

struct SessionChannel {
    ring: VecDeque<RingEntry>,
    ring_bytes: usize,
    tx: broadcast::Sender<pb::SessionEvent>,
}

impl SessionChannel {
    fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            ring: VecDeque::new(),
            ring_bytes: 0,
            tx,
        }
    }

    fn push(&mut self, event: pb::SessionEvent) {
        let bytes = prost::Message::encoded_len(&event);
        if event.ephemeral {
            self.ring.push_back(RingEntry {
                event: event.clone(),
                bytes,
            });
            self.ring_bytes += bytes;
            while self.ring_bytes > RING_MAX_BYTES && self.ring.len() > 1 {
                if let Some(evicted) = self.ring.pop_front() {
                    self.ring_bytes = self.ring_bytes.saturating_sub(evicted.bytes);
                }
            }
        }
        let _ = self.tx.send(event);
    }
}

/// Manages per-session live streams and durable backfill.
pub struct SessionEventBus {
    store: Store,
    channels: Mutex<HashMap<String, SessionChannel>>,
}

impl SessionEventBus {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            channels: Mutex::new(HashMap::new()),
        }
    }

    /// Broadcasts an event (durable or ephemeral) to all subscribers of `event.session_id`.
    pub fn publish(&self, event: pb::SessionEvent) {
        let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        let ch = map
            .entry(event.session_id.clone())
            .or_insert_with(SessionChannel::new);
        ch.push(event);
    }

    /// Clears buffered ephemeral events for a session (called at run boundaries so a new
    /// turn never replays a prior turn's transient deltas or stage updates).
    pub fn clear_ephemeral(&self, session_id: &str) {
        if let Some(ch) = self
            .channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(session_id)
        {
            ch.ring.clear();
            ch.ring_bytes = 0;
        }
    }

    /// Removes the in-memory ringbuffer and broadcast channel for a deleted session.
    pub fn remove_session(&self, session_id: &str) {
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    /// Publishes a durable TimelineItem that was already committed to SQLite.
    pub fn publish_item(&self, item: pb::TimelineItem) {
        self.publish(pb::SessionEvent {
            session_id: item.session_id.clone(),
            seq: item.seq,
            at_ms: item.created_at_ms,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::ItemAdded(item)),
        });
    }

    /// Subscribes to a session's event stream:
    /// - `StartFrom::AfterSeq(seq)`: backfills committed durable items with `item.seq > seq`,
    ///   then buffered ephemeral events for the active run (if `include_ephemeral`), then live events.
    /// - `StartFrom::LiveOnly(_)` or `None`: tails only newly arriving live events (skips durable
    ///   backfill and buffered ephemeral replay; pending interactions are still replayed).
    /// - When `req.run_id` is set, filters delivered events to that Run plus session-level notices.
    pub fn subscribe(
        &self,
        req: pb::SubscribeSessionRequest,
    ) -> Result<mpsc::Receiver<Result<pb::SessionEvent>>> {
        // Verify session exists.
        let _session = self.store.get_session(&req.session_id)?;
        let (backfill_after_seq, replay_ephemeral) = match req.start_from {
            Some(pb::subscribe_session_request::StartFrom::AfterSeq(seq)) => {
                (Some(seq.max(0)), req.include_ephemeral)
            }
            Some(pb::subscribe_session_request::StartFrom::LiveOnly(_)) | None => (None, false),
        };
        let run_filter = req
            .run_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let (mut live_rx, buffered_ephemeral, pending_interactions) = {
            let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
            let ch = map
                .entry(req.session_id.clone())
                .or_insert_with(SessionChannel::new);
            let rx = ch.tx.subscribe();
            let buffered = if replay_ephemeral {
                ch.ring.iter().map(|e| e.event.clone()).collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            drop(map);
            let pending = self
                .store
                .list_pending_interactions(None, Some(&req.session_id))
                .unwrap_or_default();
            (rx, buffered, pending)
        };

        let store = self.store.clone();
        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut last_sent_durable_seq = backfill_after_seq.unwrap_or(0);
            if let Some(mut cursor) = backfill_after_seq {
                loop {
                    let page = match store.get_timeline(&pb::GetTimelineRequest {
                        session_id: req.session_id.clone(),
                        before_seq: None,
                        after_seq: Some(cursor),
                        limit: 200,
                    }) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            return;
                        }
                    };
                    if page.items.is_empty() {
                        break;
                    }
                    for item in page.items {
                        cursor = item.seq;
                        last_sent_durable_seq = item.seq;
                        let ev = pb::SessionEvent {
                            session_id: item.session_id.clone(),
                            seq: item.seq,
                            at_ms: item.created_at_ms,
                            ephemeral: false,
                            payload: Some(pb::session_event::Payload::ItemAdded(item)),
                        };
                        if !session_event_matches_run(&ev, run_filter.as_deref()) {
                            continue;
                        }
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    if !page.has_more {
                        break;
                    }
                }
            }
            for ev in buffered_ephemeral {
                if !session_event_matches_run(&ev, run_filter.as_deref()) {
                    continue;
                }
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            // Replay any currently pending interactions so reconnecting clients immediately see buttons/modals.
            for ix in pending_interactions {
                let ev = pb::SessionEvent {
                    session_id: req.session_id.clone(),
                    seq: 0,
                    at_ms: ix.created_at_ms,
                    ephemeral: false,
                    payload: Some(pb::session_event::Payload::InteractionRequested(ix)),
                };
                if !session_event_matches_run(&ev, run_filter.as_deref()) {
                    continue;
                }
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }

            // Close the fast-completion race window for run-scoped subscribers: if the
            // targeted run already reached a terminal state before (or right around) attach,
            // drain any final durable items committed before `finish_run` and emit the
            // persisted terminal `RunStatusChanged` (including `finish_reason` and `error`).
            let mut sent_terminal_run_id: Option<String> = None;
            if backfill_after_seq.is_some() {
                if let Some(expected_run_id) = run_filter.as_deref() {
                    if let Ok(Some(run_status)) =
                        store.get_session_run_status(&req.session_id, expected_run_id)
                    {
                        if is_terminal_run_state(run_status.state) {
                            let mut cursor = last_sent_durable_seq;
                            loop {
                                let Ok(page) = store.get_timeline(&pb::GetTimelineRequest {
                                    session_id: req.session_id.clone(),
                                    before_seq: None,
                                    after_seq: Some(cursor),
                                    limit: 200,
                                }) else {
                                    break;
                                };
                                if page.items.is_empty() {
                                    break;
                                }
                                for item in page.items {
                                    cursor = item.seq;
                                    last_sent_durable_seq = item.seq;
                                    let ev = pb::SessionEvent {
                                        session_id: item.session_id.clone(),
                                        seq: item.seq,
                                        at_ms: item.created_at_ms,
                                        ephemeral: false,
                                        payload: Some(pb::session_event::Payload::ItemAdded(item)),
                                    };
                                    if !session_event_matches_run(&ev, run_filter.as_deref()) {
                                        continue;
                                    }
                                    if tx.send(Ok(ev)).await.is_err() {
                                        return;
                                    }
                                }
                                if !page.has_more {
                                    break;
                                }
                            }
                            let terminal_ev = pb::SessionEvent {
                                session_id: req.session_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: false,
                                payload: Some(pb::session_event::Payload::RunChanged(run_status)),
                            };
                            if tx.send(Ok(terminal_ev)).await.is_err() {
                                return;
                            }
                            sent_terminal_run_id = Some(expected_run_id.to_owned());
                        }
                    }
                }
            }

            loop {
                match live_rx.recv().await {
                    Ok(ev) => {
                        if ev.ephemeral && !req.include_ephemeral {
                            continue;
                        }
                        if let Some(pb::session_event::Payload::RunChanged(ref r)) = ev.payload {
                            if sent_terminal_run_id.as_deref() == Some(r.run_id.as_str())
                                && is_terminal_run_state(r.state)
                            {
                                continue;
                            }
                        }
                        let is_durable_item =
                            matches!(ev.payload, Some(pb::session_event::Payload::ItemAdded(_)));
                        if is_durable_item && ev.seq > 0 {
                            if ev.seq <= last_sent_durable_seq {
                                continue;
                            }
                            last_sent_durable_seq = ev.seq;
                        }
                        if !session_event_matches_run(&ev, run_filter.as_deref()) {
                            continue;
                        }
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let notice = pb::SessionEvent {
                            session_id: req.session_id.clone(),
                            seq: last_sent_durable_seq,
                            at_ms: now_ms(),
                            ephemeral: false,
                            payload: Some(pb::session_event::Payload::GapNotice(pb::GapNotice {
                                evicted_through_seq: last_sent_durable_seq,
                                reason: format!("subscriber lagged by {skipped} events"),
                            })),
                        };
                        if tx.send(Ok(notice)).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        Ok(rx)
    }
}

fn is_terminal_run_state(state: i32) -> bool {
    matches!(
        pb::RunState::try_from(state),
        Ok(pb::RunState::Completed)
            | Ok(pb::RunState::MaxSteps)
            | Ok(pb::RunState::Cancelled)
            | Ok(pb::RunState::Failed)
            | Ok(pb::RunState::Interrupted)
    )
}

/// Exhaustive run-ID filter for `SubscribeSessionRequest.run_id`.
/// Keeps session-level control events (`SessionUpdated`, `GapNotice`) and session-scoped
/// interactions while isolating run-scoped deltas, status transitions, and timeline items.
fn session_event_matches_run(ev: &pb::SessionEvent, expected_run_id: Option<&str>) -> bool {
    let Some(expected) = expected_run_id else {
        return true;
    };
    match ev.payload.as_ref() {
        Some(pb::session_event::Payload::ItemAdded(item)) => {
            item.run_id.as_deref() == Some(expected)
        }
        Some(pb::session_event::Payload::RunChanged(r)) => r.run_id == expected,
        Some(pb::session_event::Payload::TextDelta(d)) => d.run_id == expected,
        Some(pb::session_event::Payload::ThoughtDelta(d)) => d.run_id == expected,
        Some(pb::session_event::Payload::ThoughtRedacted(d)) => d.run_id == expected,
        Some(pb::session_event::Payload::ToolStarted(t)) => t.run_id == expected,
        Some(pb::session_event::Payload::ToolOutputDelta(t)) => t.run_id == expected,
        Some(pb::session_event::Payload::ToolFinished(t)) => t.run_id == expected,
        Some(pb::session_event::Payload::SubagentStatus(s)) => s.run_id == expected,
        Some(pb::session_event::Payload::StageUpdate(s)) => s.run_id == expected,
        Some(pb::session_event::Payload::InteractionRequested(ix))
        | Some(pb::session_event::Payload::InteractionResolved(ix)) => {
            ix.run_id.is_empty() || ix.run_id == expected
        }
        Some(pb::session_event::Payload::SessionUpdated(_))
        | Some(pb::session_event::Payload::GapNotice(_)) => true,
        None => false,
    }
}

/// Cross-workspace event bus for sidebar sync, push notifications, and global badges.
pub struct GlobalEventBus {
    seq: AtomicI64,
    ring: Mutex<VecDeque<pb::GlobalEvent>>,
    tx: broadcast::Sender<pb::GlobalEvent>,
}

impl Default for GlobalEventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalEventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAP);
        Self {
            seq: AtomicI64::new(0),
            ring: Mutex::new(VecDeque::with_capacity(GLOBAL_RING_CAP)),
            tx,
        }
    }

    pub fn publish(&self, payload: pb::global_event::Payload) -> pb::GlobalEvent {
        let global_seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let event = pb::GlobalEvent {
            global_seq,
            at_ms: now_ms(),
            payload: Some(payload),
        };
        {
            let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            ring.push_back(event.clone());
            while ring.len() > GLOBAL_RING_CAP {
                ring.pop_front();
            }
        }
        let _ = self.tx.send(event.clone());
        event
    }

    pub fn subscribe(
        &self,
        req: pb::SubscribeGlobalRequest,
        allowed_workspaces: Option<HashSet<String>>,
    ) -> mpsc::Receiver<Result<pb::GlobalEvent>> {
        let filter_ws: Option<HashSet<String>> = if req.workspace_ids.is_empty() {
            allowed_workspaces
        } else {
            let requested: HashSet<String> = req.workspace_ids.into_iter().collect();
            Some(match allowed_workspaces {
                Some(allowed) => requested.intersection(&allowed).cloned().collect(),
                None => requested,
            })
        };

        let mut live_rx = self.tx.subscribe();
        let (gap_evicted_through, backfill): (Option<i64>, Vec<pb::GlobalEvent>) =
            if let Some(after) = req.after_global_seq {
                let after = after.max(0);
                let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
                let gap = ring
                    .front()
                    .filter(|first| first.global_seq > after + 1)
                    .map(|first| first.global_seq - 1);
                let items = ring
                    .iter()
                    .filter(|e| e.global_seq > after)
                    .cloned()
                    .collect();
                (gap, items)
            } else {
                (None, Vec::new())
            };

        let (tx, rx) = mpsc::channel(256);
        tokio::spawn(async move {
            let mut last_seq = req.after_global_seq.unwrap_or(0).max(0);
            if let Some(evicted_through) = gap_evicted_through {
                let notice = pb::GlobalEvent {
                    global_seq: evicted_through,
                    at_ms: now_ms(),
                    payload: Some(pb::global_event::Payload::GapNotice(pb::GapNotice {
                        evicted_through_seq: evicted_through,
                        reason: "global event ringbuffer evicted older events".into(),
                    })),
                };
                if tx.send(Ok(notice)).await.is_err() {
                    return;
                }
            }
            for ev in backfill {
                if !event_matches_workspaces(&ev, filter_ws.as_ref()) {
                    continue;
                }
                last_seq = ev.global_seq;
                if tx.send(Ok(ev)).await.is_err() {
                    return;
                }
            }
            loop {
                match live_rx.recv().await {
                    Ok(ev) => {
                        if ev.global_seq <= last_seq {
                            continue;
                        }
                        if !event_matches_workspaces(&ev, filter_ws.as_ref()) {
                            continue;
                        }
                        last_seq = ev.global_seq;
                        if tx.send(Ok(ev)).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        let notice = pb::GlobalEvent {
                            global_seq: last_seq,
                            at_ms: now_ms(),
                            payload: Some(pb::global_event::Payload::GapNotice(pb::GapNotice {
                                evicted_through_seq: last_seq,
                                reason: format!("global subscriber lagged by {skipped} events"),
                            })),
                        };
                        if tx.send(Ok(notice)).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
        rx
    }
}

fn event_matches_workspaces(ev: &pb::GlobalEvent, filter: Option<&HashSet<String>>) -> bool {
    let Some(allowed) = filter else {
        return true;
    };
    let ws_id = match ev.payload.as_ref() {
        Some(pb::global_event::Payload::WorkspaceChanged(w)) => Some(w.id.as_str()),
        Some(pb::global_event::Payload::SessionChanged(s)) => Some(s.workspace_id.as_str()),
        Some(pb::global_event::Payload::InteractionRequested(i)) => Some(i.workspace_id.as_str()),
        Some(pb::global_event::Payload::InteractionResolved(i)) => Some(i.workspace_id.as_str()),
        Some(pb::global_event::Payload::SessionActivity(a)) => Some(a.workspace_id.as_str()),
        Some(pb::global_event::Payload::AccountAttention(_))
        | Some(pb::global_event::Payload::GapNotice(_))
        | None => None,
    };
    match ws_id {
        Some(id) => allowed.contains(id),
        None => true,
    }
}
