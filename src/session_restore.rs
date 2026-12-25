//! Timeline-native session restoration for `/resume` and `vxc --resume`.
//!
//! Reconstructs structured turns, thoughts, tool executions (including cancelled and
//! retention-pruned items), steered follow-ups, and run errors directly from `pb::Session`
//! and `pb::TimelineItem` without lossy legacy `AgentRecord` adapters.
use crate::{
    agent::sandbox::ExecutionPolicy,
    core::model::session_status_str,
    domain::{StepThought, TokenUsage},
    rpc::{codec, pb},
};
use serde_json::{json, Value};
use std::path::PathBuf;

/// Page size used when paginating `SessionService.GetTimeline`.
pub const TIMELINE_PAGE_LIMIT: u32 = 500;
/// Upper bound on restored timeline items so pathological sessions stay bounded.
pub const MAX_RESTORED_TIMELINE_ITEMS: usize = 5_000;

/// Fully reconstructed session snapshot hydrated from `GetSession` + paginated `GetTimeline`.
#[derive(Debug, Clone)]
pub struct RestoredSession {
    pub session: pb::Session,
    pub workspace: PathBuf,
    pub account_id: String,
    /// Highest durable `TimelineItem.seq` present in the loaded timeline snapshot.
    pub last_seq: i64,
    /// True when the session exceeded `MAX_RESTORED_TIMELINE_ITEMS` and oldest items were omitted.
    pub truncated: bool,
    pub turns: Vec<RestoredTurn>,
}

impl RestoredSession {
    pub fn id(&self) -> &str {
        &self.session.id
    }

    pub fn is_temporary(&self) -> bool {
        self.session.temporary
    }

    pub fn chat_only(&self) -> bool {
        self.session.profile_id == "chat"
    }

    pub fn is_active(&self) -> bool {
        matches!(
            pb::SessionStatus::try_from(self.session.status),
            Ok(pb::SessionStatus::Running) | Ok(pb::SessionStatus::WaitingInteraction)
        ) || self.turns.last().is_some_and(RestoredTurn::is_active)
    }

    pub fn status_label(&self) -> &str {
        match pb::SessionStatus::try_from(self.session.status)
            .unwrap_or(pb::SessionStatus::Unspecified)
        {
            pb::SessionStatus::Running => "running",
            pb::SessionStatus::WaitingInteraction => "waiting_interaction",
            pb::SessionStatus::Error => "error",
            pb::SessionStatus::Archived => "archived",
            pb::SessionStatus::Idle | pb::SessionStatus::Unspecified => self
                .turns
                .last()
                .map(|t| t.state.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| session_status_str(self.session.status)),
        }
    }

    pub fn effective_model(&self) -> Option<String> {
        self.turns
            .iter()
            .rev()
            .find_map(|t| t.model.clone().filter(|m| !m.is_empty()))
            .or_else(|| {
                self.session
                    .model
                    .as_ref()
                    .and_then(|m| m.model.clone())
                    .filter(|m| !m.is_empty())
            })
    }

    pub fn effective_thinking(&self) -> Option<String> {
        self.session
            .model
            .as_ref()
            .and_then(|m| m.thinking.clone())
            .filter(|t| !t.is_empty())
    }

    pub fn effective_policy(&self) -> Option<ExecutionPolicy> {
        self.session
            .policy_override
            .as_ref()
            .map(ExecutionPolicy::from_proto)
    }
}

#[derive(Debug, Clone)]
pub struct RestoredTurn {
    pub run_id: Option<String>,
    /// `"completed" | "running" | "failed" | "cancelled" | "max_steps" | "interrupted"`
    pub state: String,
    pub prompt: String,
    pub steered_prompts: Vec<String>,
    pub activities: Vec<RestoredActivity>,
    pub final_response: String,
    pub files_changed: Vec<String>,
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
    pub error: Option<String>,
    pub created_at_ms: i64,
}

impl RestoredTurn {
    pub fn is_active(&self) -> bool {
        matches!(self.state.as_str(), "running" | "queued")
    }

    fn new(run_id: Option<String>, prompt: String, created_at_ms: i64) -> Self {
        Self {
            run_id,
            state: String::new(),
            prompt,
            steered_prompts: Vec::new(),
            activities: Vec::new(),
            final_response: String::new(),
            files_changed: Vec::new(),
            model: None,
            usage: None,
            error: None,
            created_at_ms,
        }
    }

    fn has_cancelled_tools(&self) -> bool {
        self.activities.iter().any(|a| {
            matches!(
                a,
                RestoredActivity::Tool {
                    cancelled: true,
                    ..
                }
            )
        })
    }
}

#[derive(Debug, Clone)]
pub struct RestoredSubagentTrace {
    pub subagent_id: String,
    pub mode: String,
    pub label: String,
    pub resolved_model: String,
    pub fallback_reason: Option<String>,
    pub steps_used: u32,
    pub max_steps: u32,
    pub final_status: String,
    pub usage: Option<TokenUsage>,
    pub files_changed: Vec<String>,
    pub children: Vec<RestoredActivity>,
}

#[derive(Debug, Clone)]
pub enum RestoredActivity {
    Thought {
        step: usize,
        thought: StepThought,
        thinking_ms: u64,
    },
    /// Intermediate assistant prose emitted before subsequent thoughts, tools, or a final reply.
    Message { text: String },
    Tool {
        timeline_item_id: String,
        call_id: String,
        step: usize,
        index: usize,
        tool: String,
        args: Value,
        ok: bool,
        cancelled: bool,
        output: String,
        elapsed_ms: u64,
        pruned: bool,
        summary: Option<String>,
        subagent: Option<Box<RestoredSubagentTrace>>,
    },
}

/// Reconstructs a `RestoredSubagentTrace` from a `pb::SubagentTrace`, interleaving
/// thoughts and child tool executions in chronological `(step, is_tool, call_index)` order.
pub fn reconstruct_subagent_trace(
    trace: pb::SubagentTrace,
    parent_timeline_item_id: &str,
) -> RestoredSubagentTrace {
    let mut keyed: Vec<((usize, u8, usize), RestoredActivity)> =
        Vec::with_capacity(trace.thoughts.len() + trace.children.len());

    for t in trace.thoughts {
        let step = t.step.max(1) as usize;
        let thinking_ms = t.timing.map_or(0, |tm| tm.thinking_ms);
        if let Some(pb_thought) = t.thought {
            if let Ok(thought) = codec::step_thought_from(pb_thought) {
                keyed.push((
                    (step, 0, 0),
                    RestoredActivity::Thought {
                        step,
                        thought,
                        thinking_ms,
                    },
                ));
            }
        }
    }

    for (pos, child) in trace.children.into_iter().enumerate() {
        let suffix = child
            .call_id
            .rsplit_once('/')
            .map_or(child.call_id.as_str(), |(_, s)| s);
        let parsed = parse_call_id_opt(suffix);
        let step = if child.step > 0 {
            child.step as usize
        } else {
            parsed.map_or(1, |(s, _)| s.max(1))
        };
        let index = if child.call_index > 0 || parsed.is_none() {
            child.call_index as usize
        } else {
            parsed.map_or(pos, |(_, i)| i)
        };
        let args = serde_json::from_str::<Value>(&child.args_json).unwrap_or_else(|_| json!({}));
        keyed.push((
            (step, 1, index),
            RestoredActivity::Tool {
                timeline_item_id: parent_timeline_item_id.to_owned(),
                call_id: child.call_id,
                step,
                index,
                tool: child.tool_name,
                args,
                ok: child.ok,
                cancelled: child.cancelled,
                output: child.output,
                elapsed_ms: child.elapsed_ms,
                pruned: child.pruned,
                summary: child.summary,
                subagent: None,
            },
        ));
    }

    keyed.sort_by_key(|(k, _)| *k);
    let children = keyed.into_iter().map(|(_, a)| a).collect();

    RestoredSubagentTrace {
        subagent_id: trace.subagent_id,
        mode: trace.mode,
        label: trace.label,
        resolved_model: trace.resolved_model,
        fallback_reason: trace.fallback_reason,
        steps_used: trace.steps_used,
        max_steps: trace.max_steps,
        final_status: trace.final_status,
        usage: trace.usage.map(codec::token_usage_from),
        files_changed: trace.files_changed,
        children,
    }
}

fn parse_call_id_opt(call_id: &str) -> Option<(usize, usize)> {
    let rest = call_id.strip_prefix('s')?;
    let (s, c) = rest.split_once("_c")?;
    let step = s.parse::<usize>().ok()?;
    let idx = c.parse::<usize>().ok()?;
    Some((step, idx))
}

/// Parses a standard `"s<step>_c<index>"` call identifier into `(step, index)`.
pub fn parse_call_id(call_id: &str) -> (usize, usize) {
    parse_call_id_opt(call_id).unwrap_or((0, 0))
}

fn join_content_parts(parts: &[pb::ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p.kind.as_ref() {
            Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_origin_tag(origin: Option<&pb::InputOrigin>) -> String {
    let Some(o) = origin else {
        return String::new();
    };
    let ch = o.channel_id.trim();
    if ch.is_empty() || ch.starts_with("tui") || ch.starts_with("cli") {
        return String::new();
    }
    let actor = o.actor_name.trim();
    if actor.is_empty() {
        format!("[via {ch}] ")
    } else {
        format!("[via {ch} · {actor}] ")
    }
}

fn find_turn_for_run(
    turns: &[RestoredTurn],
    open_indices: &[usize],
    run_id: Option<&str>,
) -> Option<usize> {
    if let Some(rid) = run_id.filter(|r| !r.is_empty()) {
        if let Some(&pos) = open_indices
            .iter()
            .find(|&&idx| turns[idx].run_id.as_deref() == Some(rid))
        {
            return Some(pos);
        }
        if let Some(pos) = turns.iter().rposition(|t| t.run_id.as_deref() == Some(rid)) {
            return Some(pos);
        }
    }
    find_open_turn_for_run(turns, open_indices, run_id)
}

fn demote_final_to_activity(turn: &mut RestoredTurn, idx: usize, open_indices: &mut Vec<usize>) {
    if !turn.final_response.is_empty() {
        let text = std::mem::take(&mut turn.final_response);
        turn.activities.push(RestoredActivity::Message { text });
    }
    if turn.state == "completed" {
        turn.state.clear();
    }
    if let Err(pos) = open_indices.binary_search(&idx) {
        open_indices.insert(pos, idx);
    }
}

fn find_open_turn_for_run(
    turns: &[RestoredTurn],
    open_indices: &[usize],
    run_id: Option<&str>,
) -> Option<usize> {
    if let Some(rid) = run_id.filter(|r| !r.is_empty()) {
        if let Some(&pos) = open_indices
            .iter()
            .find(|&&idx| turns[idx].run_id.as_deref() == Some(rid))
        {
            return Some(pos);
        }
        if let Some(&pos) = open_indices
            .iter()
            .find(|&&idx| turns[idx].run_id.is_none())
        {
            return Some(pos);
        }
    }
    open_indices.last().copied()
}

/// Purely reconstructs a `RestoredSession` from a `pb::Session` and its chronological timeline.
pub fn reconstruct_session(
    session: pb::Session,
    mut items: Vec<pb::TimelineItem>,
    workspace: PathBuf,
    fallback_account: &str,
    truncated: bool,
) -> RestoredSession {
    // Ensure strictly chronological sequence order.
    if items.windows(2).any(|w| w[0].seq > w[1].seq) {
        items.sort_by_key(|i| i.seq);
    }
    let last_seq = items.iter().map(|i| i.seq).max().unwrap_or(0);
    let account_id = session
        .model
        .as_ref()
        .map(|m| m.account_id.clone())
        .filter(|a| !a.is_empty())
        .unwrap_or_else(|| fallback_account.to_owned());

    let mut turns: Vec<RestoredTurn> = Vec::new();
    let mut open_indices: Vec<usize> = Vec::new();

    for item in items {
        let item_run_id = item.run_id.clone();
        let item_ts = item.created_at_ms;
        match item.body {
            Some(pb::timeline_item::Body::UserMessage(u)) => {
                let origin_tag = format_origin_tag(u.origin.as_ref());
                let text = join_content_parts(&u.parts);
                let formatted = format!("{origin_tag}{text}");
                if u.steered {
                    if let Some(idx) =
                        find_turn_for_run(&turns, &open_indices, item_run_id.as_deref())
                    {
                        if turns[idx].run_id.is_none() {
                            turns[idx].run_id = item_run_id;
                        }
                        demote_final_to_activity(&mut turns[idx], idx, &mut open_indices);
                        if !formatted.is_empty() {
                            turns[idx].steered_prompts.push(formatted);
                        }
                    } else {
                        let idx = turns.len();
                        turns.push(RestoredTurn::new(item_run_id, formatted, item_ts));
                        open_indices.push(idx);
                    }
                } else {
                    // Queued inputs submitted while another run is active carry the active
                    // run's `run_id`; leave their `run_id` unbound until the queued run starts.
                    // Check all existing turns (not only `open_indices`) because intermediate
                    // `AssistantMessage` items temporarily close the active turn in `open_indices`.
                    let duplicates_existing_run = item_run_id
                        .as_deref()
                        .filter(|rid| !rid.is_empty())
                        .is_some_and(|rid| turns.iter().any(|t| t.run_id.as_deref() == Some(rid)));
                    let turn_run_id = if duplicates_existing_run {
                        None
                    } else {
                        item_run_id
                    };
                    let idx = turns.len();
                    turns.push(RestoredTurn::new(turn_run_id, formatted, item_ts));
                    open_indices.push(idx);
                }
            }
            Some(pb::timeline_item::Body::Thought(t)) => {
                let idx = match find_turn_for_run(&turns, &open_indices, item_run_id.as_deref()) {
                    Some(idx) => {
                        if turns[idx].run_id.is_none() {
                            turns[idx].run_id = item_run_id;
                        }
                        demote_final_to_activity(&mut turns[idx], idx, &mut open_indices);
                        idx
                    }
                    None => {
                        let idx = turns.len();
                        turns.push(RestoredTurn::new(item_run_id, String::new(), item_ts));
                        open_indices.push(idx);
                        idx
                    }
                };
                if let Some(pb_thought) = t.thought {
                    if let Ok(thought) = codec::step_thought_from(pb_thought) {
                        let thinking_ms = t.timing.map_or(0, |tm| tm.thinking_ms);
                        turns[idx].activities.push(RestoredActivity::Thought {
                            step: t.step.max(1) as usize,
                            thought,
                            thinking_ms,
                        });
                    }
                }
            }
            Some(pb::timeline_item::Body::ToolExecution(tool)) => {
                let idx = match find_turn_for_run(&turns, &open_indices, item_run_id.as_deref()) {
                    Some(idx) => {
                        if turns[idx].run_id.is_none() {
                            turns[idx].run_id = item_run_id;
                        }
                        demote_final_to_activity(&mut turns[idx], idx, &mut open_indices);
                        idx
                    }
                    None => {
                        let idx = turns.len();
                        turns.push(RestoredTurn::new(item_run_id, String::new(), item_ts));
                        open_indices.push(idx);
                        idx
                    }
                };
                let parsed = parse_call_id_opt(&tool.call_id);
                let step = if tool.step > 0 {
                    tool.step as usize
                } else {
                    parsed.map_or(1, |(s, _)| s.max(1))
                };
                let tool_index = parsed.map(|(_, i)| i).unwrap_or_else(|| {
                    turns[idx]
                        .activities
                        .iter()
                        .filter(
                            |a| matches!(a, RestoredActivity::Tool { step: s, .. } if *s == step),
                        )
                        .count()
                });
                let args =
                    serde_json::from_str::<Value>(&tool.args_json).unwrap_or_else(|_| json!({}));
                let subagent = tool
                    .subagent
                    .map(|tr| Box::new(reconstruct_subagent_trace(tr, &item.id)));
                turns[idx].activities.push(RestoredActivity::Tool {
                    timeline_item_id: item.id,
                    call_id: tool.call_id,
                    step,
                    index: tool_index,
                    tool: tool.tool_name,
                    args,
                    ok: tool.ok,
                    cancelled: tool.cancelled,
                    output: tool.output,
                    elapsed_ms: tool.elapsed_ms,
                    pruned: tool.pruned,
                    summary: tool.summary,
                    subagent,
                });
            }
            Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                let idx = match find_turn_for_run(&turns, &open_indices, item_run_id.as_deref()) {
                    Some(idx) => idx,
                    None => {
                        let idx = turns.len();
                        turns.push(RestoredTurn::new(
                            item_run_id.clone(),
                            String::new(),
                            item_ts,
                        ));
                        open_indices.push(idx);
                        idx
                    }
                };
                let cur = &mut turns[idx];
                if cur.run_id.is_none() {
                    cur.run_id = item_run_id;
                }
                let text = join_content_parts(&a.parts);
                if !text.is_empty() {
                    if !cur.final_response.is_empty() {
                        let prev = std::mem::take(&mut cur.final_response);
                        cur.activities
                            .push(RestoredActivity::Message { text: prev });
                    }
                    cur.final_response = text;
                }
                if !a.files_changed.is_empty() {
                    cur.files_changed = a.files_changed;
                }
                if a.model.as_deref().is_some_and(|m| !m.is_empty()) {
                    cur.model = a.model;
                }
                if let Some(u) = a.usage {
                    cur.usage = Some(codec::token_usage_from(u));
                }
                cur.state = if cur.has_cancelled_tools() && cur.final_response.is_empty() {
                    "cancelled".into()
                } else {
                    "completed".into()
                };
                open_indices.retain(|&i| i != idx);
            }
            Some(pb::timeline_item::Body::SystemNotice(n)) => {
                if n.level == "error" || n.error.is_some() {
                    let idx = match find_turn_for_run(&turns, &open_indices, item_run_id.as_deref())
                    {
                        Some(idx) => {
                            demote_final_to_activity(&mut turns[idx], idx, &mut open_indices);
                            idx
                        }
                        None => {
                            let idx = turns.len();
                            turns.push(RestoredTurn::new(
                                item_run_id.clone(),
                                String::new(),
                                item_ts,
                            ));
                            open_indices.push(idx);
                            idx
                        }
                    };
                    let cur = &mut turns[idx];
                    if cur.run_id.is_none() {
                        cur.run_id = item_run_id;
                    }
                    let msg = if !n.message.is_empty() {
                        n.message
                    } else {
                        n.error
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_else(|| "run failed".into())
                    };
                    cur.error = Some(msg);
                    cur.state = "failed".into();
                    open_indices.retain(|&i| i != idx);
                }
            }
            Some(pb::timeline_item::Body::Interaction(_)) | None => {}
        }
    }

    let session_active = matches!(
        pb::SessionStatus::try_from(session.status),
        Ok(pb::SessionStatus::Running) | Ok(pb::SessionStatus::WaitingInteraction)
    );
    if session_active {
        if let Some(active_rid) = session.active_run_id.as_deref().filter(|r| !r.is_empty()) {
            if let Some(idx) = turns
                .iter()
                .rposition(|t| t.run_id.as_deref() == Some(active_rid))
            {
                if turns[idx].state == "completed" {
                    demote_final_to_activity(&mut turns[idx], idx, &mut open_indices);
                }
            }
        }
    }
    let last_open = open_indices.last().copied();
    for idx in open_indices {
        let turn = &mut turns[idx];
        if turn.state.is_empty() {
            let is_active_turn = session_active
                && (session
                    .active_run_id
                    .as_deref()
                    .is_some_and(|rid| turn.run_id.as_deref() == Some(rid))
                    || last_open == Some(idx));
            turn.state = if is_active_turn {
                "running".into()
            } else if turn.error.is_some() {
                "failed".into()
            } else if turn.has_cancelled_tools() {
                "cancelled".into()
            } else {
                "interrupted".into()
            };
        }
    }

    RestoredSession {
        session,
        workspace,
        account_id,
        last_seq,
        truncated,
        turns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ThoughtBlock, ThoughtStatus};

    fn text_part(s: &str) -> pb::ContentPart {
        pb::ContentPart {
            kind: Some(pb::content_part::Kind::Text(s.into())),
        }
    }

    fn make_session(status: pb::SessionStatus) -> pb::Session {
        pb::Session {
            id: "ses_test".into(),
            workspace_id: "ws_1".into(),
            title: "Test session".into(),
            status: status as i32,
            isolation: pb::SessionIsolation::SharedDir as i32,
            profile_id: "coding".into(),
            model: Some(pb::ModelSelection {
                account_id: "acct_1".into(),
                model: Some("claude-sonnet".into()),
                thinking: Some("high".into()),
            }),
            policy_override: Some(ExecutionPolicy::yolo().to_proto()),
            active_run_id: (status == pb::SessionStatus::Running).then(|| "run_active".into()),
            worktree_path: None,
            worktree_branch: None,
            last_seq: 10,
            pending_interactions: 0,
            created_at_ms: 100,
            updated_at_ms: 200,
            temporary: false,
        }
    }

    #[test]
    fn reconstructs_thoughts_tools_pruned_cancelled_steered_and_errors() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: Some(pb::InputOrigin {
                        channel_id: "tui:local".into(),
                        actor_id: "owner".into(),
                        actor_name: "Owner".into(),
                        external_message_id: None,
                    }),
                    parts: vec![text_part("Inspect build.rs")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("Also check Cargo.toml")],
                    steered: true,
                })),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
                    step: 1,
                    thought: Some(codec::step_thought_to(
                        StepThought::from_blocks_and_tokens(
                            vec![ThoughtBlock::plain("Checking build.rs")],
                            Some(120),
                        )
                        .unwrap(),
                    )),
                    timing: Some(pb::StepTiming {
                        thinking_ms: 450,
                        answer_ms: 100,
                        tools_ms: 25,
                    }),
                })),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_1".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "read_file".into(),
                        args_json: json!({"path": "build.rs"}).to_string(),
                        ok: true,
                        output: "fn main() {}".into(),
                        artifacts: vec![],
                        elapsed_ms: 12,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: None,
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_5".into(),
                session_id: "ses_test".into(),
                seq: 5,
                run_id: Some("run_1".into()),
                created_at_ms: 104,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c1".into(),
                        tool_name: "edit_file".into(),
                        args_json: json!({"path": "build.rs"}).to_string(),
                        ok: true,
                        output: String::new(),
                        artifacts: vec![],
                        elapsed_ms: 30,
                        pruned: true,
                        cancelled: false,
                        call_index: 1,
                        subagent: None,
                        summary: None,
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_6".into(),
                session_id: "ses_test".into(),
                seq: 6,
                run_id: Some("run_1".into()),
                created_at_ms: 105,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("All checked.")],
                        model: Some("claude-opus".into()),
                        usage: Some(pb::TokenUsage {
                            input_tokens: 100,
                            output_tokens: 50,
                            cached_tokens: None,
                            reasoning_tokens: Some(120),
                        }),
                        timing: None,
                        files_changed: vec!["build.rs".into()],
                    },
                )),
            },
            // Turn 2: failed via SystemNotice
            pb::TimelineItem {
                id: "ti_7".into(),
                session_id: "ses_test".into(),
                seq: 7,
                run_id: Some("run_2".into()),
                created_at_ms: 110,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: Some(pb::InputOrigin {
                        channel_id: "telegram".into(),
                        actor_id: "u1".into(),
                        actor_name: "Alice".into(),
                        external_message_id: None,
                    }),
                    parts: vec![text_part("Deploy now")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_8".into(),
                session_id: "ses_test".into(),
                seq: 8,
                run_id: Some("run_2".into()),
                created_at_ms: 111,
                body: Some(pb::timeline_item::Body::SystemNotice(
                    pb::SystemNoticeItem {
                        level: "error".into(),
                        message: "upstream timeout".into(),
                        error: None,
                    },
                )),
            },
            // Turn 3: cancelled tool execution
            pb::TimelineItem {
                id: "ti_9".into(),
                session_id: "ses_test".into(),
                seq: 9,
                run_id: Some("run_3".into()),
                created_at_ms: 120,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("Write file")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_10".into(),
                session_id: "ses_test".into(),
                seq: 10,
                run_id: Some("run_3".into()),
                created_at_ms: 121,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "write_file".into(),
                        args_json: json!({"path": "a.txt"}).to_string(),
                        ok: false,
                        output: String::new(),
                        artifacts: vec![],
                        elapsed_ms: 0,
                        pruned: false,
                        cancelled: true,
                        call_index: 0,
                        subagent: None,
                        summary: None,
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_11".into(),
                session_id: "ses_test".into(),
                seq: 11,
                run_id: Some("run_3".into()),
                created_at_ms: 122,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );

        assert_eq!(restored.last_seq, 11);
        assert_eq!(restored.account_id, "acct_1");
        assert_eq!(restored.effective_model().as_deref(), Some("claude-opus"));
        assert_eq!(restored.effective_thinking().as_deref(), Some("high"));
        assert!(restored.effective_policy().is_some_and(|p| p.is_yolo()));
        assert_eq!(restored.turns.len(), 3);

        let t1 = &restored.turns[0];
        assert_eq!(t1.prompt, "Inspect build.rs");
        assert_eq!(t1.steered_prompts, vec!["Also check Cargo.toml"]);
        assert_eq!(t1.state, "completed");
        assert_eq!(t1.final_response, "All checked.");
        assert_eq!(t1.files_changed, vec!["build.rs"]);
        assert_eq!(t1.activities.len(), 3);
        match &t1.activities[0] {
            RestoredActivity::Thought {
                step,
                thought,
                thinking_ms,
            } => {
                assert_eq!(*step, 1);
                assert_eq!(*thinking_ms, 450);
                assert_eq!(thought.status, ThoughtStatus::Available);
            }
            other => panic!("expected thought, got {other:?}"),
        }
        match &t1.activities[1] {
            RestoredActivity::Tool {
                tool,
                ok,
                pruned,
                output,
                ..
            } => {
                assert_eq!(tool, "read_file");
                assert!(*ok);
                assert!(!*pruned);
                assert_eq!(output, "fn main() {}");
            }
            other => panic!("expected tool, got {other:?}"),
        }
        match &t1.activities[2] {
            RestoredActivity::Tool { tool, pruned, .. } => {
                assert_eq!(tool, "edit_file");
                assert!(*pruned);
            }
            other => panic!("expected pruned tool, got {other:?}"),
        }

        let t2 = &restored.turns[1];
        assert_eq!(t2.prompt, "[via telegram · Alice] Deploy now");
        assert_eq!(t2.state, "failed");
        assert_eq!(t2.error.as_deref(), Some("upstream timeout"));

        let t3 = &restored.turns[2];
        assert_eq!(t3.state, "cancelled");
        assert!(matches!(
            &t3.activities[0],
            RestoredActivity::Tool {
                cancelled: true,
                ..
            }
        ));
    }

    #[test]
    fn trailing_user_message_on_running_session_restores_as_active_turn() {
        let items = vec![pb::TimelineItem {
            id: "ti_1".into(),
            session_id: "ses_test".into(),
            seq: 1,
            run_id: Some("run_active".into()),
            created_at_ms: 500,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("Long running task")],
                steered: false,
            })),
        }];
        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Running),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert!(restored.is_active());
        assert_eq!(restored.status_label(), "running");
        assert_eq!(restored.turns.len(), 1);
        assert!(restored.turns[0].is_active());
        assert_eq!(restored.turns[0].prompt, "Long running task");
    }

    #[test]
    fn reconstructs_all_four_thought_statuses_and_inherit_session_rules() {
        use crate::cli::PromptOptions;

        let thought_item = |seq: i64, step: u32, st: StepThought| pb::TimelineItem {
            id: format!("ti_{seq}"),
            session_id: "ses_test".into(),
            seq,
            run_id: Some("run_1".into()),
            created_at_ms: 100 + seq,
            body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
                step,
                thought: Some(codec::step_thought_to(st)),
                timing: Some(pb::StepTiming {
                    thinking_ms: 200,
                    answer_ms: 50,
                    tools_ms: 0,
                }),
            })),
        };

        let available = StepThought::from_blocks_and_tokens(
            vec![ThoughtBlock::plain("visible reasoning")],
            Some(40),
        )
        .unwrap();
        let hidden = StepThought::from_blocks_and_tokens(vec![], Some(50)).unwrap();
        let mut temp_stats = available.clone();
        temp_stats.blocks.clear();
        temp_stats.status = ThoughtStatus::TempStatsOnly;
        let mut pruned = available.clone();
        pruned.blocks.clear();
        pruned.status = ThoughtStatus::Pruned;

        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("Check statuses")],
                    steered: false,
                })),
            },
            thought_item(2, 1, available),
            thought_item(3, 2, hidden),
            thought_item(4, 3, temp_stats),
            thought_item(5, 4, pruned),
            pb::TimelineItem {
                id: "ti_6".into(),
                session_id: "ses_test".into(),
                seq: 6,
                run_id: Some("run_1".into()),
                created_at_ms: 106,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Done")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        let statuses: Vec<ThoughtStatus> = restored.turns[0]
            .activities
            .iter()
            .map(|a| match a {
                RestoredActivity::Thought { thought, .. } => thought.status,
                other => panic!("expected thought, got {other:?}"),
            })
            .collect();
        assert_eq!(
            statuses,
            vec![
                ThoughtStatus::Available,
                ThoughtStatus::HiddenByProvider,
                ThoughtStatus::TempStatsOnly,
                ThoughtStatus::Pruned,
            ]
        );

        // Verify PromptOptions::inherit_session inherits model, thinking, and yolo policy
        let mut opts = PromptOptions::default();
        opts.inherit_session(&restored).unwrap();
        assert_eq!(opts.workspace, PathBuf::from("/tmp/ws"));
        assert_eq!(opts.account, "acct_1");
        assert_eq!(opts.model.as_deref(), Some("claude-sonnet"));
        assert_eq!(opts.thinking.as_deref(), Some("high"));
        assert!(opts.agent && opts.yolo);
        assert!(opts.policy.is_yolo());

        // Explicit --no-shell override prevents inheriting yolo (both flag and effective policy)
        let mut no_shell_opts = PromptOptions::parse(&["--no-shell".into()]).unwrap();
        no_shell_opts.inherit_session(&restored).unwrap();
        assert!(no_shell_opts.agent);
        assert!(!no_shell_opts.yolo);
        assert!(!no_shell_opts.effective_policy().is_yolo());
        assert!(!no_shell_opts
            .effective_policy()
            .has_pack(crate::core::model::PACK_SHELL));

        // Explicit workspace mismatch fails
        let other_dir = tempfile::tempdir().unwrap();
        let mut wrong_ws =
            PromptOptions::parse(&["-C".into(), other_dir.path().display().to_string()]).unwrap();
        assert!(wrong_ws.inherit_session(&restored).is_err());
    }

    #[test]
    fn queued_input_and_provider_call_ids_reconstruct_cleanly() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("First task")],
                    steered: false,
                })),
            },
            // Queued while run_1 is still active (carries run_1 as run_id, steered=false)
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("Second queued task")],
                    steered: false,
                })),
            },
            // Two tools in step 1 with opaque provider call_ids
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "toolu_abc".into(),
                        tool_name: "read_file".into(),
                        args_json: json!({"path": "a.rs"}).to_string(),
                        ok: true,
                        output: "a".into(),
                        artifacts: vec![],
                        elapsed_ms: 5,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: None,
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_1".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "toolu_def".into(),
                        tool_name: "read_file".into(),
                        args_json: json!({"path": "b.rs"}).to_string(),
                        ok: true,
                        output: "b".into(),
                        artifacts: vec![],
                        elapsed_ms: 6,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: None,
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_5".into(),
                session_id: "ses_test".into(),
                seq: 5,
                run_id: Some("run_1".into()),
                created_at_ms: 104,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("First answer")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_6".into(),
                session_id: "ses_test".into(),
                seq: 6,
                run_id: Some("run_2".into()),
                created_at_ms: 105,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Second answer")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 2);
        assert_eq!(restored.turns[0].prompt, "First task");
        assert_eq!(restored.turns[0].final_response, "First answer");
        assert_eq!(restored.turns[0].state, "completed");
        assert_eq!(restored.turns[0].activities.len(), 2);
        let indices: Vec<usize> = restored.turns[0]
            .activities
            .iter()
            .map(|a| match a {
                RestoredActivity::Tool { index, .. } => *index,
                other => panic!("expected tool, got {other:?}"),
            })
            .collect();
        assert_eq!(indices, vec![0, 1]);

        assert_eq!(restored.turns[1].prompt, "Second queued task");
        assert_eq!(restored.turns[1].final_response, "Second answer");
        assert_eq!(restored.turns[1].state, "completed");
        assert!(restored.turns[1].activities.is_empty());
    }

    #[test]
    fn reconstructs_subagent_trace_chronologically_interleaving_thoughts_and_children() {
        let trace = pb::SubagentTrace {
            subagent_id: "sub_99".into(),
            mode: "explore".into(),
            label: "Trace auth".into(),
            resolved_model: "gemini/flash (low)".into(),
            fallback_reason: None,
            steps_used: 2,
            max_steps: 8,
            final_status: "completed".into(),
            usage: Some(pb::TokenUsage {
                input_tokens: 1200,
                output_tokens: 300,
                cached_tokens: None,
                reasoning_tokens: Some(150),
            }),
            files_changed: vec!["src/auth.rs".into()],
            // Intentionally out of order to verify chronological merge
            children: vec![
                pb::ToolExecutionItem {
                    step: 2,
                    call_id: "s1_c0/s2_c0".into(),
                    tool_name: "read_file".into(),
                    args_json: json!({"path": "src/auth.rs"}).to_string(),
                    ok: true,
                    output: "fn auth() {}".into(),
                    artifacts: vec![],
                    elapsed_ms: 12,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: Some("1 lines".into()),
                },
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0/s1_c0".into(),
                    tool_name: "grep_search".into(),
                    args_json: json!({"pattern": "TokenExpired"}).to_string(),
                    ok: true,
                    output: "src/auth.rs:1:TokenExpired".into(),
                    artifacts: vec![],
                    elapsed_ms: 8,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: Some("1 match".into()),
                },
            ],
            thoughts: vec![
                pb::ThoughtItem {
                    step: 2,
                    thought: Some(codec::step_thought_to(
                        StepThought::from_blocks_and_tokens(
                            vec![ThoughtBlock::plain("Reading auth.rs")],
                            Some(80),
                        )
                        .unwrap(),
                    )),
                    timing: Some(pb::StepTiming {
                        thinking_ms: 200,
                        answer_ms: 0,
                        tools_ms: 0,
                    }),
                },
                pb::ThoughtItem {
                    step: 1,
                    thought: Some(codec::step_thought_to(
                        StepThought::from_blocks_and_tokens(
                            vec![ThoughtBlock::plain("Searching TokenExpired")],
                            Some(70),
                        )
                        .unwrap(),
                    )),
                    timing: Some(pb::StepTiming {
                        thinking_ms: 150,
                        answer_ms: 0,
                        tools_ms: 0,
                    }),
                },
            ],
        };

        let restored = reconstruct_subagent_trace(trace, "ti_parent");
        assert_eq!(restored.subagent_id, "sub_99");
        assert_eq!(restored.children.len(), 4);
        assert!(matches!(
            &restored.children[0],
            RestoredActivity::Thought { step: 1, .. }
        ));
        assert!(matches!(
            &restored.children[1],
            RestoredActivity::Tool { step: 1, tool, summary: Some(s), .. }
                if tool == "grep_search" && s == "1 match"
        ));
        assert!(matches!(
            &restored.children[2],
            RestoredActivity::Thought { step: 2, .. }
        ));
        assert!(matches!(
            &restored.children[3],
            RestoredActivity::Tool { step: 2, tool, summary: Some(s), .. }
                if tool == "read_file" && s == "1 lines"
        ));
    }

    #[test]
    fn info_system_notice_after_assistant_preserves_completed_turn() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("Fetch https://example.com")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Only google:search is available.")],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::SystemNotice(
                    pb::SystemNoticeItem {
                        level: "info".into(),
                        message: "The web model replied without calling local tools.".into(),
                        error: None,
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.last_seq, 3);
        assert_eq!(restored.turns.len(), 1);
        assert_eq!(restored.turns[0].state, "completed");
        assert!(restored.turns[0].error.is_none());
        assert_eq!(
            restored.turns[0].final_response,
            "Only google:search is available."
        );
    }

    #[test]
    fn reconstruct_session_keeps_intermediate_assistant_messages_in_single_turn() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("read a.txt")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
                    step: 1,
                    thought: Some(codec::step_thought_to(
                        StepThought::from_blocks_and_tokens(
                            vec![ThoughtBlock::plain("thought 1")],
                            Some(10),
                        )
                        .unwrap(),
                    )),
                    timing: Some(pb::StepTiming {
                        thinking_ms: 50,
                        answer_ms: 0,
                        tools_ms: 0,
                    }),
                })),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checking a.txt.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_1".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"a.txt"}"#.into(),
                        ok: true,
                        output: "hello".into(),
                        artifacts: vec![],
                        elapsed_ms: 12,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: Some("1 lines".into()),
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_5".into(),
                session_id: "ses_test".into(),
                seq: 5,
                run_id: Some("run_1".into()),
                created_at_ms: 104,
                body: Some(pb::timeline_item::Body::Thought(pb::ThoughtItem {
                    step: 2,
                    thought: Some(codec::step_thought_to(
                        StepThought::from_blocks_and_tokens(
                            vec![ThoughtBlock::plain("thought 2")],
                            Some(10),
                        )
                        .unwrap(),
                    )),
                    timing: Some(pb::StepTiming {
                        thinking_ms: 40,
                        answer_ms: 0,
                        tools_ms: 0,
                    }),
                })),
            },
            pb::TimelineItem {
                id: "ti_6".into(),
                session_id: "ses_test".into(),
                seq: 6,
                run_id: Some("run_1".into()),
                created_at_ms: 105,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checked a.txt.")],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec!["a.txt".into()],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 1);
        let turn = &restored.turns[0];
        assert_eq!(turn.state, "completed");
        assert_eq!(turn.final_response, "Checked a.txt.");
        assert_eq!(turn.files_changed, vec!["a.txt"]);
        assert_eq!(turn.activities.len(), 4);
        assert!(matches!(
            &turn.activities[0],
            RestoredActivity::Thought { step: 1, .. }
        ));
        assert!(matches!(
            &turn.activities[1],
            RestoredActivity::Message { text } if text == "Checking a.txt."
        ));
        assert!(matches!(
            &turn.activities[2],
            RestoredActivity::Tool { step: 1, tool, .. } if tool == "read_file"
        ));
        assert!(matches!(
            &turn.activities[3],
            RestoredActivity::Thought { step: 2, .. }
        ));
    }

    #[test]
    fn intermediate_message_before_cancelled_tool_keeps_cancelled_state_and_message_order() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_cancel".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("edit a.txt")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_cancel".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Inspecting the file first.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_cancel".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"a.txt"}"#.into(),
                        ok: false,
                        output: String::new(),
                        artifacts: vec![],
                        elapsed_ms: 0,
                        pruned: false,
                        cancelled: true,
                        call_index: 0,
                        subagent: None,
                        summary: Some("cancelled".into()),
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 1);
        let turn = &restored.turns[0];
        assert_eq!(turn.state, "cancelled");
        assert!(turn.final_response.is_empty());
        assert_eq!(turn.activities.len(), 2);
        assert!(matches!(
            &turn.activities[0],
            RestoredActivity::Message { text } if text == "Inspecting the file first."
        ));
        assert!(matches!(
            &turn.activities[1],
            RestoredActivity::Tool {
                cancelled: true,
                ..
            }
        ));
    }

    #[test]
    fn empty_metadata_assistant_message_preserves_prior_message_and_attaches_files_changed() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_meta".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("fix a.txt")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_meta".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Updating it now.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_meta".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "edit_file".into(),
                        args_json: r#"{"path":"a.txt"}"#.into(),
                        ok: true,
                        output: "ok".into(),
                        artifacts: vec![],
                        elapsed_ms: 5,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: Some("-1 +1 lines".into()),
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_meta".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec!["a.txt".into()],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 1);
        let turn = &restored.turns[0];
        assert_eq!(turn.state, "completed");
        assert_eq!(turn.files_changed, vec!["a.txt"]);
        assert_eq!(turn.model.as_deref(), Some("gemini-pro"));
        assert!(turn.final_response.is_empty());
        assert_eq!(turn.activities.len(), 2);
        assert!(matches!(
            &turn.activities[0],
            RestoredActivity::Message { text } if text == "Updating it now."
        ));
        assert!(matches!(
            &turn.activities[1],
            RestoredActivity::Tool { tool, .. } if tool == "edit_file"
        ));
    }

    #[test]
    fn steered_input_after_intermediate_message_stays_in_same_turn() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_steer".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("read a.txt")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_steer".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checking a.txt.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_steer".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("also check b.txt")],
                    steered: true,
                })),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_steer".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"a.txt"}"#.into(),
                        ok: true,
                        output: "hello".into(),
                        artifacts: vec![],
                        elapsed_ms: 5,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: Some("1 lines".into()),
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_5".into(),
                session_id: "ses_test".into(),
                seq: 5,
                run_id: Some("run_steer".into()),
                created_at_ms: 104,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checked both files.")],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 1);
        let turn = &restored.turns[0];
        assert_eq!(turn.prompt, "read a.txt");
        assert_eq!(turn.steered_prompts, vec!["also check b.txt"]);
        assert_eq!(turn.final_response, "Checked both files.");
        assert_eq!(turn.state, "completed");
        assert_eq!(turn.activities.len(), 2);
        assert!(matches!(
            &turn.activities[0],
            RestoredActivity::Message { text } if text == "Checking a.txt."
        ));
        assert!(matches!(
            &turn.activities[1],
            RestoredActivity::Tool { tool, .. } if tool == "read_file"
        ));
    }

    #[test]
    fn queued_input_after_intermediate_message_does_not_hijack_active_run() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("first task")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checking a.txt.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            // Queued while run_1 is mid-tool (carries run_1 as its submission run_id).
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses_test".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 102,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("second task")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_4".into(),
                session_id: "ses_test".into(),
                seq: 4,
                run_id: Some("run_1".into()),
                created_at_ms: 103,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"a.txt"}"#.into(),
                        ok: true,
                        output: "hello".into(),
                        artifacts: vec![],
                        elapsed_ms: 5,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: Some("1 lines".into()),
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_5".into(),
                session_id: "ses_test".into(),
                seq: 5,
                run_id: Some("run_1".into()),
                created_at_ms: 104,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("first done")],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_6".into(),
                session_id: "ses_test".into(),
                seq: 6,
                run_id: Some("run_2".into()),
                created_at_ms: 105,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("second done")],
                        model: Some("gemini-pro".into()),
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Idle),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 2);
        let t0 = &restored.turns[0];
        assert_eq!(t0.run_id.as_deref(), Some("run_1"));
        assert_eq!(t0.prompt, "first task");
        assert_eq!(t0.final_response, "first done");
        assert_eq!(t0.activities.len(), 2);
        assert!(matches!(
            &t0.activities[0],
            RestoredActivity::Message { text } if text == "Checking a.txt."
        ));
        assert!(matches!(
            &t0.activities[1],
            RestoredActivity::Tool { tool, .. } if tool == "read_file"
        ));
        let t1 = &restored.turns[1];
        assert_eq!(t1.run_id.as_deref(), Some("run_2"));
        assert_eq!(t1.prompt, "second task");
        assert_eq!(t1.final_response, "second done");
        assert!(t1.activities.is_empty());
    }

    #[test]
    fn active_run_resumed_right_after_intermediate_message_restores_as_running() {
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses_test".into(),
                seq: 1,
                run_id: Some("run_active".into()),
                created_at_ms: 100,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("read a.txt")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses_test".into(),
                seq: 2,
                run_id: Some("run_active".into()),
                created_at_ms: 101,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Checking a.txt.")],
                        model: None,
                        usage: None,
                        timing: None,
                        files_changed: vec![],
                    },
                )),
            },
        ];

        let restored = reconstruct_session(
            make_session(pb::SessionStatus::Running),
            items,
            PathBuf::from("/tmp/ws"),
            "fallback",
            false,
        );
        assert_eq!(restored.turns.len(), 1);
        let turn = &restored.turns[0];
        assert_eq!(turn.state, "running");
        assert!(turn.is_active());
        assert!(turn.final_response.is_empty());
        assert_eq!(turn.activities.len(), 1);
        assert!(matches!(
            &turn.activities[0],
            RestoredActivity::Message { text } if text == "Checking a.txt."
        ));
    }
}
