//! Active agent turn execution, streaming buffers, approvals, subagents, and token metrics.
use crate::tui::editor::Draft;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    time::Instant,
};

#[derive(Clone, Debug, PartialEq)]
pub(in crate::tui) struct PendingToolApproval {
    pub id: String,
    pub step: usize,
    pub source: Option<String>,
    pub call_count: usize,
    pub always_allow: Option<crate::rpc::pb::AlwaysAllowHint>,
}

pub(in crate::tui) fn format_always_allow_action(hint: &crate::rpc::pb::AlwaysAllowHint) -> String {
    match crate::rpc::pb::AlwaysAllowKind::try_from(hint.kind) {
        Ok(crate::rpc::pb::AlwaysAllowKind::ShellPrefix) => {
            format!("[A] Always ({})", hint.label)
        }
        Ok(crate::rpc::pb::AlwaysAllowKind::PackSession)
        | Ok(crate::rpc::pb::AlwaysAllowKind::ToolSession) => {
            format!("[A] Session ({})", hint.label)
        }
        _ => format!("[A] Allow ({})", hint.label),
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct SubagentView {
    pub id: String,
    pub parent_call_id: String,
    pub mode: String,
    pub label: String,
    pub resolved_model: String,
    pub current_step: u32,
    pub max_steps: u32,
    pub tool_count: usize,
    pub current_tool: String,
    pub current_tool_call_id: String,
    pub phase: String,
    pub detail: String,
    pub started: Instant,
}

pub(in crate::tui) struct TurnState {
    pub active: Option<String>,
    pub pending: Option<(Draft, Vec<PathBuf>)>,
    pub fetching_steer: bool,
    pub upload_seq: u64,
    pub active_upload_seq: Option<u64>,
    pub started: Instant,
    pub active_model: Option<String>,
    /// Turn input character count for footer / `/status` / API usage formatting.
    /// Currently not populated by backend stream events (retained for footer/report contract & tests).
    pub in_chars: usize,
    pub out_chars: usize,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub last_response: String,
    pub copy_response: String,
    pub stream: String,
    pub stream_step: Option<u32>,
    pub thinking_preview: String,
    pub subagents: Vec<SubagentView>,
    pub tool_approvals: VecDeque<PendingToolApproval>,
    pub answered_approvals: HashSet<String>,
    pub call_meta: HashMap<String, (usize, usize, String)>,
    pub deleting_conversation: Option<String>,
    pub clearing_web_history: bool,
    pub resume_notice: Option<String>,
}

impl Default for TurnState {
    fn default() -> Self {
        Self {
            active: None,
            pending: None,
            fetching_steer: false,
            upload_seq: 0,
            active_upload_seq: None,
            started: Instant::now(),
            active_model: None,
            in_chars: 0,
            out_chars: 0,
            in_tokens: 0,
            out_tokens: 0,
            last_response: String::new(),
            copy_response: String::new(),
            stream: String::new(),
            stream_step: None,
            thinking_preview: String::new(),
            subagents: Vec::new(),
            tool_approvals: VecDeque::new(),
            answered_approvals: HashSet::new(),
            call_meta: HashMap::new(),
            deleting_conversation: None,
            clearing_web_history: false,
            resume_notice: None,
        }
    }
}

impl TurnState {
    pub(in crate::tui) fn clear_in_flight(&mut self) {
        self.active_model = None;
        self.stream.clear();
        self.stream_step = None;
        self.thinking_preview.clear();
        self.subagents.clear();
        self.tool_approvals.clear();
        self.answered_approvals.clear();
        self.call_meta.clear();
    }

    pub(in crate::tui) fn reset_metrics(&mut self) {
        self.in_chars = 0;
        self.out_chars = 0;
        self.in_tokens = 0;
        self.out_tokens = 0;
    }

    pub(in crate::tui) fn next_upload_seq(&mut self) -> u64 {
        self.upload_seq = self.upload_seq.wrapping_add(1).max(1);
        self.active_upload_seq = Some(self.upload_seq);
        self.upload_seq
    }

    pub(in crate::tui) fn reset_for_conversation(&mut self) {
        self.fetching_steer = false;
        self.active_upload_seq = None;
        self.reset_metrics();
        self.last_response.clear();
        self.copy_response.clear();
        self.clear_in_flight();
    }
}
