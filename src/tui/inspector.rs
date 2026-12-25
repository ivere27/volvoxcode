//! Tool Inspector domain model, state transitions, lazy detail rendering, and layout helpers.
use super::{
    highlight::{self, HighlightCache, HighlightLang, HighlightedDoc, Lookup},
    layout::{AfterTurnPolicy, Rect},
    markdown::{self, DiffBg, Face, Span},
    reducer::PendingToolApproval,
    transcript::clip,
};
#[cfg(test)]
use crate::agent::AgentStepRecord;
use crate::{
    agent::OutputStream,
    domain::{
        digest, StepThought, ThoughtBlock, ThoughtStatus, ThoughtsConfig, ThoughtsDisplayMode,
    },
    tree_sitter_diff::SupportedLanguage,
};
use serde_json::{json, Value};
#[cfg(test)]
use std::cell::Cell;
use std::{cell::RefCell, collections::HashMap, path::Path, rc::Rc, sync::Arc, time::Instant};
use unicode_width::UnicodeWidthStr;

pub(super) const MAX_LIVE_BYTES: usize = 64 * 1024;
pub(super) const LIVE_TREE_VISIBLE_CHILDREN: usize = 4;
const INLINE_EXPANDED_MAX_CHILDREN: usize = 24;
pub(super) const MAX_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const ITEM_CACHE_MIN_CAP: usize = 128;
const FEED_PRIOR_MAX_LINES: usize = 40;
const FEED_PRIOR_HEAD: usize = 20;
const FEED_PRIOR_TAIL: usize = 16;
const FEED_LATEST_MAX_LINES: usize = 120;
const FEED_LATEST_HEAD: usize = 12;
const FEED_LATEST_TAIL: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct BlockId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToolStatus {
    Pending,
    Running,
    Done(bool),
    Rejected,
    Cancelled,
}

impl ToolStatus {
    pub(super) fn icon(self, spinner: &str) -> (&str, Face) {
        match self {
            Self::Pending => ("?", Face::HEADING),
            Self::Running => (spinner, Face::ACCENT_BOLD),
            Self::Done(true) => ("✓", Face::HIGHLIGHT_BOLD),
            Self::Done(false) | Self::Rejected | Self::Cancelled => ("✗", Face::DANGER_BOLD),
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done(true) => "ok",
            Self::Done(false) => "failed",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum PayloadState {
    /// Full output is loaded in memory.
    Loaded,
    /// Live ephemeral event exceeded the 64 KiB cap; full output is available in SQLite.
    Truncated,
    /// Unloaded locally by the TUI 4 MiB budget; reloadable from SQLite via `timeline_item_id`.
    Pruned,
    /// Async `GetTimelineItem` request is in flight.
    Hydrating,
    /// Permanently pruned by server retention (or no `timeline_item_id`); cannot be reloaded.
    PermanentlyPruned,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct SelectionPath {
    pub item: usize,
    pub child: Option<usize>,
}

impl SelectionPath {
    pub(super) const fn item(item: usize) -> Self {
        Self { item, child: None }
    }

    pub(super) const fn child(item: usize, child: usize) -> Self {
        Self {
            item,
            child: Some(child),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct SubagentMeta {
    pub subagent_id: String,
    pub mode: String,
    pub label: String,
    pub resolved_model: String,
    pub fallback_reason: Option<String>,
    pub current_step: u32,
    pub max_steps: u32,
    pub phase: String,
    pub detail: Option<String>,
    pub usage: Option<crate::domain::TokenUsage>,
    pub files_changed: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct ToolItem {
    pub step: usize,
    pub index: usize,
    pub call_id: Option<String>,
    pub timeline_item_id: Option<String>,
    pub approval_id: Option<String>,
    pub source: Option<String>,
    pub tool: String,
    pub args: Value,
    pub status: ToolStatus,
    pub started_at: Option<Instant>,
    pub elapsed_ms: Option<u64>,
    pub live_chunks: Vec<(OutputStream, String)>,
    pub live_bytes: usize,
    pub live_capped: bool,
    pub output: Option<String>,
    pub ok: Option<bool>,
    pub summary: Option<String>,
    pub subagent: Option<SubagentMeta>,
    pub children: Vec<ActivityItem>,
    pub expanded: Option<bool>,
    pub show_all_children: bool,
    pub payload_state: PayloadState,
    pub rev: u64,
}

fn json_value_bytes(val: &Value) -> usize {
    match val {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 8,
        Value::String(s) => s.len().saturating_add(2),
        Value::Array(arr) => 2usize.saturating_add(
            arr.iter()
                .map(|v| json_value_bytes(v).saturating_add(1))
                .sum(),
        ),
        Value::Object(map) => 2usize.saturating_add(
            map.iter()
                .map(|(k, v)| {
                    k.len()
                        .saturating_add(4)
                        .saturating_add(json_value_bytes(v))
                })
                .sum(),
        ),
    }
}

impl ToolItem {
    fn estimated_payload_bytes(&self) -> usize {
        let child_bytes: usize = self
            .children
            .iter()
            .map(ActivityItem::estimated_payload_bytes)
            .sum();
        json_value_bytes(&self.args)
            + self.live_bytes
            + self.output.as_ref().map_or(0, String::len)
            + child_bytes
    }

    pub(super) fn is_subagent(&self) -> bool {
        self.tool == "spawn_agent"
            || self.tool == "resume_agent"
            || self.subagent.is_some()
            || !self.children.is_empty()
    }

    pub(super) fn has_pending_child(&self) -> bool {
        self.children
            .iter()
            .any(|c| c.status() == ToolStatus::Pending)
    }

    pub(super) fn is_tree_expanded(&self) -> bool {
        if !self.is_subagent() {
            return false;
        }
        if self.has_pending_child() {
            return true;
        }
        match self.expanded {
            Some(v) => v,
            None => self.status == ToolStatus::Running,
        }
    }

    /// Returns `(visible_child_indices, hidden_earlier_count)` honoring `/thoughts` visibility
    /// and the inline 4-item live window (unlimited in `Ctrl+O` Zoom).
    pub(super) fn visible_child_indices(
        &self,
        thoughts_cfg: ThoughtsConfig,
        zoom_mode: bool,
    ) -> (Vec<usize>, usize) {
        let all: Vec<usize> = self
            .children
            .iter()
            .enumerate()
            .filter_map(|(idx, child)| {
                if thoughts_cfg.display == ThoughtsDisplayMode::Off && child.is_thought() {
                    None
                } else {
                    Some(idx)
                }
            })
            .collect();
        if zoom_mode {
            return (all, 0);
        }
        let cap = if self.expanded == Some(true) || self.show_all_children {
            INLINE_EXPANDED_MAX_CHILDREN
        } else {
            LIVE_TREE_VISIBLE_CHILDREN
        };
        if all.len() > cap {
            let hidden = all.len() - cap;
            (all[hidden..].to_vec(), hidden)
        } else {
            (all, 0)
        }
    }

    /// Returns `(tool_count, error_count, running_count)` across child tool calls.
    pub(super) fn child_stats(&self) -> (usize, usize, usize) {
        let mut tools = 0usize;
        let mut errs = 0usize;
        let mut running = 0usize;
        for child in &self.children {
            if let Some(t) = child.as_tool() {
                tools += 1;
                match t.status {
                    ToolStatus::Running => running += 1,
                    ToolStatus::Done(false) | ToolStatus::Rejected | ToolStatus::Cancelled => {
                        errs += 1;
                    }
                    _ => {}
                }
            }
        }
        (tools, errs, running)
    }

    pub(super) fn target_summary(&self) -> String {
        let args = &self.args;
        match self.tool.as_str() {
            "edit_file" | "write_file" | "read_file" | "code_outline" => {
                args["path"].as_str().unwrap_or("").to_owned()
            }
            "run_shell" | "start_process" => args["command"]
                .as_str()
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("")
                .to_owned(),
            "process_output" | "stop_process" => args["id"]
                .as_u64()
                .map(|id| format!("#{id}"))
                .unwrap_or_default(),
            "grep_search" => args["pattern"].as_str().unwrap_or("").to_owned(),
            "find_files" => args["pattern"].as_str().unwrap_or("*").to_owned(),
            "find_symbol" | "find_references" => args["name"].as_str().unwrap_or("").to_owned(),
            "web_fetch" | "browser_fetch" => args["url"].as_str().unwrap_or("").to_owned(),
            "browser_control" => args["action"].as_str().unwrap_or("").to_owned(),
            "spawn_agent" => args["label"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("worker")
                .to_owned(),
            "resume_agent" => {
                let label = self
                    .subagent
                    .as_ref()
                    .map(|m| m.label.as_str())
                    .filter(|s| !s.is_empty())
                    .or_else(|| args["agent_id"].as_str().filter(|s| !s.is_empty()))
                    .unwrap_or("worker");
                format!("resume {label}")
            }
            _ => args["path"]
                .as_str()
                .or_else(|| args["command"].as_str())
                .or_else(|| args["url"].as_str())
                .or_else(|| args["query"].as_str())
                .or_else(|| args["pattern"].as_str())
                .or_else(|| args["name"].as_str())
                .or_else(|| args["label"].as_str())
                .unwrap_or("")
                .to_owned(),
        }
    }

    /// Compact key call-option suffix shown on left list rows and feed headers
    /// (e.g., `:100-250` for `read_file`, ` (all)` for `edit_file`, ` (body)` for `find_symbol`).
    pub(super) fn compact_option_suffix(&self) -> String {
        let args = &self.args;
        match self.tool.as_str() {
            "read_file" => {
                if let Some(parsed) = self.output.as_deref().and_then(parse_read_file_header) {
                    return format!(":{}-{}", parsed.start, parsed.end);
                }
                match (args["start_line"].as_u64(), args["end_line"].as_u64()) {
                    (Some(s), Some(e)) => format!(":{s}-{e}"),
                    (Some(s), None) => format!(":{s}-"),
                    (None, Some(e)) => format!(":1-{e}"),
                    (None, None) => ":1-500".into(),
                }
            }
            "edit_file" => {
                if args["replace_all"].as_bool() == Some(true) {
                    " (all)".into()
                } else {
                    String::new()
                }
            }
            "grep_search" => {
                let mut opts = Vec::new();
                if let Some(p) = args["path"].as_str().filter(|s| !s.is_empty() && *s != ".") {
                    opts.push(format!("in {p}"));
                }
                if let Some(g) = args["glob"].as_str().filter(|s| !s.is_empty()) {
                    opts.push(g.to_owned());
                }
                if let Some(mode) = args["output_mode"]
                    .as_str()
                    .filter(|m| !m.is_empty() && *m != "content")
                {
                    opts.push(match mode {
                        "files_with_matches" => "files".into(),
                        other => other.to_owned(),
                    });
                }
                if opts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", opts.join(", "))
                }
            }
            "find_files" => args["dir"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|d| format!(" in {d}"))
                .unwrap_or_default(),
            "find_symbol" => {
                let mut opts = Vec::new();
                if let Some(p) = args["path"].as_str().filter(|s| !s.is_empty() && *s != ".") {
                    opts.push(format!("in {p}"));
                }
                if args["include_body"].as_bool() == Some(true) {
                    opts.push("body".into());
                }
                if opts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", opts.join(", "))
                }
            }
            "find_references" => {
                let mut opts = Vec::new();
                if let Some(p) = args["path"].as_str().filter(|s| !s.is_empty() && *s != ".") {
                    opts.push(format!("in {p}"));
                }
                if args["include_tests"].as_bool() == Some(true) {
                    opts.push("+tests".into());
                }
                if opts.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", opts.join(", "))
                }
            }
            "run_shell" | "start_process" => args["cwd"]
                .as_str()
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|cwd| format!(" (cwd={cwd})"))
                .unwrap_or_default(),
            "process_output" => args["wait_secs"]
                .as_u64()
                .filter(|&w| w > 0)
                .map(|w| format!(" (wait={w}s)"))
                .unwrap_or_default(),
            "web_fetch" | "browser_fetch" => {
                if args["format"].as_str() == Some("raw") {
                    " (raw)".into()
                } else {
                    String::new()
                }
            }
            "browser_control" => {
                let detail = args["url"]
                    .as_str()
                    .or_else(|| args["ref"].as_str())
                    .or_else(|| args["selector"].as_str())
                    .or_else(|| args["key"].as_str())
                    .or_else(|| args["text"].as_str())
                    .filter(|s| !s.is_empty());
                detail
                    .map(|d| format!(" {}", clip(d, 24)))
                    .unwrap_or_default()
            }
            "spawn_agent" => match crate::tools::SubagentMode::parse_from_json(args) {
                Some(mode) => {
                    let scope_suffix = format_scope_inline(args);
                    if scope_suffix.is_empty() {
                        format!(" ({})", mode.as_str())
                    } else {
                        format!(" ({} · {scope_suffix})", mode.as_str())
                    }
                }
                None => " (invalid)".into(),
            },
            "resume_agent" => self
                .subagent
                .as_ref()
                .map(|m| m.mode.as_str())
                .filter(|s| !s.is_empty())
                .map(|m| format!(" ({m})"))
                .unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// Descriptive line-range label for `read_file` in Inspector headers & body.
    fn read_file_range_label(&self) -> Option<String> {
        if self.tool != "read_file" {
            return None;
        }
        if let Some(parsed) = self.output.as_deref().and_then(parse_read_file_header) {
            return Some(format!(
                "lines {}..={} of {}",
                parsed.start, parsed.end, parsed.total
            ));
        }
        Some(
            match (
                self.args["start_line"].as_u64(),
                self.args["end_line"].as_u64(),
            ) {
                (Some(s), Some(e)) => format!("lines {s}..={e}"),
                (Some(s), None) => format!("lines {s}.. (up to +500)"),
                (None, Some(e)) => format!("lines 1..={e}"),
                (None, None) => "lines 1..=500 (default)".into(),
            },
        )
    }

    fn elapsed_display(&self) -> Option<String> {
        if let Some(ms) = self.elapsed_ms {
            return Some(format_elapsed_ms(ms));
        }
        if self.status == ToolStatus::Running {
            if let Some(started) = self.started_at {
                return Some(format_elapsed_ms(started.elapsed().as_millis() as u64));
            }
        }
        None
    }

    fn prune_heavy_payload(&mut self) -> usize {
        let before = self.estimated_payload_bytes();
        self.live_chunks.clear();
        self.live_bytes = 0;
        self.output = None;
        self.args = compact_args_for_retention(&self.args);
        for child in &mut self.children {
            child.prune_heavy_payload();
        }
        self.payload_state = if self.timeline_item_id.is_some() {
            PayloadState::Pruned
        } else {
            PayloadState::PermanentlyPruned
        };
        self.rev = self.rev.wrapping_add(1);
        before.saturating_sub(self.estimated_payload_bytes())
    }
}

fn format_scope_inline(args: &Value) -> String {
    let Some(arr) = args.get("scope").and_then(Value::as_array) else {
        return String::new();
    };
    let entries: Vec<&str> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if entries.is_empty() {
        String::new()
    } else {
        clip(&entries.join(", "), 28)
    }
}

fn compact_args_for_retention(args: &Value) -> Value {
    const KEEP: &[&str] = &[
        "path",
        "dir",
        "command",
        "url",
        "pattern",
        "name",
        "label",
        "action",
        "id",
        "agent_id",
        "mode",
        "scope",
        "replace_all",
        "query",
        "cwd",
        "glob",
        "output_mode",
        "symbol",
        "start_line",
        "end_line",
        "include_body",
        "include_tests",
        "max_results",
        "timeout_secs",
        "format",
    ];
    let Some(map) = args.as_object() else {
        return json!({});
    };
    let mut out = serde_json::Map::new();
    for &key in KEEP {
        let Some(val) = map.get(key) else {
            continue;
        };
        let compacted = match val {
            Value::String(s) => Value::String(clip_utf8_bytes(s, 256)),
            Value::Array(arr) if key == "scope" => Value::Array(
                arr.iter()
                    .take(16)
                    .filter_map(Value::as_str)
                    .map(|s| Value::String(clip_utf8_bytes(s, 128)))
                    .collect(),
            ),
            Value::Bool(_) | Value::Number(_) | Value::Null => val.clone(),
            _ => continue,
        };
        out.insert(key.to_owned(), compacted);
    }
    Value::Object(out)
}

fn clip_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn format_elapsed_ms(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else {
        format!("{:.1}s", ms as f64 / 1000.0)
    }
}

#[derive(Clone, Debug)]
pub(super) struct ThoughtActivity {
    pub step: usize,
    pub status: ToolStatus,
    pub availability: ThoughtStatus,
    pub started_at: Option<Instant>,
    pub elapsed_ms: Option<u64>,
    pub blocks: Vec<ThoughtBlock>,
    pub plain_chars: u64,
    pub redacted_count: u32,
    pub redacted_bytes: u64,
    pub tokens: Option<u64>,
    pub live_bytes: usize,
    pub live_capped: bool,
    pub rev: u64,
}

impl ThoughtActivity {
    pub(super) fn from_step_thought(step: usize, thought: &StepThought, thinking_ms: u64) -> Self {
        Self {
            step,
            status: ToolStatus::Done(true),
            availability: thought.status,
            started_at: None,
            elapsed_ms: (thinking_ms > 0).then_some(thinking_ms),
            blocks: thought.blocks.clone(),
            plain_chars: thought.plain_chars,
            redacted_count: thought.redacted_count,
            redacted_bytes: thought.redacted_bytes,
            tokens: thought.tokens,
            live_bytes: 0,
            live_capped: false,
            rev: 1,
        }
    }

    pub(super) fn estimated_payload_bytes(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| match b {
                ThoughtBlock::Plain { text, signature } => {
                    text.len() + signature.as_ref().map_or(0, String::len)
                }
                ThoughtBlock::Redacted { data } => data.len(),
            })
            .sum()
    }

    pub(super) fn elapsed_ms_live(&self) -> u64 {
        self.elapsed_ms.unwrap_or_else(|| {
            if self.status == ToolStatus::Running {
                self.started_at
                    .map_or(0, |s| s.elapsed().as_millis() as u64)
            } else {
                0
            }
        })
    }

    pub(super) fn elapsed_display(&self) -> Option<String> {
        let ms = self.elapsed_ms_live();
        if ms > 0 || self.elapsed_ms.is_some() || self.status == ToolStatus::Running {
            Some(format_elapsed_ms(ms))
        } else {
            None
        }
    }

    pub(super) fn compact_metrics(&self) -> String {
        let mut parts = Vec::new();
        if let Some(el) = self.elapsed_display() {
            parts.push(el);
        }
        if let Some(t) = self.tokens.filter(|&v| v > 0) {
            parts.push(format!("{t}t"));
        } else if self.plain_chars > 0 {
            if self.plain_chars >= 1000 {
                parts.push(format!("{:.1}k chars", self.plain_chars as f64 / 1000.0));
            } else {
                parts.push(format!("{}c", self.plain_chars));
            }
        }
        if self.redacted_count > 0 {
            if self.plain_chars > 0 {
                parts.push(format!("(+{} redacted)", self.redacted_count));
            } else {
                parts.push(format!("{} redacted", self.redacted_count));
            }
        }
        parts.join(" · ")
    }

    pub(super) fn latest_plain_line(&self) -> Option<&str> {
        for block in self.blocks.iter().rev() {
            if let ThoughtBlock::Plain { text, .. } = block {
                for line in text.lines().rev() {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed);
                    }
                }
            }
        }
        None
    }

    fn prune_heavy_payload(&mut self) -> usize {
        let before = self.estimated_payload_bytes();
        self.blocks.clear();
        if self.availability == ThoughtStatus::Available {
            self.availability = ThoughtStatus::Pruned;
        }
        self.rev = self.rev.wrapping_add(1);
        before
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub(super) enum ActivityItem {
    Thought(ThoughtActivity),
    Tool(ToolItem),
}

impl ActivityItem {
    pub(super) fn is_thought(&self) -> bool {
        matches!(self, Self::Thought(_))
    }

    pub(super) fn is_tool(&self) -> bool {
        matches!(self, Self::Tool(_))
    }

    pub(super) fn as_tool(&self) -> Option<&ToolItem> {
        match self {
            Self::Tool(t) => Some(t),
            Self::Thought(_) => None,
        }
    }

    pub(super) fn as_tool_mut(&mut self) -> Option<&mut ToolItem> {
        match self {
            Self::Tool(t) => Some(t),
            Self::Thought(_) => None,
        }
    }

    pub(super) fn as_thought(&self) -> Option<&ThoughtActivity> {
        match self {
            Self::Thought(t) => Some(t),
            Self::Tool(_) => None,
        }
    }

    pub(super) fn as_thought_mut(&mut self) -> Option<&mut ThoughtActivity> {
        match self {
            Self::Thought(t) => Some(t),
            Self::Tool(_) => None,
        }
    }

    pub(super) fn step(&self) -> usize {
        match self {
            Self::Thought(t) => t.step,
            Self::Tool(t) => t.step,
        }
    }

    pub(super) fn status(&self) -> ToolStatus {
        match self {
            Self::Thought(t) => t.status,
            Self::Tool(t) => t.status,
        }
    }

    pub(super) fn rev(&self) -> u64 {
        match self {
            Self::Thought(t) => t.rev,
            Self::Tool(t) => t.rev,
        }
    }

    pub(super) fn estimated_payload_bytes(&self) -> usize {
        match self {
            Self::Thought(t) => t.estimated_payload_bytes(),
            Self::Tool(t) => t.estimated_payload_bytes(),
        }
    }

    pub(super) fn elapsed_ms_live(&self) -> u64 {
        match self {
            Self::Thought(t) => t.elapsed_ms_live(),
            Self::Tool(t) => t.elapsed_ms.unwrap_or_else(|| {
                if t.status == ToolStatus::Running {
                    t.started_at.map_or(0, |s| s.elapsed().as_millis() as u64)
                } else {
                    0
                }
            }),
        }
    }

    fn prune_heavy_payload(&mut self) -> usize {
        match self {
            Self::Thought(t) => t.prune_heavy_payload(),
            Self::Tool(t) => t.prune_heavy_payload(),
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct ToolBlock {
    pub id: BlockId,
    pub items: Vec<ActivityItem>,
    pub selected: SelectionPath,
    pub follow_tool: bool,
    pub scroll_from_bottom: usize,
    pub active: bool,
    pub collapsed: bool,
    pub expanded_override: Option<bool>,
    pub pruned: bool,
}

impl ToolBlock {
    pub(super) fn has_tools(&self) -> bool {
        self.items.iter().any(ActivityItem::is_tool)
    }

    pub(super) fn has_thoughts(&self) -> bool {
        self.items.iter().any(ActivityItem::is_thought)
    }

    pub(super) fn is_standalone_thought(&self) -> bool {
        !self.has_tools() && self.has_thoughts()
    }

    pub(super) fn is_collapsed(&self) -> bool {
        if self.is_standalone_thought() {
            return match self.expanded_override {
                Some(expanded) => !expanded,
                None => true,
            };
        }
        if self.active {
            return false;
        }
        match self.expanded_override {
            Some(expanded) => !expanded,
            None => self.collapsed,
        }
    }

    pub(super) fn selected_item(&self) -> Option<&ActivityItem> {
        self.items
            .get(self.selected.item)
            .or_else(|| self.items.last())
    }

    /// Returns `(parent_item, optional_selected_child)` for the current `SelectionPath`.
    pub(super) fn selected_entry(&self) -> Option<(&ActivityItem, Option<&ActivityItem>)> {
        let parent = self.selected_item()?;
        let child = self
            .selected
            .child
            .and_then(|cidx| parent.as_tool().and_then(|t| t.children.get(cidx)));
        Some((parent, child))
    }

    /// Single source of truth for visible tree traversal order (parents + expanded children).
    pub(super) fn visible_paths(
        &self,
        thoughts_cfg: ThoughtsConfig,
        zoom_mode: bool,
    ) -> Vec<SelectionPath> {
        let mut paths = Vec::new();
        for (idx, entry) in self.items.iter().enumerate() {
            if thoughts_cfg.display == ThoughtsDisplayMode::Off && entry.is_thought() {
                continue;
            }
            paths.push(SelectionPath::item(idx));
            if let Some(tool) = entry.as_tool() {
                if tool.is_tree_expanded() {
                    let (vis_children, _) = tool.visible_child_indices(thoughts_cfg, zoom_mode);
                    for cidx in vis_children {
                        paths.push(SelectionPath::child(idx, cidx));
                    }
                }
            }
        }
        paths
    }

    pub(super) fn step_range_label(&self) -> String {
        let mut min_step = usize::MAX;
        let mut max_step = 0usize;
        for item in &self.items {
            let s = item.step();
            if s > 0 {
                min_step = min_step.min(s);
                max_step = max_step.max(s);
            }
        }
        let prefix = if self.has_thoughts() {
            "Activity"
        } else {
            "Tools"
        };
        if min_step == usize::MAX {
            prefix.into()
        } else if min_step == max_step {
            format!("{prefix} · step {min_step}")
        } else {
            format!("{prefix} · step {min_step}..{max_step}")
        }
    }

    pub(super) fn total_elapsed_ms(&self) -> u64 {
        self.items.iter().map(ActivityItem::elapsed_ms_live).sum()
    }

    pub(super) fn plain_summary(&self) -> String {
        if self.is_standalone_thought() {
            if let Some(t) = self.items.iter().find_map(ActivityItem::as_thought) {
                let m = t.compact_metrics();
                return if m.is_empty() {
                    "[thought]".into()
                } else {
                    format!("[thought] {m}")
                };
            }
        }
        let count = self.items.len();
        let names: Vec<String> = self
            .items
            .iter()
            .take(4)
            .map(|item| match item {
                ActivityItem::Thought(t) => format!("thought(s{})", t.step),
                ActivityItem::Tool(i) => {
                    let t = i.target_summary();
                    if t.is_empty() {
                        i.tool.clone()
                    } else {
                        format!("{} {}", i.tool, clip(&t, 40))
                    }
                }
            })
            .collect();
        let suffix = if count > 4 {
            format!(" (+{} more)", count - 4)
        } else {
            String::new()
        };
        format!("[tools:{count}] {}{suffix}", names.join(", "))
    }

    pub(super) fn collapsed_label(&self) -> String {
        let tool_n = self.items.iter().filter(|i| i.is_tool()).count();
        let thought_n = self.items.iter().filter(|i| i.is_thought()).count();
        let elapsed = format_elapsed_ms(self.total_elapsed_ms());
        if thought_n > 0 && tool_n > 0 {
            let noun = if tool_n == 1 { "tool" } else { "tools" };
            format!("▸ {tool_n} {noun} · {thought_n} thought · {elapsed} · click or ←/→")
        } else {
            let n = self.items.len();
            let noun = if n == 1 { "tool" } else { "tools" };
            format!("▸ {n} {noun} · {elapsed} · click or ←/→")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InspectorBadgeAction {
    ToggleFollow,
    JumpToBottom,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BlockRowKind {
    CollapsedHeader,
    Header,
    ToolItem(usize),
    ChildItem(usize, usize),
    ChildOverflow(usize),
    Preview,
    ApprovalFooter,
    Padding,
    BottomBorder,
}

#[derive(Clone, Debug)]
pub(super) struct RenderedBlockLeft {
    pub lines: Vec<markdown::Line>,
    pub row_kinds: Vec<BlockRowKind>,
    pub has_bottom_border: bool,
}

/// Pure geometry + scroll metadata for a painted Inspector pane (Side, Zoom, or Inline).
/// Holds zero `Vec<markdown::Line>` snapshots; selection snapshots are generated on demand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct InspectorPaneMeta {
    pub block_id: BlockId,
    pub rect: Rect,
    pub header_rows: u16,
    pub body_rows: usize,
    pub total_lines: usize,
}

/// Lightweight geometry metadata for a visible `ToolBlock` painted inside `Transcript`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct InlineBlockMeta {
    pub block_id: BlockId,
    pub vis_row_start: u16,
    pub vis_row_end: u16,
    pub left_col_start: u16,
    pub left_col_end: u16,
    pub divider_x: Option<u16>,
    pub inspector: Option<InspectorPaneMeta>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DetailCacheKey {
    block_id: BlockId,
    /// `None` = continuous live feed (`follow_tool && items.len() > 1`); `Some(path)` = single item or child.
    selected: Option<SelectionPath>,
    item_rev: u64,
    inner_width: usize,
    zoom_mode: bool,
}

#[derive(Default)]
struct DetailCache {
    key: Option<DetailCacheKey>,
    highlight_rev: u64,
    had_pending: bool,
    lines: Rc<Vec<markdown::Line>>,
}

type ItemCacheEntry = (u64, usize, bool, u64, bool, Rc<Vec<markdown::Line>>);

pub(super) struct ToolBlockStore {
    blocks: HashMap<BlockId, ToolBlock>,
    order: Vec<BlockId>,
    next_id: u64,
    /// Minimum `BlockId.0` belonging to the current live turn (prevents `attach_timeline_item`
    /// from mis-matching unattached tools left over from an earlier failed turn).
    turn_min_block_id: u64,
    active_block: Option<BlockId>,
    focused: Option<BlockId>,
    layout_rev: u64,
    content_rev: u64,
    payload_bytes: usize,
    max_payload_bytes: usize,
    detail_cache: RefCell<DetailCache>,
    /// Per-item wrapped-lines cache keyed by `(block_id, path) -> (item_rev, width, hl_rev, had_pending, lines)`.
    /// Prevents re-wrapping completed earlier tools on every live `tool_output_chunk` in Feed mode.
    item_detail_cache: RefCell<HashMap<(BlockId, SelectionPath), ItemCacheEntry>>,
    #[cfg(test)]
    detail_cache_hits: Cell<u64>,
    #[cfg(test)]
    detail_cache_misses: Cell<u64>,
    #[cfg(test)]
    item_wrap_count: Cell<u64>,
}

impl Default for ToolBlockStore {
    fn default() -> Self {
        Self {
            blocks: HashMap::new(),
            order: Vec::new(),
            next_id: 1,
            turn_min_block_id: 0,
            active_block: None,
            focused: None,
            layout_rev: 0,
            content_rev: 0,
            payload_bytes: 0,
            max_payload_bytes: MAX_PAYLOAD_BYTES,
            detail_cache: RefCell::new(DetailCache::default()),
            item_detail_cache: RefCell::new(HashMap::new()),
            #[cfg(test)]
            detail_cache_hits: Cell::new(0),
            #[cfg(test)]
            detail_cache_misses: Cell::new(0),
            #[cfg(test)]
            item_wrap_count: Cell::new(0),
        }
    }
}

impl ToolBlockStore {
    pub(super) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    #[cfg(test)]
    pub(super) fn block_ids(&self) -> &[BlockId] {
        &self.order
    }

    /// Marks the boundary of a newly started live turn so `attach_timeline_item`
    /// only matches blocks created in this turn.
    pub(super) fn mark_turn_boundary(&mut self) {
        self.turn_min_block_id = self.next_id;
    }

    pub(super) fn has_any_tools(&self) -> bool {
        self.blocks.values().any(ToolBlock::has_tools)
    }

    pub(super) fn layout_rev(&self) -> u64 {
        self.layout_rev
    }

    pub(super) fn content_rev(&self) -> u64 {
        self.content_rev
    }

    pub(super) fn focused_id(&self) -> Option<BlockId> {
        self.focused
            .filter(|id| self.blocks.contains_key(id))
            .or(self.active_block.filter(|id| self.blocks.contains_key(id)))
            .or_else(|| self.order.last().copied())
    }

    pub(super) fn get(&self, id: BlockId) -> Option<&ToolBlock> {
        self.blocks.get(&id)
    }

    pub(super) fn active_block(&self) -> Option<&ToolBlock> {
        self.active_block.and_then(|id| self.blocks.get(&id))
    }

    pub(super) fn focused_block(&self) -> Option<&ToolBlock> {
        self.focused_id().and_then(|id| self.blocks.get(&id))
    }

    pub(super) fn set_focused(&mut self, id: BlockId) {
        if self.blocks.contains_key(&id) {
            self.focused = Some(id);
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn bump_layout_rev(&mut self) {
        self.layout_rev = self.layout_rev.wrapping_add(1);
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    pub(super) fn has_running_tools(&self) -> bool {
        self.active_block
            .and_then(|id| self.blocks.get(&id))
            .is_some_and(|block| {
                block.items.iter().any(|item| {
                    item.status() == ToolStatus::Running
                        || item.as_tool().is_some_and(|t| {
                            t.children.iter().any(|c| c.status() == ToolStatus::Running)
                        })
                })
            })
    }

    fn find_subagent_parent_pos(
        &self,
        parent_call_id: &str,
        subagent_id: Option<&str>,
    ) -> Option<(BlockId, usize)> {
        let ids: Vec<BlockId> = self
            .active_block
            .into_iter()
            .chain(self.order.iter().rev().copied())
            .filter(|id| id.0 >= self.turn_min_block_id)
            .collect();
        if !parent_call_id.is_empty() {
            for &bid in &ids {
                if let Some(block) = self.blocks.get(&bid) {
                    if let Some(pos) = block.items.iter().rposition(|entry| {
                        entry
                            .as_tool()
                            .is_some_and(|t| t.call_id.as_deref() == Some(parent_call_id))
                    }) {
                        return Some((bid, pos));
                    }
                }
            }
        }
        if let Some(sid) = subagent_id.filter(|s| !s.is_empty()) {
            for &bid in &ids {
                if let Some(block) = self.blocks.get(&bid) {
                    if let Some(pos) = block.items.iter().rposition(|entry| {
                        entry.as_tool().is_some_and(|t| {
                            t.subagent.as_ref().is_some_and(|m| m.subagent_id == sid)
                        })
                    }) {
                        return Some((bid, pos));
                    }
                }
            }
        }
        None
    }

    pub(super) fn on_thought_delta(
        &mut self,
        step: usize,
        block_index: usize,
        text: &str,
        parent_call_id: Option<&str>,
        follow_default: bool,
    ) -> BlockId {
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let mut added_bytes = 0usize;
                let mut grew_layout = false;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        let cpos = parent
                            .children
                            .iter()
                            .rposition(|item| {
                                item.as_thought().is_some_and(|t| {
                                    t.step == step && t.status == ToolStatus::Running
                                })
                            })
                            .unwrap_or_else(|| {
                                grew_layout = true;
                                parent.children.push(ActivityItem::Thought(ThoughtActivity {
                                    step,
                                    status: ToolStatus::Running,
                                    availability: ThoughtStatus::Available,
                                    started_at: Some(Instant::now()),
                                    elapsed_ms: None,
                                    blocks: Vec::new(),
                                    plain_chars: 0,
                                    redacted_count: 0,
                                    redacted_bytes: 0,
                                    tokens: None,
                                    live_bytes: 0,
                                    live_capped: false,
                                    rev: 1,
                                }));
                                parent.children.len() - 1
                            });
                        if let Some(thought) = parent.children[cpos].as_thought_mut() {
                            thought.plain_chars = thought
                                .plain_chars
                                .saturating_add(text.chars().count() as u64);
                            if thought.live_bytes < MAX_LIVE_BYTES {
                                let remaining = MAX_LIVE_BYTES - thought.live_bytes;
                                let slice = if text.len() <= remaining {
                                    text.to_owned()
                                } else {
                                    thought.live_capped = true;
                                    clip_utf8_bytes(text, remaining)
                                };
                                if !slice.is_empty() {
                                    added_bytes = slice.len();
                                    thought.live_bytes += slice.len();
                                    let _ = block_index;
                                    match thought.blocks.last_mut() {
                                        Some(ThoughtBlock::Plain { text: existing, .. }) => {
                                            existing.push_str(&slice);
                                        }
                                        _ => {
                                            thought.blocks.push(ThoughtBlock::plain(slice));
                                        }
                                    }
                                }
                            } else {
                                thought.live_capped = true;
                            }
                            thought.rev = thought.rev.wrapping_add(1);
                        }
                        parent.rev = parent.rev.wrapping_add(1);
                    }
                }
                self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
                if grew_layout && Some(block_id) != self.active_block {
                    self.layout_rev = self.layout_rev.wrapping_add(1);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
                self.enforce_payload_budget(None);
                return block_id;
            }
        }
        let block_id = self.ensure_active_block(follow_default);
        let mut added_bytes = 0usize;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let pos = block
                .items
                .iter()
                .rposition(|item| {
                    item.as_thought()
                        .is_some_and(|t| t.step == step && t.status == ToolStatus::Running)
                })
                .unwrap_or_else(|| {
                    block.items.push(ActivityItem::Thought(ThoughtActivity {
                        step,
                        status: ToolStatus::Running,
                        availability: ThoughtStatus::Available,
                        started_at: Some(Instant::now()),
                        elapsed_ms: None,
                        blocks: Vec::new(),
                        plain_chars: 0,
                        redacted_count: 0,
                        redacted_bytes: 0,
                        tokens: None,
                        live_bytes: 0,
                        live_capped: false,
                        rev: 1,
                    }));
                    block.items.len() - 1
                });
            if let Some(thought) = block.items[pos].as_thought_mut() {
                thought.plain_chars = thought
                    .plain_chars
                    .saturating_add(text.chars().count() as u64);
                if thought.live_bytes < MAX_LIVE_BYTES {
                    let remaining = MAX_LIVE_BYTES - thought.live_bytes;
                    let slice = if text.len() <= remaining {
                        text.to_owned()
                    } else {
                        thought.live_capped = true;
                        clip_utf8_bytes(text, remaining)
                    };
                    if !slice.is_empty() {
                        added_bytes = slice.len();
                        thought.live_bytes += slice.len();
                        let _ = block_index;
                        match thought.blocks.last_mut() {
                            Some(ThoughtBlock::Plain { text: existing, .. }) => {
                                existing.push_str(&slice);
                            }
                            _ => {
                                thought.blocks.push(ThoughtBlock::plain(slice));
                            }
                        }
                    }
                } else {
                    thought.live_capped = true;
                }
                thought.rev = thought.rev.wrapping_add(1);
            }
            if block.follow_tool {
                block.selected = SelectionPath::item(pos);
                block.scroll_from_bottom = 0;
            }
        }
        self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
        if follow_default || self.focused.is_none() {
            self.focused = Some(block_id);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        self.enforce_payload_budget(None);
        block_id
    }

    pub(super) fn on_thought_redacted(
        &mut self,
        step: usize,
        _block_index: usize,
        bytes: usize,
        parent_call_id: Option<&str>,
        follow_default: bool,
    ) -> BlockId {
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let mut grew_layout = false;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        let cpos = parent
                            .children
                            .iter()
                            .rposition(|item| {
                                item.as_thought().is_some_and(|t| {
                                    t.step == step && t.status == ToolStatus::Running
                                })
                            })
                            .unwrap_or_else(|| {
                                grew_layout = true;
                                parent.children.push(ActivityItem::Thought(ThoughtActivity {
                                    step,
                                    status: ToolStatus::Running,
                                    availability: ThoughtStatus::Available,
                                    started_at: Some(Instant::now()),
                                    elapsed_ms: None,
                                    blocks: Vec::new(),
                                    plain_chars: 0,
                                    redacted_count: 0,
                                    redacted_bytes: 0,
                                    tokens: None,
                                    live_bytes: 0,
                                    live_capped: false,
                                    rev: 1,
                                }));
                                parent.children.len() - 1
                            });
                        if let Some(thought) = parent.children[cpos].as_thought_mut() {
                            thought.redacted_count = thought.redacted_count.saturating_add(1);
                            thought.redacted_bytes =
                                thought.redacted_bytes.saturating_add(bytes as u64);
                            thought.blocks.push(ThoughtBlock::Redacted {
                                data: format!("({bytes} bytes encrypted by provider)"),
                            });
                            thought.rev = thought.rev.wrapping_add(1);
                        }
                        parent.rev = parent.rev.wrapping_add(1);
                    }
                }
                if grew_layout && Some(block_id) != self.active_block {
                    self.layout_rev = self.layout_rev.wrapping_add(1);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
                return block_id;
            }
        }
        let block_id = self.ensure_active_block(follow_default);
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let pos = block
                .items
                .iter()
                .rposition(|item| {
                    item.as_thought()
                        .is_some_and(|t| t.step == step && t.status == ToolStatus::Running)
                })
                .unwrap_or_else(|| {
                    block.items.push(ActivityItem::Thought(ThoughtActivity {
                        step,
                        status: ToolStatus::Running,
                        availability: ThoughtStatus::Available,
                        started_at: Some(Instant::now()),
                        elapsed_ms: None,
                        blocks: Vec::new(),
                        plain_chars: 0,
                        redacted_count: 0,
                        redacted_bytes: 0,
                        tokens: None,
                        live_bytes: 0,
                        live_capped: false,
                        rev: 1,
                    }));
                    block.items.len() - 1
                });
            if let Some(thought) = block.items[pos].as_thought_mut() {
                thought.redacted_count = thought.redacted_count.saturating_add(1);
                thought.redacted_bytes = thought.redacted_bytes.saturating_add(bytes as u64);
                thought.blocks.push(ThoughtBlock::Redacted {
                    data: format!("({bytes} bytes encrypted by provider)"),
                });
                thought.rev = thought.rev.wrapping_add(1);
            }
            if block.follow_tool {
                block.selected = SelectionPath::item(pos);
                block.scroll_from_bottom = 0;
            }
        }
        if follow_default || self.focused.is_none() {
            self.focused = Some(block_id);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        block_id
    }

    pub(super) fn finish_active_thought(&mut self, tokens: Option<u64>) {
        let Some(block_id) = self.active_block else {
            return;
        };
        let mut changed = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            for item in &mut block.items {
                if let Some(thought) = item.as_thought_mut() {
                    if thought.status == ToolStatus::Running {
                        thought.status = ToolStatus::Done(true);
                        thought.elapsed_ms = thought
                            .started_at
                            .map(|s| s.elapsed().as_millis() as u64)
                            .or(thought.elapsed_ms);
                        if let Some(t) = tokens.filter(|&v| v > 0) {
                            thought.tokens = Some(t);
                        }
                        thought.rev = thought.rev.wrapping_add(1);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn latest_active_thought_hint(&self) -> Option<String> {
        let block = self.active_block()?;
        let thought = block.items.iter().rev().find_map(|item| {
            item.as_thought()
                .filter(|t| t.status == ToolStatus::Running)
        })?;
        let metrics = thought.compact_metrics();
        if let Some(line) = thought.latest_plain_line() {
            if metrics.is_empty() {
                Some(format!("Thinking · {}", clip(line, 64)))
            } else {
                Some(format!("Thinking · {metrics} · {}", clip(line, 56)))
            }
        } else if thought.redacted_count > 0 {
            Some(format!(
                "Thinking (redacted · {} block{}) · {}",
                thought.redacted_count,
                if thought.redacted_count == 1 { "" } else { "s" },
                thought.elapsed_display().unwrap_or_default()
            ))
        } else if !metrics.is_empty() {
            Some(format!("Thinking · {metrics}"))
        } else {
            Some("Thinking...".into())
        }
    }

    pub(super) fn toggle_latest_thought(&mut self) -> bool {
        let target_id = self
            .focused
            .filter(|id| self.blocks.get(id).is_some_and(ToolBlock::has_thoughts))
            .or_else(|| {
                self.active_block
                    .filter(|id| self.blocks.get(id).is_some_and(ToolBlock::has_thoughts))
            })
            .or_else(|| {
                self.order
                    .iter()
                    .rev()
                    .copied()
                    .find(|id| self.blocks.get(id).is_some_and(ToolBlock::has_thoughts))
            });
        let Some(id) = target_id else {
            return false;
        };
        self.toggle_collapse(id);
        true
    }

    pub(super) fn clear_standalone_thought_overrides(&mut self) {
        let mut changed = false;
        for block in self.blocks.values_mut() {
            if block.is_standalone_thought() && block.expanded_override.is_some() {
                block.expanded_override = None;
                changed = true;
            }
        }
        if changed {
            self.bump_layout_rev();
        }
    }

    pub(super) fn clear(&mut self) {
        self.blocks.clear();
        self.order.clear();
        self.turn_min_block_id = 0;
        self.active_block = None;
        self.focused = None;
        self.payload_bytes = 0;
        self.layout_rev = self.layout_rev.wrapping_add(1);
        self.content_rev = self.content_rev.wrapping_add(1);
        let mut cache = self.detail_cache.borrow_mut();
        cache.key = None;
        cache.lines = Rc::new(Vec::new());
        self.item_detail_cache.borrow_mut().clear();
    }

    pub(super) fn ensure_active_block(&mut self, follow_default: bool) -> BlockId {
        if let Some(id) = self.active_block {
            if self.blocks.contains_key(&id) {
                return id;
            }
        }
        let id = BlockId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let block = ToolBlock {
            id,
            items: Vec::new(),
            selected: SelectionPath::default(),
            follow_tool: follow_default,
            scroll_from_bottom: 0,
            active: true,
            collapsed: false,
            expanded_override: None,
            pruned: false,
        };
        self.blocks.insert(id, block);
        self.order.push(id);
        self.active_block = Some(id);
        if follow_default || self.focused.is_none() {
            self.focused = Some(id);
        }
        // Active blocks render into TranscriptLines::active_tail, never sealed LineCache.items.
        self.content_rev = self.content_rev.wrapping_add(1);
        id
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_approval_requested(
        &mut self,
        approval_id: String,
        step: usize,
        calls: &[Value],
        call_indices: &[usize],
        source: Option<String>,
        parent_call_id: Option<&str>,
        follow_default: bool,
    ) -> BlockId {
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let mut added_bytes = 0usize;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        let first_new = parent.children.len();
                        for (i, call) in calls.iter().enumerate() {
                            let tool = call["tool"].as_str().unwrap_or("tool").to_owned();
                            let args = call["args"].clone();
                            let index = call_indices.get(i).copied().unwrap_or(i);
                            let item = ToolItem {
                                step,
                                index,
                                call_id: Some(format!("{pcid}/s{step}_c{index}")),
                                timeline_item_id: None,
                                approval_id: Some(approval_id.clone()),
                                source: source.clone(),
                                tool,
                                args,
                                status: ToolStatus::Pending,
                                started_at: None,
                                elapsed_ms: None,
                                live_chunks: Vec::new(),
                                live_bytes: 0,
                                live_capped: false,
                                output: None,
                                ok: None,
                                summary: None,
                                subagent: None,
                                children: Vec::new(),
                                expanded: None,
                                show_all_children: false,
                                payload_state: PayloadState::Loaded,
                                rev: 1,
                            };
                            added_bytes =
                                added_bytes.saturating_add(item.estimated_payload_bytes());
                            parent.children.push(ActivityItem::Tool(item));
                        }
                        parent.rev = parent.rev.wrapping_add(1);
                        if block.follow_tool && !calls.is_empty() {
                            block.selected = SelectionPath::child(parent_pos, first_new);
                            block.scroll_from_bottom = 0;
                        }
                    }
                }
                self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
                if follow_default || self.focused.is_none() {
                    self.focused = Some(block_id);
                }
                if Some(block_id) != self.active_block {
                    self.layout_rev = self.layout_rev.wrapping_add(1);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
                return block_id;
            }
        }
        let block_id = self.ensure_active_block(follow_default);
        let mut added_bytes = 0usize;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let first_new = block.items.len();
            for (i, call) in calls.iter().enumerate() {
                let tool = call["tool"].as_str().unwrap_or("tool").to_owned();
                let args = call["args"].clone();
                let index = call_indices.get(i).copied().unwrap_or(i);
                let item = ToolItem {
                    step,
                    index,
                    call_id: Some(format!("s{step}_c{index}")),
                    timeline_item_id: None,
                    approval_id: Some(approval_id.clone()),
                    source: source.clone(),
                    tool,
                    args,
                    status: ToolStatus::Pending,
                    started_at: None,
                    elapsed_ms: None,
                    live_chunks: Vec::new(),
                    live_bytes: 0,
                    live_capped: false,
                    output: None,
                    ok: None,
                    summary: None,
                    subagent: None,
                    children: Vec::new(),
                    expanded: None,
                    show_all_children: false,
                    payload_state: PayloadState::Loaded,
                    rev: 1,
                };
                added_bytes = added_bytes.saturating_add(item.estimated_payload_bytes());
                block.items.push(ActivityItem::Tool(item));
            }
            if block.follow_tool && !calls.is_empty() {
                block.selected = SelectionPath::item(first_new);
                block.scroll_from_bottom = 0;
            }
        }
        self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
        if follow_default || self.focused.is_none() {
            self.focused = Some(block_id);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        block_id
    }

    pub(super) fn on_approval_resolved(&mut self, approval_id: &str, approved: bool) {
        let mut changed = false;
        let mut hit_sealed = false;
        let ids: Vec<BlockId> = self
            .active_block
            .into_iter()
            .chain(self.order.iter().rev().copied())
            .collect();
        for id in ids {
            let Some(block) = self.blocks.get_mut(&id) else {
                continue;
            };
            let mut block_hit = false;
            for item in &mut block.items {
                let Some(item) = item.as_tool_mut() else {
                    continue;
                };
                if item.approval_id.as_deref() == Some(approval_id)
                    && item.status == ToolStatus::Pending
                {
                    block_hit = true;
                    if !approved {
                        item.status = ToolStatus::Rejected;
                        item.ok = Some(false);
                        item.rev = item.rev.wrapping_add(1);
                        changed = true;
                    }
                }
                let mut child_changed = false;
                for child in &mut item.children {
                    if let Some(ct) = child.as_tool_mut() {
                        if ct.approval_id.as_deref() == Some(approval_id)
                            && ct.status == ToolStatus::Pending
                        {
                            block_hit = true;
                            if !approved {
                                ct.status = ToolStatus::Rejected;
                                ct.ok = Some(false);
                                ct.rev = ct.rev.wrapping_add(1);
                                child_changed = true;
                            }
                        }
                    }
                }
                if child_changed {
                    item.rev = item.rev.wrapping_add(1);
                    changed = true;
                }
            }
            if block_hit {
                if Some(id) != self.active_block {
                    hit_sealed = true;
                }
                break;
            }
        }
        if changed {
            if hit_sealed {
                self.layout_rev = self.layout_rev.wrapping_add(1);
            }
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    #[cfg(test)]
    pub(super) fn on_tool_started(
        &mut self,
        step: usize,
        index: usize,
        tool: String,
        args: Value,
        follow_default: bool,
    ) -> BlockId {
        self.on_tool_started_with_call_id(
            step,
            index,
            Some(format!("s{step}_c{index}")),
            None,
            tool,
            args,
            follow_default,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_tool_started_with_call_id(
        &mut self,
        step: usize,
        index: usize,
        call_id: Option<String>,
        parent_call_id: Option<&str>,
        tool: String,
        args: Value,
        follow_default: bool,
    ) -> BlockId {
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let child_cid = call_id
                    .filter(|s| !s.is_empty())
                    .or_else(|| Some(format!("{pcid}/s{step}_c{index}")));
                let mut added_bytes = 0usize;
                let mut sub_bytes = 0usize;
                let mut grew_layout = false;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        // Finish any active running child thought in this subagent.
                        for ch in &mut parent.children {
                            if let Some(th) = ch.as_thought_mut() {
                                if th.status == ToolStatus::Running {
                                    th.status = ToolStatus::Done(true);
                                    th.elapsed_ms = th
                                        .started_at
                                        .map(|s| s.elapsed().as_millis() as u64)
                                        .or(th.elapsed_ms);
                                    th.rev = th.rev.wrapping_add(1);
                                }
                            }
                        }
                        let matched_pos = parent
                            .children
                            .iter()
                            .position(|entry| {
                                entry.as_tool().is_some_and(|item| {
                                    item.status == ToolStatus::Pending
                                        && ((child_cid.is_some() && item.call_id == child_cid)
                                            || (item.step == step && item.index == index))
                                })
                            })
                            .or_else(|| {
                                parent.children.iter().position(|entry| {
                                    entry.as_tool().is_some_and(|item| {
                                        item.status == ToolStatus::Pending
                                            && item.step == step
                                            && item.tool == tool
                                            && item.args == args
                                    })
                                })
                            });
                        if let Some(cpos) = matched_pos {
                            let item = parent.children[cpos].as_tool_mut().expect("matched child");
                            sub_bytes = item.estimated_payload_bytes();
                            item.call_id = child_cid;
                            item.status = ToolStatus::Running;
                            item.started_at = Some(Instant::now());
                            item.args = args;
                            item.rev = item.rev.wrapping_add(1);
                            added_bytes = item.estimated_payload_bytes();
                        } else {
                            grew_layout = true;
                            let item = ToolItem {
                                step,
                                index,
                                call_id: child_cid,
                                timeline_item_id: None,
                                approval_id: None,
                                source: None,
                                tool,
                                args,
                                status: ToolStatus::Running,
                                started_at: Some(Instant::now()),
                                elapsed_ms: None,
                                live_chunks: Vec::new(),
                                live_bytes: 0,
                                live_capped: false,
                                output: None,
                                ok: None,
                                summary: None,
                                subagent: None,
                                children: Vec::new(),
                                expanded: None,
                                show_all_children: false,
                                payload_state: PayloadState::Loaded,
                                rev: 1,
                            };
                            added_bytes = item.estimated_payload_bytes();
                            parent.children.push(ActivityItem::Tool(item));
                        }
                        parent.rev = parent.rev.wrapping_add(1);
                        if block.follow_tool {
                            block.selected = SelectionPath::item(parent_pos);
                            block.scroll_from_bottom = 0;
                        }
                    }
                }
                self.payload_bytes = self
                    .payload_bytes
                    .saturating_sub(sub_bytes)
                    .saturating_add(added_bytes);
                if grew_layout && Some(block_id) != self.active_block {
                    self.layout_rev = self.layout_rev.wrapping_add(1);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
                return block_id;
            }
        }
        let call_id = call_id
            .filter(|s| !s.is_empty())
            .or_else(|| Some(format!("s{step}_c{index}")));
        self.finish_active_thought(None);
        let block_id = self.ensure_active_block(follow_default);
        let mut added_bytes = 0usize;
        let mut sub_bytes = 0usize;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let matched_pos = block
                .items
                .iter()
                .position(|entry| {
                    entry.as_tool().is_some_and(|item| {
                        item.source.is_none()
                            && item.status == ToolStatus::Pending
                            && item.step == step
                            && item.index == index
                    })
                })
                .or_else(|| {
                    block.items.iter().position(|entry| {
                        entry.as_tool().is_some_and(|item| {
                            item.source.is_none()
                                && item.status == ToolStatus::Pending
                                && item.step == step
                                && item.tool == tool
                                && item.args == args
                        })
                    })
                });
            let pos = if let Some(pos) = matched_pos {
                let item = block.items[pos].as_tool_mut().expect("matched tool");
                sub_bytes = item.estimated_payload_bytes();
                item.call_id = call_id;
                item.status = ToolStatus::Running;
                item.started_at = Some(Instant::now());
                item.args = args;
                item.rev = item.rev.wrapping_add(1);
                added_bytes = item.estimated_payload_bytes();
                pos
            } else {
                let item = ToolItem {
                    step,
                    index,
                    call_id,
                    timeline_item_id: None,
                    approval_id: None,
                    source: None,
                    tool,
                    args,
                    status: ToolStatus::Running,
                    started_at: Some(Instant::now()),
                    elapsed_ms: None,
                    live_chunks: Vec::new(),
                    live_bytes: 0,
                    live_capped: false,
                    output: None,
                    ok: None,
                    summary: None,
                    subagent: None,
                    children: Vec::new(),
                    expanded: None,
                    show_all_children: false,
                    payload_state: PayloadState::Loaded,
                    rev: 1,
                };
                added_bytes = item.estimated_payload_bytes();
                block.items.push(ActivityItem::Tool(item));
                block.items.len() - 1
            };
            if block.follow_tool {
                block.selected = SelectionPath::item(pos);
                block.scroll_from_bottom = 0;
            }
        }
        self.payload_bytes = self
            .payload_bytes
            .saturating_sub(sub_bytes)
            .saturating_add(added_bytes);
        if follow_default || self.focused.is_none() {
            self.focused = Some(block_id);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        block_id
    }

    pub(super) fn on_tool_output_chunk(
        &mut self,
        step: usize,
        index: usize,
        call_id: &str,
        parent_call_id: Option<&str>,
        stream: OutputStream,
        text: &str,
    ) {
        if text.is_empty() {
            return;
        }
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let mut added_bytes = 0usize;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        let cpos = parent
                            .children
                            .iter()
                            .rposition(|entry| {
                                entry.as_tool().is_some_and(|item| {
                                    (!call_id.is_empty()
                                        && item.call_id.as_deref() == Some(call_id))
                                        || (item.step == step && item.index == index)
                                })
                            })
                            .or_else(|| {
                                parent.children.iter().rposition(|entry| {
                                    entry
                                        .as_tool()
                                        .is_some_and(|item| item.status == ToolStatus::Running)
                                })
                            });
                        if let Some(cpos) = cpos {
                            let item = parent.children[cpos].as_tool_mut().expect("matched child");
                            if append_live_chunk(item, stream, text, &mut added_bytes) {
                                parent.rev = parent.rev.wrapping_add(1);
                                self.content_rev = self.content_rev.wrapping_add(1);
                            }
                        }
                    }
                }
                self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
                self.enforce_payload_budget(None);
                return;
            }
        }
        let Some(block_id) = self.active_block else {
            return;
        };
        let mut added_bytes = 0usize;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let pos = block
                .items
                .iter()
                .rposition(|entry| {
                    entry.as_tool().is_some_and(|item| {
                        item.source.is_none()
                            && ((!call_id.is_empty() && item.call_id.as_deref() == Some(call_id))
                                || (item.step == step && item.index == index))
                    })
                })
                .or_else(|| {
                    block.items.iter().rposition(|entry| {
                        entry.as_tool().is_some_and(|item| {
                            item.source.is_none() && item.status == ToolStatus::Running
                        })
                    })
                });
            if let Some(pos) = pos {
                let item = block.items[pos].as_tool_mut().expect("matched tool");
                if append_live_chunk(item, stream, text, &mut added_bytes) {
                    self.content_rev = self.content_rev.wrapping_add(1);
                }
            }
        }
        self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
        self.enforce_payload_budget(None);
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn on_tool_finished(
        &mut self,
        step: usize,
        index: usize,
        call_id: &str,
        parent_call_id: Option<&str>,
        tool: &str,
        ok: bool,
        output: String,
        output_truncated: bool,
        elapsed_ms: u64,
        summary: Option<String>,
    ) {
        if let Some(pcid) = parent_call_id.filter(|s| !s.is_empty()) {
            if let Some((block_id, parent_pos)) = self.find_subagent_parent_pos(pcid, None) {
                let mut delta_add = 0usize;
                let mut delta_sub = 0usize;
                if let Some(block) = self.blocks.get_mut(&block_id) {
                    if let Some(parent) = block.items[parent_pos].as_tool_mut() {
                        let cpos = parent
                            .children
                            .iter()
                            .rposition(|entry| {
                                entry.as_tool().is_some_and(|item| {
                                    (!call_id.is_empty()
                                        && item.call_id.as_deref() == Some(call_id))
                                        || (item.step == step && item.index == index)
                                })
                            })
                            .or_else(|| {
                                parent.children.iter().rposition(|entry| {
                                    entry.as_tool().is_some_and(|item| {
                                        item.status == ToolStatus::Running && item.tool == tool
                                    })
                                })
                            });
                        if let Some(cpos) = cpos {
                            let item = parent.children[cpos].as_tool_mut().expect("matched child");
                            delta_sub = item.output.as_ref().map_or(0, String::len);
                            delta_add = output.len();
                            if !output.is_empty() && !item.live_chunks.is_empty() {
                                delta_sub = delta_sub.saturating_add(item.live_bytes);
                                item.live_chunks.clear();
                                item.live_chunks.shrink_to_fit();
                                item.live_bytes = 0;
                                item.live_capped = false;
                            }
                            item.status = ToolStatus::Done(ok);
                            item.ok = Some(ok);
                            item.elapsed_ms = Some(elapsed_ms);
                            item.output = Some(output);
                            item.summary = summary;
                            item.payload_state = if output_truncated {
                                PayloadState::Truncated
                            } else {
                                PayloadState::Loaded
                            };
                            item.rev = item.rev.wrapping_add(1);
                            parent.rev = parent.rev.wrapping_add(1);
                            self.content_rev = self.content_rev.wrapping_add(1);
                        }
                    }
                }
                self.payload_bytes = self
                    .payload_bytes
                    .saturating_sub(delta_sub)
                    .saturating_add(delta_add);
                self.enforce_payload_budget(None);
                return;
            }
        }
        let Some(block_id) = self.active_block.or_else(|| self.order.last().copied()) else {
            return;
        };
        let mut delta_add = 0usize;
        let mut delta_sub = 0usize;
        let mut layout_changed = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let pos = block
                .items
                .iter()
                .position(|entry| {
                    entry.as_tool().is_some_and(|item| {
                        item.source.is_none()
                            && ((!call_id.is_empty() && item.call_id.as_deref() == Some(call_id))
                                || (item.step == step && item.index == index))
                            && matches!(item.status, ToolStatus::Running | ToolStatus::Pending)
                    })
                })
                .or_else(|| {
                    block.items.iter().rposition(|entry| {
                        entry.as_tool().is_some_and(|item| {
                            item.source.is_none() && item.step == step && item.index == index
                        })
                    })
                })
                .or_else(|| {
                    block.items.iter().rposition(|entry| {
                        entry.as_tool().is_some_and(|item| {
                            item.source.is_none()
                                && item.status == ToolStatus::Running
                                && item.tool == tool
                        })
                    })
                });
            if let Some(pos) = pos {
                let item = block.items[pos].as_tool_mut().expect("matched tool");
                let was_expanded = item.is_tree_expanded();
                delta_sub = item.output.as_ref().map_or(0, String::len);
                delta_add = output.len();
                if !output.is_empty() && !item.live_chunks.is_empty() {
                    delta_sub = delta_sub.saturating_add(item.live_bytes);
                    item.live_chunks.clear();
                    item.live_chunks.shrink_to_fit();
                    item.live_bytes = 0;
                    item.live_capped = false;
                }
                item.status = ToolStatus::Done(ok);
                item.ok = Some(ok);
                item.elapsed_ms = Some(elapsed_ms);
                item.output = Some(output);
                if summary.is_some() {
                    item.summary = summary;
                }
                item.payload_state = if output_truncated {
                    PayloadState::Truncated
                } else {
                    PayloadState::Loaded
                };
                item.rev = item.rev.wrapping_add(1);
                if was_expanded != item.is_tree_expanded() {
                    layout_changed = true;
                }
                if block.follow_tool && item.is_subagent() {
                    block.selected = SelectionPath::item(pos);
                    block.scroll_from_bottom = 0;
                }
                self.content_rev = self.content_rev.wrapping_add(1);
            }
        }
        if layout_changed && Some(block_id) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.payload_bytes = self
            .payload_bytes
            .saturating_sub(delta_sub)
            .saturating_add(delta_add);
        self.enforce_payload_budget(None);
    }

    /// Attaches a committed `pb::TimelineItem` (`Body::ToolExecution`) to its matching live
    /// `ToolItem` across active and recently sealed blocks (handles multi-block turns split by
    /// steered messages or notices, and provider-native `call_id`s via `call_index`).
    pub(super) fn attach_timeline_item(
        &mut self,
        item_id: String,
        exec: &crate::rpc::pb::ToolExecutionItem,
    ) -> bool {
        if item_id.is_empty() {
            return false;
        }
        let step = exec.step as usize;
        let call_index = exec.call_index as usize;
        let mut candidate_blocks: Vec<BlockId> = Vec::with_capacity(self.order.len() + 1);
        if let Some(active) = self.active_block {
            if active.0 >= self.turn_min_block_id {
                candidate_blocks.push(active);
            }
        }
        for &id in self.order.iter().rev() {
            if Some(id) != self.active_block && id.0 >= self.turn_min_block_id {
                candidate_blocks.push(id);
            }
        }

        // First pass: exact (step, call_index, tool_name) match; fallback: (step, tool_name).
        let mut matched: Option<(BlockId, usize)> = None;
        for &bid in &candidate_blocks {
            if let Some(block) = self.blocks.get(&bid) {
                if let Some(pos) = block.items.iter().position(|entry| {
                    entry.as_tool().is_some_and(|item| {
                        item.timeline_item_id.is_none()
                            && item.source.is_none()
                            && item.step == step
                            && item.index == call_index
                            && item.tool == exec.tool_name
                    })
                }) {
                    matched = Some((bid, pos));
                    break;
                }
            }
        }
        if matched.is_none() {
            for &bid in &candidate_blocks {
                if let Some(block) = self.blocks.get(&bid) {
                    if let Some(pos) = block.items.iter().position(|entry| {
                        entry.as_tool().is_some_and(|item| {
                            item.timeline_item_id.is_none()
                                && item.source.is_none()
                                && item.step == step
                                && item.tool == exec.tool_name
                        })
                    }) {
                        matched = Some((bid, pos));
                        break;
                    }
                }
            }
        }

        let Some((bid, pos)) = matched else {
            return false;
        };
        let mut layout_changed = false;
        let (before, after) = {
            let block = self.blocks.get_mut(&bid).expect("matched block");
            let item = block.items[pos].as_tool_mut().expect("matched tool");
            let before = item.estimated_payload_bytes();
            let prev_children_len = item.children.len();
            let was_expanded = item.is_tree_expanded();
            item.timeline_item_id = Some(item_id);
            if exec.summary.is_some() {
                item.summary = exec.summary.clone();
            }
            if let Some(pb_sub) = exec.subagent.as_ref() {
                let restored = crate::session_restore::reconstruct_subagent_trace(
                    pb_sub.clone(),
                    item.timeline_item_id.as_deref().unwrap_or(""),
                );
                let meta = subagent_meta_from_restored(&restored);
                if item.children.is_empty() {
                    item.children = activities_from_restored(&restored.children);
                } else {
                    // Merge durable summaries/outputs by call_id or (step, index) so parallel
                    // arrival order or rejected approvals never misalign child updates.
                    for child_act in &restored.children {
                        if let crate::session_restore::RestoredActivity::Tool {
                            call_id: r_cid,
                            step: r_step,
                            index: r_idx,
                            tool: r_tool,
                            output,
                            pruned,
                            summary,
                            ..
                        } = child_act
                        {
                            let matched = item.children.iter_mut().find_map(|c| {
                                let ct = c.as_tool_mut()?;
                                let cid_match = !r_cid.is_empty()
                                    && ct.call_id.as_deref() == Some(r_cid.as_str());
                                let pos_match =
                                    ct.step == *r_step && ct.index == *r_idx && ct.tool == *r_tool;
                                (cid_match || pos_match).then_some(ct)
                            });
                            if let Some(existing) = matched {
                                if summary.is_some() {
                                    existing.summary = summary.clone();
                                }
                                if !*pruned && existing.payload_state == PayloadState::Truncated {
                                    existing.output = Some(output.clone());
                                    existing.payload_state = PayloadState::Loaded;
                                    existing.rev = existing.rev.wrapping_add(1);
                                }
                            }
                        }
                    }
                }
                item.subagent = Some(meta);
                if (item.children.len() != prev_children_len && item.is_tree_expanded())
                    || was_expanded != item.is_tree_expanded()
                {
                    layout_changed = true;
                }
            }
            if exec.pruned {
                item.payload_state = PayloadState::PermanentlyPruned;
            } else if item.payload_state == PayloadState::Truncated && !exec.output.is_empty() {
                if !item.live_chunks.is_empty() {
                    item.live_chunks.clear();
                    item.live_chunks.shrink_to_fit();
                    item.live_bytes = 0;
                    item.live_capped = false;
                }
                item.output = Some(exec.output.clone());
                item.payload_state = PayloadState::Loaded;
            } else if item.payload_state == PayloadState::PermanentlyPruned {
                // Mid-turn sealed block was locally pruned before its timeline_item_id arrived;
                // now that it is durably committed in SQLite, make it reloadable on demand.
                item.payload_state = PayloadState::Pruned;
            }
            let after = item.estimated_payload_bytes();
            item.rev = item.rev.wrapping_add(1);
            (before, after)
        };
        self.payload_bytes = self
            .payload_bytes
            .saturating_sub(before)
            .saturating_add(after);
        if layout_changed && Some(bid) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        self.enforce_payload_budget(None);
        true
    }

    /// If the currently focused single-view tool item is `Pruned` or `Truncated`
    /// and has a committed `timeline_item_id`, transitions it to `PayloadState::Hydrating`
    /// and returns the metadata needed to issue `SessionService.GetTimelineItem`.
    /// `allow_collapsed` should be `true` in Zoom or Side modes where collapsed blocks still
    /// render their inspector detail pane.
    pub(super) fn begin_hydration_for_focused(
        &mut self,
        allow_collapsed: bool,
    ) -> Option<(BlockId, usize, String, PayloadState)> {
        let block_id = self.focused_id()?;
        let block = self.blocks.get_mut(&block_id)?;
        if (!allow_collapsed && block.is_collapsed())
            || (block.follow_tool && block.items.len() > 1)
        {
            return None;
        }
        let item_idx = block.selected.item.min(block.items.len().saturating_sub(1));
        let ActivityItem::Tool(item) = block.items.get_mut(item_idx)? else {
            return None;
        };
        // Locally RAM-pruned parents already have `item.payload_state == PayloadState::Pruned`,
        // so child Thoughts with `ThoughtStatus::Pruned` under a `Loaded`/`PermanentlyPruned`
        // parent are permanently pruned in SQLite and must not trigger endless RPC reloads.
        let child_needs_hydration = block.selected.child.is_some_and(|cidx| {
            item.children.get(cidx).is_some_and(|c| match c {
                ActivityItem::Tool(ct) => matches!(
                    ct.payload_state,
                    PayloadState::Pruned | PayloadState::Truncated
                ),
                ActivityItem::Thought(_) => false,
            })
        });
        if !matches!(
            item.payload_state,
            PayloadState::Pruned | PayloadState::Truncated
        ) && !child_needs_hydration
        {
            return None;
        }
        let item_id = item
            .timeline_item_id
            .as_deref()
            .filter(|id| !id.is_empty())?
            .to_owned();
        let previous_state = item.payload_state;
        item.payload_state = PayloadState::Hydrating;
        item.rev = item.rev.wrapping_add(1);
        self.content_rev = self.content_rev.wrapping_add(1);
        Some((block_id, item_idx, item_id, previous_state))
    }

    /// Applies a `GetTimelineItem` response to a `ToolItem`, restoring `args` and `output`,
    /// settling `payload_bytes`, resetting `block.pruned = false`, and protecting the
    /// just-hydrated block from immediate re-eviction when it is still focused.
    pub(super) fn apply_hydrated_timeline_item(
        &mut self,
        block_id: BlockId,
        item_idx: usize,
        expected_item_id: &str,
        tl_item: crate::rpc::pb::TimelineItem,
    ) -> bool {
        let Some(crate::rpc::pb::timeline_item::Body::ToolExecution(exec)) = tl_item.body else {
            return false;
        };
        let Some(block) = self.blocks.get_mut(&block_id) else {
            return false;
        };
        let Some(ActivityItem::Tool(item)) = block.items.get_mut(item_idx) else {
            return false;
        };
        if item.timeline_item_id.as_deref() != Some(expected_item_id)
            || item.payload_state != PayloadState::Hydrating
        {
            return false;
        }
        let before = item.estimated_payload_bytes();
        if let Ok(parsed_args) = serde_json::from_str::<Value>(&exec.args_json) {
            item.args = parsed_args;
        }
        if !item.live_chunks.is_empty() {
            item.live_chunks.clear();
            item.live_chunks.shrink_to_fit();
            item.live_bytes = 0;
            item.live_capped = false;
        }
        if exec.summary.is_some() {
            item.summary = exec.summary;
        }
        let prev_children_len = item.children.len();
        let was_expanded = item.is_tree_expanded();
        if let Some(pb_sub) = exec.subagent {
            let restored =
                crate::session_restore::reconstruct_subagent_trace(pb_sub, expected_item_id);
            item.subagent = Some(subagent_meta_from_restored(&restored));
            item.children = activities_from_restored(&restored.children);
        }
        let layout_changed = (item.children.len() != prev_children_len && item.is_tree_expanded())
            || was_expanded != item.is_tree_expanded();
        if exec.pruned {
            item.output = None;
            item.payload_state = PayloadState::PermanentlyPruned;
        } else {
            item.output = Some(exec.output);
            item.payload_state = PayloadState::Loaded;
            block.pruned = false;
        }
        let after = item.estimated_payload_bytes();
        item.rev = item.rev.wrapping_add(1);
        self.payload_bytes = self
            .payload_bytes
            .saturating_sub(before)
            .saturating_add(after);
        if layout_changed && Some(block_id) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        let protected = (self.focused_id() == Some(block_id)).then_some(block_id);
        self.enforce_payload_budget(protected);
        true
    }

    /// Rolls back a failed `GetTimelineItem` hydration back to `previous_state`.
    pub(super) fn rollback_hydration(
        &mut self,
        block_id: BlockId,
        item_idx: usize,
        expected_item_id: &str,
        previous_state: PayloadState,
    ) -> bool {
        let Some(block) = self.blocks.get_mut(&block_id) else {
            return false;
        };
        let Some(ActivityItem::Tool(item)) = block.items.get_mut(item_idx) else {
            return false;
        };
        if item.timeline_item_id.as_deref() != Some(expected_item_id)
            || item.payload_state != PayloadState::Hydrating
        {
            return false;
        }
        item.payload_state = previous_state;
        item.rev = item.rev.wrapping_add(1);
        self.content_rev = self.content_rev.wrapping_add(1);
        true
    }

    pub(super) fn on_subagent_status(&mut self, s: &crate::rpc::pb::SubagentStatus) {
        if s.subagent_id.is_empty() && s.parent_call_id.is_empty() {
            return;
        }
        let Some((block_id, pos)) =
            self.find_subagent_parent_pos(&s.parent_call_id, Some(&s.subagent_id))
        else {
            return;
        };
        let phase_enum = crate::rpc::pb::SubagentPhase::try_from(s.phase)
            .unwrap_or(crate::rpc::pb::SubagentPhase::Unspecified);
        let phase_str = match phase_enum {
            crate::rpc::pb::SubagentPhase::Started => "started",
            crate::rpc::pb::SubagentPhase::Fallback => "fallback",
            crate::rpc::pb::SubagentPhase::Step => "step",
            crate::rpc::pb::SubagentPhase::Synthesizing => "synthesizing",
            crate::rpc::pb::SubagentPhase::Completed => "completed",
            crate::rpc::pb::SubagentPhase::Failed => "failed",
            crate::rpc::pb::SubagentPhase::Unspecified => "step",
        };
        let mut layout_changed = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            if let Some(item) = block.items[pos].as_tool_mut() {
                let meta = item.subagent.get_or_insert_with(|| SubagentMeta {
                    subagent_id: s.subagent_id.clone(),
                    mode: s.mode.clone(),
                    label: s.label.clone(),
                    resolved_model: s.resolved_model.clone(),
                    max_steps: s.max_steps,
                    phase: phase_str.to_owned(),
                    ..SubagentMeta::default()
                });
                if !s.subagent_id.is_empty() {
                    meta.subagent_id = s.subagent_id.clone();
                }
                if !s.mode.is_empty() {
                    meta.mode = s.mode.clone();
                }
                if !s.label.is_empty() {
                    meta.label = s.label.clone();
                }
                if !s.resolved_model.is_empty() {
                    meta.resolved_model = s.resolved_model.clone();
                }
                if s.max_steps > 0 {
                    meta.max_steps = s.max_steps;
                }
                if s.current_step > 0 {
                    meta.current_step = s.current_step;
                }
                meta.phase = phase_str.to_owned();
                if phase_enum == crate::rpc::pb::SubagentPhase::Fallback {
                    if let Some(reason) = s.detail.as_ref().filter(|d| !d.is_empty()) {
                        meta.fallback_reason = Some(reason.clone());
                    }
                    meta.detail = None;
                } else {
                    meta.detail = s.detail.clone();
                }
                if let Some(u) = s.usage {
                    meta.usage = Some(crate::rpc::codec::token_usage_from(u));
                }
                if matches!(
                    phase_enum,
                    crate::rpc::pb::SubagentPhase::Completed
                        | crate::rpc::pb::SubagentPhase::Failed
                ) {
                    layout_changed = true;
                }
                item.rev = item.rev.wrapping_add(1);
            }
        }
        if layout_changed && Some(block_id) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    pub(super) fn seal_active_block(
        &mut self,
        after_turn: AfterTurnPolicy,
        cancel_incomplete: bool,
    ) -> Option<(BlockId, String)> {
        let id = self.active_block.take()?;
        let is_empty = self
            .blocks
            .get(&id)
            .is_none_or(|block| block.items.is_empty());
        if is_empty {
            self.blocks.remove(&id);
            self.order.retain(|b| *b != id);
            if self.focused == Some(id) {
                self.focused = self.order.last().copied();
            }
            self.content_rev = self.content_rev.wrapping_add(1);
            return None;
        }
        let plain = {
            let block = self.blocks.get_mut(&id)?;
            for item in &mut block.items {
                match item {
                    ActivityItem::Tool(t) => {
                        if cancel_incomplete
                            && matches!(t.status, ToolStatus::Pending | ToolStatus::Running)
                        {
                            t.status = ToolStatus::Cancelled;
                            t.ok = Some(false);
                            t.rev = t.rev.wrapping_add(1);
                        }
                        for child in &mut t.children {
                            match child {
                                ActivityItem::Tool(ct) => {
                                    if cancel_incomplete
                                        && matches!(
                                            ct.status,
                                            ToolStatus::Pending | ToolStatus::Running
                                        )
                                    {
                                        ct.status = ToolStatus::Cancelled;
                                        ct.ok = Some(false);
                                        ct.rev = ct.rev.wrapping_add(1);
                                        t.rev = t.rev.wrapping_add(1);
                                    }
                                }
                                ActivityItem::Thought(cth) => {
                                    if cth.status == ToolStatus::Running {
                                        cth.status = if cancel_incomplete {
                                            ToolStatus::Cancelled
                                        } else {
                                            ToolStatus::Done(true)
                                        };
                                        cth.elapsed_ms = cth
                                            .started_at
                                            .map(|s| s.elapsed().as_millis() as u64)
                                            .or(cth.elapsed_ms);
                                        cth.rev = cth.rev.wrapping_add(1);
                                        t.rev = t.rev.wrapping_add(1);
                                    }
                                }
                            }
                        }
                    }
                    ActivityItem::Thought(t) => {
                        if t.status == ToolStatus::Running {
                            t.status = if cancel_incomplete {
                                ToolStatus::Cancelled
                            } else {
                                ToolStatus::Done(true)
                            };
                            t.elapsed_ms = t
                                .started_at
                                .map(|s| s.elapsed().as_millis() as u64)
                                .or(t.elapsed_ms);
                            t.rev = t.rev.wrapping_add(1);
                        }
                    }
                }
            }
            block.active = false;
            if after_turn == AfterTurnPolicy::Collapse && block.expanded_override.is_none() {
                block.collapsed = true;
            }
            block.plain_summary()
        };
        // Newly sealed blocks are appended incrementally to Transcript::items by the caller,
        // so prior sealed LineCache items stay intact without a full transcript re-wrap.
        self.content_rev = self.content_rev.wrapping_add(1);
        self.enforce_payload_budget(None);
        Some((id, plain))
    }

    pub(super) fn build_from_activities(
        &mut self,
        activities: &[crate::session_restore::RestoredActivity],
        after_turn: AfterTurnPolicy,
        follow_default: bool,
        keep_active: bool,
    ) -> Option<(BlockId, String)> {
        use crate::session_restore::RestoredActivity;
        let mut items = Vec::new();
        let mut added_bytes = 0usize;
        let mut tool_count = 0usize;
        let mut pruned_tool_count = 0usize;
        for activity in activities {
            match activity {
                RestoredActivity::Thought {
                    step,
                    thought,
                    thinking_ms,
                } => {
                    let ta = ThoughtActivity::from_step_thought(*step, thought, *thinking_ms);
                    added_bytes = added_bytes.saturating_add(ta.estimated_payload_bytes());
                    items.push(ActivityItem::Thought(ta));
                }
                RestoredActivity::Message { .. } => {}
                RestoredActivity::Tool {
                    timeline_item_id,
                    call_id,
                    step,
                    index,
                    tool,
                    args,
                    ok,
                    cancelled,
                    output,
                    elapsed_ms,
                    pruned,
                    summary,
                    subagent,
                } => {
                    tool_count += 1;
                    if *pruned {
                        pruned_tool_count += 1;
                    }
                    let status = if *cancelled {
                        ToolStatus::Cancelled
                    } else {
                        ToolStatus::Done(*ok)
                    };
                    let (sub_meta, children) = match subagent.as_deref() {
                        Some(tr) => (
                            Some(subagent_meta_from_restored(tr)),
                            activities_from_restored(&tr.children),
                        ),
                        None => (None, Vec::new()),
                    };
                    let item = ToolItem {
                        step: *step,
                        index: *index,
                        call_id: if call_id.is_empty() {
                            Some(format!("s{step}_c{index}"))
                        } else {
                            Some(call_id.clone())
                        },
                        timeline_item_id: (!timeline_item_id.is_empty())
                            .then(|| timeline_item_id.clone()),
                        approval_id: None,
                        source: None,
                        tool: tool.clone(),
                        args: args.clone(),
                        status,
                        started_at: None,
                        elapsed_ms: (!*cancelled || *elapsed_ms > 0).then_some(*elapsed_ms),
                        live_chunks: Vec::new(),
                        live_bytes: 0,
                        live_capped: false,
                        output: (!*pruned && !*cancelled).then(|| output.clone()),
                        ok: Some(if *cancelled { false } else { *ok }),
                        summary: summary.clone(),
                        subagent: sub_meta,
                        children,
                        expanded: None,
                        show_all_children: false,
                        payload_state: if *pruned {
                            PayloadState::PermanentlyPruned
                        } else {
                            PayloadState::Loaded
                        },
                        rev: 1,
                    };
                    added_bytes = added_bytes.saturating_add(item.estimated_payload_bytes());
                    items.push(ActivityItem::Tool(item));
                }
            }
        }
        if items.is_empty() {
            return None;
        }
        let id = BlockId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let selected = SelectionPath::item(items.len().saturating_sub(1));
        let all_tools_pruned = tool_count > 0 && pruned_tool_count == tool_count;
        let block = ToolBlock {
            id,
            items,
            selected,
            follow_tool: follow_default,
            scroll_from_bottom: 0,
            active: keep_active,
            collapsed: !keep_active && after_turn == AfterTurnPolicy::Collapse,
            expanded_override: None,
            pruned: all_tools_pruned,
        };
        let plain = block.plain_summary();
        self.blocks.insert(id, block);
        self.order.push(id);
        self.focused = Some(id);
        if keep_active {
            self.active_block = Some(id);
        }
        self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
        self.content_rev = self.content_rev.wrapping_add(1);
        self.enforce_payload_budget(None);
        Some((id, plain))
    }

    #[cfg(test)]
    pub(super) fn build_from_turn_steps(
        &mut self,
        steps: &[AgentStepRecord],
        inspector_pruned: bool,
        after_turn: AfterTurnPolicy,
        follow_default: bool,
    ) -> Option<(BlockId, String)> {
        let mut items = Vec::new();
        let mut added_bytes = 0usize;
        for step in steps {
            if let Some(thought) = step.thought.as_ref() {
                let ta =
                    ThoughtActivity::from_step_thought(step.step, thought, step.timing.thinking_ms);
                added_bytes = added_bytes.saturating_add(ta.estimated_payload_bytes());
                items.push(ActivityItem::Thought(ta));
            }
            for (idx, tc) in step.tool_calls.iter().enumerate() {
                let obs = step.observations.get(idx);
                let (status, ok, elapsed_ms, output) = match obs {
                    Some(obs) => (
                        ToolStatus::Done(obs.ok),
                        Some(obs.ok),
                        Some(obs.elapsed_ms),
                        (!inspector_pruned).then(|| obs.output.clone()),
                    ),
                    None => (ToolStatus::Cancelled, Some(false), None, None),
                };
                let item = ToolItem {
                    step: step.step,
                    index: idx,
                    call_id: tc
                        .call_id
                        .clone()
                        .or_else(|| Some(format!("s{}_c{idx}", step.step))),
                    timeline_item_id: None,
                    approval_id: None,
                    source: None,
                    tool: tc.tool.clone(),
                    args: tc.args.clone(),
                    status,
                    started_at: None,
                    elapsed_ms,
                    live_chunks: Vec::new(),
                    live_bytes: 0,
                    live_capped: false,
                    output,
                    ok,
                    summary: None,
                    subagent: None,
                    children: Vec::new(),
                    expanded: None,
                    show_all_children: false,
                    payload_state: if inspector_pruned {
                        PayloadState::PermanentlyPruned
                    } else {
                        PayloadState::Loaded
                    },
                    rev: 1,
                };
                added_bytes = added_bytes.saturating_add(item.estimated_payload_bytes());
                items.push(ActivityItem::Tool(item));
            }
        }
        if items.is_empty() {
            return None;
        }
        let id = BlockId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let selected = SelectionPath::item(items.len().saturating_sub(1));
        let block = ToolBlock {
            id,
            items,
            selected,
            follow_tool: follow_default,
            scroll_from_bottom: 0,
            active: false,
            collapsed: after_turn == AfterTurnPolicy::Collapse,
            expanded_override: None,
            pruned: inspector_pruned,
        };
        let plain = block.plain_summary();
        self.blocks.insert(id, block);
        self.order.push(id);
        self.focused = Some(id);
        self.payload_bytes = self.payload_bytes.saturating_add(added_bytes);
        self.content_rev = self.content_rev.wrapping_add(1);
        self.enforce_payload_budget(None);
        Some((id, plain))
    }

    pub(super) fn remove_blocks(&mut self, evicted: &[BlockId]) {
        let mut changed = false;
        for &id in evicted {
            if self.active_block == Some(id) {
                continue;
            }
            if let Some(block) = self.blocks.remove(&id) {
                let freed: usize = block
                    .items
                    .iter()
                    .map(ActivityItem::estimated_payload_bytes)
                    .sum();
                self.payload_bytes = self.payload_bytes.saturating_sub(freed);
                self.order.retain(|b| *b != id);
                if self.focused == Some(id) {
                    self.focused = self.active_block.or_else(|| self.order.last().copied());
                }
                let mut cache = self.detail_cache.borrow_mut();
                if cache.key.is_some_and(|k| k.block_id == id) {
                    cache.key = None;
                    cache.lines = Rc::new(Vec::new());
                }
                self.item_detail_cache
                    .borrow_mut()
                    .retain(|(bid, _), _| *bid != id);
                changed = true;
            }
        }
        if changed {
            self.layout_rev = self.layout_rev.wrapping_add(1);
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn select_item(&mut self, block_id: BlockId, item_idx: usize) {
        let mut grew_layout = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            if item_idx < block.items.len() {
                let already_selected = block.selected == SelectionPath::item(item_idx)
                    && !block.follow_tool
                    && self.focused == Some(block_id);
                if already_selected {
                    if let Some(tool) = block.items[item_idx].as_tool_mut() {
                        if tool.is_subagent() {
                            let next = !tool.is_tree_expanded();
                            tool.expanded = Some(next);
                            if next {
                                tool.show_all_children = true;
                            }
                            tool.rev = tool.rev.wrapping_add(1);
                            grew_layout = true;
                        }
                    }
                }
                block.selected = SelectionPath::item(item_idx);
                block.follow_tool = false;
                block.scroll_from_bottom = 0;
                if !block.active && block.expanded_override != Some(true) {
                    block.expanded_override = Some(true);
                    grew_layout = true;
                }
            }
        }
        self.focused = Some(block_id);
        if grew_layout && Some(block_id) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    pub(super) fn select_child(&mut self, block_id: BlockId, item_idx: usize, child_idx: usize) {
        let mut grew_layout = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            let valid = block
                .items
                .get(item_idx)
                .and_then(ActivityItem::as_tool)
                .is_some_and(|t| child_idx < t.children.len());
            if valid {
                block.selected = SelectionPath::child(item_idx, child_idx);
                block.follow_tool = false;
                block.scroll_from_bottom = 0;
                if !block.active && block.expanded_override != Some(true) {
                    block.expanded_override = Some(true);
                    grew_layout = true;
                }
            }
        }
        self.focused = Some(block_id);
        if grew_layout {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
    }

    pub(super) fn toggle_subagent_expand(&mut self, block_id: BlockId, item_idx: usize) {
        let mut changed = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            if let Some(tool) = block
                .items
                .get_mut(item_idx)
                .and_then(ActivityItem::as_tool_mut)
            {
                if tool.is_subagent() {
                    let next = !tool.is_tree_expanded();
                    tool.expanded = Some(next);
                    if next {
                        tool.show_all_children = true;
                    } else if block.selected.item == item_idx && block.selected.child.is_some() {
                        block.selected = SelectionPath::item(item_idx);
                    }
                    tool.rev = tool.rev.wrapping_add(1);
                    changed = true;
                }
            }
        }
        if changed {
            self.focused = Some(block_id);
            if Some(block_id) != self.active_block {
                self.layout_rev = self.layout_rev.wrapping_add(1);
            }
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    /// Expands a `spawn_agent` card to show all children (used when clicking the `… +N earlier` overflow row).
    pub(super) fn expand_subagent_children(&mut self, block_id: BlockId, item_idx: usize) {
        let mut changed = false;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            if let Some(tool) = block
                .items
                .get_mut(item_idx)
                .and_then(ActivityItem::as_tool_mut)
            {
                if tool.is_subagent() && (tool.expanded != Some(true) || !tool.show_all_children) {
                    tool.expanded = Some(true);
                    tool.show_all_children = true;
                    tool.rev = tool.rev.wrapping_add(1);
                    changed = true;
                }
            }
        }
        if changed {
            self.focused = Some(block_id);
            if Some(block_id) != self.active_block {
                self.layout_rev = self.layout_rev.wrapping_add(1);
            }
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    /// Locates a `spawn_agent` card by `parent_call_id` (or `subagent_id`), expands its tree,
    /// focuses its block, and selects the running child (or parent if none is running).
    pub(super) fn focus_subagent(
        &mut self,
        parent_call_id: &str,
        subagent_id: &str,
    ) -> Option<(BlockId, usize)> {
        let (block_id, item_idx) =
            self.find_subagent_parent_pos(parent_call_id, Some(subagent_id))?;
        if let Some(block) = self.blocks.get_mut(&block_id) {
            block.expanded_override = Some(true);
            block.follow_tool = false;
            block.scroll_from_bottom = 0;
            let running_child = block.items[item_idx].as_tool_mut().and_then(|tool| {
                tool.expanded = Some(true);
                tool.show_all_children = true;
                tool.rev = tool.rev.wrapping_add(1);
                tool.children
                    .iter()
                    .rposition(|c| c.status() == ToolStatus::Running)
            });
            block.selected = match running_child {
                Some(cidx) => SelectionPath::child(item_idx, cidx),
                None => SelectionPath::item(item_idx),
            };
        }
        self.focused = Some(block_id);
        if Some(block_id) != self.active_block {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        self.content_rev = self.content_rev.wrapping_add(1);
        Some((block_id, item_idx))
    }

    pub(super) fn toggle_collapse(&mut self, block_id: BlockId) {
        if let Some(block) = self.blocks.get_mut(&block_id) {
            if block.active && !block.is_standalone_thought() {
                return;
            }
            let currently_collapsed = block.is_collapsed();
            block.expanded_override = Some(currently_collapsed);
            self.focused = Some(block_id);
            self.layout_rev = self.layout_rev.wrapping_add(1);
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn select_prev_next_with_cfg(
        &mut self,
        next: bool,
        thoughts_cfg: ThoughtsConfig,
        zoom_mode: bool,
    ) -> bool {
        let Some(id) = self.focused_id() else {
            return false;
        };
        let mut layout_changed = false;
        let changed = if let Some(block) = self.blocks.get_mut(&id) {
            if block.items.is_empty() {
                false
            } else {
                if block.is_collapsed() {
                    block.expanded_override = Some(true);
                    layout_changed = true;
                }
                let paths = block.visible_paths(thoughts_cfg, zoom_mode);
                if paths.is_empty() {
                    return false;
                }
                let last_path = *paths.last().expect("non-empty paths");
                let has_feed = !zoom_mode && (block.items.len() > 1 || block.active);
                let cur_pos = paths
                    .iter()
                    .position(|&p| p == block.selected)
                    .unwrap_or(paths.len().saturating_sub(1));
                if next {
                    if block.follow_tool && has_feed {
                        let moved = layout_changed
                            || block.selected != last_path
                            || block.scroll_from_bottom != 0;
                        block.selected = last_path;
                        block.scroll_from_bottom = 0;
                        moved
                    } else if has_feed && cur_pos + 1 >= paths.len() {
                        block.follow_tool = true;
                        block.selected = last_path;
                        block.scroll_from_bottom = 0;
                        true
                    } else {
                        let next_path = paths[(cur_pos + 1).min(paths.len() - 1)];
                        block.follow_tool = false;
                        block.scroll_from_bottom = 0;
                        let moved = next_path != block.selected || layout_changed;
                        block.selected = next_path;
                        moved
                    }
                } else if block.follow_tool && has_feed {
                    block.follow_tool = false;
                    block.selected = last_path;
                    block.scroll_from_bottom = 0;
                    true
                } else {
                    let prev_path = paths[cur_pos.saturating_sub(1)];
                    block.follow_tool = false;
                    block.scroll_from_bottom = 0;
                    let moved = prev_path != block.selected || layout_changed;
                    block.selected = prev_path;
                    moved
                }
            }
        } else {
            false
        };
        if layout_changed {
            self.layout_rev = self.layout_rev.wrapping_add(1);
        }
        if changed {
            self.content_rev = self.content_rev.wrapping_add(1);
        }
        changed
    }

    /// Toggle automatic tracking (`follow_tool`) on the active tool block:
    /// - If inspecting an older tool, scrolled up, or viewing a past block while a turn is active:
    ///   focus the active block, jump to its latest tool + live tail, and resume Follow.
    /// - If already actively following the latest tool at live tail: pause (`follow_tool = false`).
    pub(super) fn toggle_follow(&mut self) -> bool {
        if let Some(active_id) = self.active_block {
            let focused_is_active = self.focused_id() == Some(active_id);
            if let Some(block) = self.blocks.get_mut(&active_id) {
                let last_path = SelectionPath::item(block.items.len().saturating_sub(1));
                let already_live_following = focused_is_active
                    && block.follow_tool
                    && block.scroll_from_bottom == 0
                    && (block.items.is_empty() || block.selected == last_path);
                if already_live_following {
                    block.follow_tool = false;
                } else {
                    block.follow_tool = true;
                    block.selected = last_path;
                    block.scroll_from_bottom = 0;
                    self.focused = Some(active_id);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
                return true;
            }
        }
        if let Some(id) = self.focused_id() {
            if let Some(block) = self.blocks.get_mut(&id) {
                if block.items.len() > 1 {
                    block.follow_tool = !block.follow_tool;
                    block.scroll_from_bottom = 0;
                    self.content_rev = self.content_rev.wrapping_add(1);
                    return true;
                }
                if block.scroll_from_bottom > 0 {
                    block.scroll_from_bottom = 0;
                    self.content_rev = self.content_rev.wrapping_add(1);
                    return true;
                }
            }
        }
        false
    }

    /// Set a block's right Inspector scroll offset directly without touching `follow_tool`.
    pub(super) fn set_block_scroll(&mut self, block_id: BlockId, next: usize) -> bool {
        let Some(block) = self.blocks.get_mut(&block_id) else {
            return false;
        };
        if block.scroll_from_bottom == next {
            return false;
        }
        block.scroll_from_bottom = next;
        self.content_rev = self.content_rev.wrapping_add(1);
        true
    }

    /// Scroll a block's right Inspector pane without touching `follow_tool`.
    pub(super) fn scroll_block(
        &mut self,
        block_id: BlockId,
        up: bool,
        lines: usize,
        max_scroll: usize,
    ) -> bool {
        let Some(block) = self.blocks.get(&block_id) else {
            return false;
        };
        let next = crate::tui::state::step_scroll_offset(
            block.scroll_from_bottom,
            up,
            lines,
            max_scroll,
            crate::tui::state::ScrollAnchor::Bottom,
        );
        self.set_block_scroll(block_id, next)
    }

    pub(super) fn jump_to_live(&mut self, block_id: BlockId) {
        if let Some(block) = self.blocks.get_mut(&block_id) {
            block.scroll_from_bottom = 0;
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn apply_after_turn_policy(&mut self, policy: AfterTurnPolicy) {
        let mut changed = false;
        for block in self.blocks.values_mut() {
            if !block.active && block.expanded_override.is_none() {
                let next_collapsed = policy == AfterTurnPolicy::Collapse;
                if block.collapsed != next_collapsed {
                    block.collapsed = next_collapsed;
                    changed = true;
                }
            }
        }
        if changed {
            self.layout_rev = self.layout_rev.wrapping_add(1);
            self.content_rev = self.content_rev.wrapping_add(1);
        }
    }

    pub(super) fn apply_follow_default(&mut self, follow: bool) {
        if let Some(id) = self.active_block {
            if let Some(block) = self.blocks.get_mut(&id) {
                block.follow_tool = follow;
                if follow && !block.items.is_empty() {
                    block.selected = SelectionPath::item(block.items.len() - 1);
                }
                self.content_rev = self.content_rev.wrapping_add(1);
            }
        }
    }

    fn enforce_payload_budget(&mut self, protected: Option<BlockId>) {
        let focused_id = self.focused_id();
        while self.payload_bytes > self.max_payload_bytes {
            let candidate = self
                .order
                .iter()
                .copied()
                .find(|id| {
                    Some(*id) != focused_id
                        && Some(*id) != protected
                        && self.blocks.get(id).is_some_and(|b| !b.active && !b.pruned)
                })
                .or_else(|| {
                    self.order.iter().copied().find(|id| {
                        Some(*id) != protected
                            && self.blocks.get(id).is_some_and(|b| !b.active && !b.pruned)
                    })
                });
            let Some(victim_id) = candidate else {
                break;
            };
            let mut freed = 0usize;
            if let Some(block) = self.blocks.get_mut(&victim_id) {
                for item in &mut block.items {
                    freed = freed.saturating_add(item.prune_heavy_payload());
                }
                block.pruned = true;
            }
            self.payload_bytes = self.payload_bytes.saturating_sub(freed);
            let mut cache = self.detail_cache.borrow_mut();
            if cache.key.is_some_and(|k| k.block_id == victim_id) {
                cache.key = None;
                cache.lines = Rc::new(Vec::new());
            }
            self.item_detail_cache
                .borrow_mut()
                .retain(|(bid, _), _| *bid != victim_id);
        }
    }

    /// Return cached wrapped lines for a single `(block_id, path)` at `inner_width`,
    /// wrapping at most once per `(item.rev, inner_width)` (plus once more when pending async
    /// syntax highlights arrive).
    fn cached_item_lines(
        &self,
        block_id: BlockId,
        path: SelectionPath,
        item: &ActivityItem,
        inner_width: usize,
        zoom_mode: bool,
        highlights: &HighlightCache,
    ) -> (Rc<Vec<markdown::Line>>, bool) {
        let hl_rev = highlights.rev();
        let rev = item.rev();
        {
            let map = self.item_detail_cache.borrow();
            if let Some((cached_rev, w, cached_zoom, cached_hl_rev, had_pending, lines)) =
                map.get(&(block_id, path))
            {
                if *cached_rev == rev
                    && *w == inner_width
                    && *cached_zoom == zoom_mode
                    && (!*had_pending || *cached_hl_rev == hl_rev)
                {
                    return (Rc::clone(lines), *had_pending);
                }
            }
        }
        #[cfg(test)]
        self.item_wrap_count.set(self.item_wrap_count.get() + 1);
        let (rendered_vec, had_pending) = match item {
            ActivityItem::Thought(t) => (render_thought_detail_lines(t, inner_width, false), false),
            ActivityItem::Tool(t) => {
                render_item_detail_lines(t, inner_width, zoom_mode, highlights)
            }
        };
        let rendered = Rc::new(rendered_vec);
        let cache_cap = self.blocks.get(&block_id).map_or(ITEM_CACHE_MIN_CAP, |b| {
            b.items.len().saturating_mul(4).max(ITEM_CACHE_MIN_CAP)
        });
        let mut map = self.item_detail_cache.borrow_mut();
        if map.len() >= cache_cap && !map.contains_key(&(block_id, path)) {
            map.retain(|(bid, _), _| *bid == block_id);
            if map.len() >= cache_cap {
                map.clear();
            }
        }
        map.insert(
            (block_id, path),
            (
                rev,
                inner_width,
                zoom_mode,
                hl_rev,
                had_pending,
                Rc::clone(&rendered),
            ),
        );
        (rendered, had_pending)
    }

    /// Lazily wrap and cache detail lines for `block_id`.
    /// - When `block.follow_tool && block.items.len() > 1 && block.selected.child.is_none()`:
    ///   renders a continuous scrolling feed of recent tools in the block using per-item cached wrapped lines.
    /// - Otherwise: renders ONLY the selected parent or child item in full.
    pub(super) fn detail_lines(
        &self,
        block_id: BlockId,
        inner_width: usize,
        highlights: &HighlightCache,
    ) -> Rc<Vec<markdown::Line>> {
        self.detail_lines_with_zoom(block_id, inner_width, highlights, false)
    }

    pub(super) fn detail_lines_with_zoom(
        &self,
        block_id: BlockId,
        inner_width: usize,
        highlights: &HighlightCache,
        zoom_mode: bool,
    ) -> Rc<Vec<markdown::Line>> {
        let inner_width = inner_width.max(1);
        let hl_rev = highlights.rev();
        let Some(block) = self.blocks.get(&block_id) else {
            return Rc::new(Vec::new());
        };
        let Some((parent, child_opt)) = block.selected_entry() else {
            return Rc::new(Vec::new());
        };
        let feed_mode = block.follow_tool && block.items.len() > 1 && child_opt.is_none();
        let selected_item_idx = block.selected.item.min(block.items.len().saturating_sub(1));
        let eff_path = match child_opt {
            Some(_) => SelectionPath::child(selected_item_idx, block.selected.child.unwrap_or(0)),
            None => SelectionPath::item(selected_item_idx),
        };
        let target_item = child_opt.unwrap_or(parent);
        let (selected_key, item_rev) = if feed_mode {
            let mut h = (block.items.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            for it in &block.items {
                h = h.rotate_left(7) ^ it.rev();
            }
            if block.pruned {
                h ^= 1u64 << 63;
            }
            (None, h)
        } else {
            (Some(eff_path), target_item.rev())
        };
        let key = DetailCacheKey {
            block_id,
            selected: selected_key,
            item_rev,
            inner_width,
            zoom_mode,
        };
        {
            let cache = self.detail_cache.borrow();
            if cache.key == Some(key) && (!cache.had_pending || cache.highlight_rev == hl_rev) {
                #[cfg(test)]
                self.detail_cache_hits.set(self.detail_cache_hits.get() + 1);
                return Rc::clone(&cache.lines);
            }
        }
        #[cfg(test)]
        self.detail_cache_misses
            .set(self.detail_cache_misses.get() + 1);
        let (rendered, had_pending) = if feed_mode {
            let (lines, pending) = self.render_block_feed_lines(block, inner_width, highlights);
            (Rc::new(lines), pending)
        } else {
            self.cached_item_lines(
                block_id,
                eff_path,
                target_item,
                inner_width,
                zoom_mode,
                highlights,
            )
        };
        let mut cache = self.detail_cache.borrow_mut();
        cache.key = Some(key);
        cache.highlight_rev = hl_rev;
        cache.had_pending = had_pending;
        cache.lines = Rc::clone(&rendered);
        rendered
    }

    fn render_block_feed_lines(
        &self,
        block: &ToolBlock,
        width: usize,
        highlights: &HighlightCache,
    ) -> (Vec<markdown::Line>, bool) {
        let w = width.max(1);
        let total = block.items.len();
        if total == 0 {
            return (Vec::new(), false);
        }
        let mut out = Vec::new();
        let mut any_pending = false;
        for (idx, entry) in block.items.iter().enumerate() {
            if !out.is_empty() {
                out.push(Vec::new());
            }
            let is_latest = idx + 1 == total;
            match entry {
                ActivityItem::Thought(thought) => {
                    let (icon, icon_face) = if thought.status == ToolStatus::Running {
                        ("⠋", Face::ACCENT_BOLD)
                    } else {
                        ("✦", Face::MUTED)
                    };
                    let metrics = thought.compact_metrics();
                    let mut header_parts: Vec<(String, Face)> = vec![
                        (format!("── [{}/{}] ", idx + 1, total), Face::SUBTLE),
                        (format!("{icon} "), icon_face),
                        ("thought".into(), Face::MUTED),
                        (format!(" · step {}", thought.step), Face::MUTED),
                    ];
                    if !metrics.is_empty() {
                        header_parts.push((format!(" ({metrics})"), Face::MUTED));
                    }
                    if !is_latest && thought.status != ToolStatus::Running {
                        header_parts.push((" · ←/→ for full".into(), Face::SUBTLE));
                    }
                    header_parts.push((" ──".into(), Face::SUBTLE));
                    let refs: Vec<(&str, Face)> =
                        header_parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
                    out.push(clip_line_spans(&refs, w));
                    // Keep completed earlier thoughts 1-line compact in Live Feed;
                    // show live/latest thought snippet and full detail when explicitly selected.
                    if is_latest || thought.status == ToolStatus::Running {
                        let (item_lines, pending) = self.cached_item_lines(
                            block.id,
                            SelectionPath::item(idx),
                            entry,
                            w,
                            false,
                            highlights,
                        );
                        any_pending |= pending;
                        let cap = 12usize;
                        if item_lines.len() <= cap {
                            out.extend(item_lines.iter().cloned());
                        } else {
                            let tail_start = item_lines.len().saturating_sub(cap);
                            out.extend(markdown::literal(
                                &format!("… ({tail_start} earlier line(s) · select ←/→ for full)"),
                                Face::MUTED,
                                w,
                            ));
                            out.extend(item_lines[tail_start..].iter().cloned());
                        }
                    }
                }
                ActivityItem::Tool(item) => {
                    let (icon, icon_face) = item.status.icon("⠋");
                    let mut header_parts: Vec<(String, Face)> = vec![
                        (format!("── [{}/{}] ", idx + 1, total), Face::SUBTLE),
                        (format!("{icon} "), icon_face),
                        (item.tool.clone(), Face::ACCENT_BOLD),
                    ];
                    let target = item.target_summary();
                    let opt_suffix = item.compact_option_suffix();
                    if !target.is_empty() {
                        header_parts.push((" · ".into(), Face::MUTED));
                        let budget = (w / 2).saturating_sub(opt_suffix.width()).max(8);
                        header_parts.push((clip_preserving_tail(&target, budget), Face::TEXT));
                    }
                    if !opt_suffix.is_empty() {
                        header_parts.push((
                            opt_suffix,
                            if item.tool == "read_file" {
                                Face::ACCENT
                            } else {
                                Face::MUTED
                            },
                        ));
                    }
                    if let Some(el) = item.elapsed_display() {
                        header_parts.push((format!(" ({el})"), Face::MUTED));
                    }
                    header_parts.push((" ──".into(), Face::SUBTLE));
                    let refs: Vec<(&str, Face)> =
                        header_parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
                    out.push(clip_line_spans(&refs, w));

                    if item.payload_state == PayloadState::Pruned {
                        out.extend(markdown::literal(
                            "unloaded · select to reload",
                            Face::MUTED,
                            w,
                        ));
                        continue;
                    }

                    let (item_lines, pending) = self.cached_item_lines(
                        block.id,
                        SelectionPath::item(idx),
                        entry,
                        w,
                        false,
                        highlights,
                    );
                    any_pending |= pending;
                    let (max_lines, head_keep, tail_keep) = if is_latest {
                        (FEED_LATEST_MAX_LINES, FEED_LATEST_HEAD, FEED_LATEST_TAIL)
                    } else {
                        (FEED_PRIOR_MAX_LINES, FEED_PRIOR_HEAD, FEED_PRIOR_TAIL)
                    };
                    if item_lines.len() <= max_lines {
                        out.extend(item_lines.iter().cloned());
                    } else {
                        let head = head_keep.min(item_lines.len());
                        let tail = tail_keep.min(item_lines.len().saturating_sub(head));
                        let omitted = item_lines.len().saturating_sub(head + tail);
                        out.extend(item_lines[..head].iter().cloned());
                        out.extend(markdown::literal(
                            &format!("… ({omitted} lines omitted in Live Feed · select tool with ←/→ for full output)"),
                            Face::MUTED,
                            w,
                        ));
                        if tail > 0 {
                            out.extend(item_lines[item_lines.len() - tail..].iter().cloned());
                        }
                    }
                }
            }
        }
        (out, any_pending)
    }

    #[cfg(test)]
    pub(super) fn set_max_payload_bytes_for_test(&mut self, max_bytes: usize) {
        self.max_payload_bytes = max_bytes;
    }

    #[cfg(test)]
    pub(super) fn payload_bytes(&self) -> usize {
        self.payload_bytes
    }

    #[cfg(test)]
    pub(super) fn detail_cache_stats(&self) -> (u64, u64) {
        (self.detail_cache_hits.get(), self.detail_cache_misses.get())
    }

    #[cfg(test)]
    pub(super) fn item_wrap_count(&self) -> u64 {
        self.item_wrap_count.get()
    }
}

fn append_live_chunk(
    item: &mut ToolItem,
    stream: OutputStream,
    text: &str,
    added_bytes: &mut usize,
) -> bool {
    if item.live_bytes >= MAX_LIVE_BYTES {
        if !item.live_capped {
            item.live_capped = true;
            item.rev = item.rev.wrapping_add(1);
            return true;
        }
        return false;
    }
    let remaining = MAX_LIVE_BYTES - item.live_bytes;
    let slice = if text.len() <= remaining {
        text.to_owned()
    } else {
        item.live_capped = true;
        clip_utf8_bytes(text, remaining)
    };
    if slice.is_empty() {
        return false;
    }
    *added_bytes = added_bytes.saturating_add(slice.len());
    item.live_bytes += slice.len();
    if let Some((last_stream, last_text)) = item.live_chunks.last_mut() {
        if *last_stream == stream {
            last_text.push_str(&slice);
        } else {
            item.live_chunks.push((stream, slice));
        }
    } else {
        item.live_chunks.push((stream, slice));
    }
    item.rev = item.rev.wrapping_add(1);
    true
}

fn subagent_meta_from_restored(tr: &crate::session_restore::RestoredSubagentTrace) -> SubagentMeta {
    SubagentMeta {
        subagent_id: tr.subagent_id.clone(),
        mode: tr.mode.clone(),
        label: tr.label.clone(),
        resolved_model: tr.resolved_model.clone(),
        fallback_reason: tr.fallback_reason.clone(),
        current_step: tr.steps_used,
        max_steps: tr.max_steps,
        phase: tr.final_status.clone(),
        detail: None,
        usage: tr.usage.clone(),
        files_changed: tr.files_changed.clone(),
    }
}

fn activities_from_restored(
    activities: &[crate::session_restore::RestoredActivity],
) -> Vec<ActivityItem> {
    use crate::session_restore::RestoredActivity;
    activities
        .iter()
        .filter_map(|a| match a {
            RestoredActivity::Thought {
                step,
                thought,
                thinking_ms,
            } => Some(ActivityItem::Thought(ThoughtActivity::from_step_thought(
                *step,
                thought,
                *thinking_ms,
            ))),
            RestoredActivity::Message { .. } => None,
            RestoredActivity::Tool {
                timeline_item_id,
                call_id,
                step,
                index,
                tool,
                args,
                ok,
                cancelled,
                output,
                elapsed_ms,
                pruned,
                summary,
                ..
            } => Some(ActivityItem::Tool(ToolItem {
                step: *step,
                index: *index,
                call_id: if call_id.is_empty() {
                    Some(format!("s{step}_c{index}"))
                } else {
                    Some(call_id.clone())
                },
                timeline_item_id: (!timeline_item_id.is_empty()).then(|| timeline_item_id.clone()),
                approval_id: None,
                source: None,
                tool: tool.clone(),
                args: args.clone(),
                status: if *cancelled {
                    ToolStatus::Cancelled
                } else {
                    ToolStatus::Done(*ok)
                },
                started_at: None,
                elapsed_ms: (!*cancelled || *elapsed_ms > 0).then_some(*elapsed_ms),
                live_chunks: Vec::new(),
                live_bytes: 0,
                live_capped: false,
                output: (!*pruned && !*cancelled).then(|| output.clone()),
                ok: Some(if *cancelled { false } else { *ok }),
                summary: summary.clone(),
                subagent: None,
                children: Vec::new(),
                expanded: None,
                show_all_children: false,
                payload_state: if *pruned {
                    PayloadState::PermanentlyPruned
                } else {
                    PayloadState::Loaded
                },
                rev: 1,
            })),
        })
        .collect()
}

/// Target content rows (excluding bottom `───┴───` border) for the live active inline block.
/// Uses remaining empty viewport space below prior transcript lines so initial tool runs
/// start spaciously, while keeping a comfortable ~65% floor when history already fills the screen.
pub(super) fn active_min_block_rows(
    viewport: usize,
    items_above: usize,
    stream_rows: usize,
) -> usize {
    if viewport == 0 {
        return 0;
    }
    let max_content = viewport.saturating_sub(1).max(1);
    let floor = ((viewport * 65) / 100).max(12).min(max_content);
    let unused_below = viewport.saturating_sub(items_above + stream_rows + 1);
    floor.max(unused_below).min(max_content)
}

/// Target content rows for a sealed inline block when expanded (`after_turn == Keep` or clicked).
pub(super) fn sealed_expanded_block_rows(viewport: usize) -> usize {
    if viewport == 0 {
        return 0;
    }
    let max_content = viewport.saturating_sub(2).max(3).min(viewport);
    ((viewport * 55) / 100).max(12).min(max_content)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_block_left(
    block: &ToolBlock,
    left_width: usize,
    inline_split: Option<(u16, u16)>,
    split_active: bool,
    pending_approvals: &std::collections::VecDeque<PendingToolApproval>,
    after_turn: AfterTurnPolicy,
    thoughts_cfg: ThoughtsConfig,
    viewport: usize,
    active_min_rows: Option<usize>,
    spinner: &str,
    highlights: &HighlightCache,
) -> RenderedBlockLeft {
    let w = left_width.max(1);
    if block.is_standalone_thought() {
        return render_standalone_thought_block(block, w, thoughts_cfg, after_turn, spinner);
    }
    if block.is_collapsed() {
        let label = clip(&format!("  {}", block.collapsed_label()), w);
        let line = vec![Span {
            text: label,
            face: Face::MUTED,
        }];
        return RenderedBlockLeft {
            lines: vec![line],
            row_kinds: vec![BlockRowKind::CollapsedHeader],
            has_bottom_border: false,
        };
    }

    let mut lines = Vec::new();
    let mut row_kinds = Vec::new();

    // Header row
    let header_text = clip(&format!("  {}", block.step_range_label()), w);
    lines.push(vec![Span {
        text: header_text,
        face: Face::MUTED,
    }]);
    row_kinds.push(BlockRowKind::Header);

    // Item rows (plus 2-level subagent children and inline single-column approval preview)
    let selected_path = block.selected;
    for (idx, item) in block.items.iter().enumerate() {
        if thoughts_cfg.display == ThoughtsDisplayMode::Off && item.is_thought() {
            continue;
        }
        let is_parent_selected = selected_path == SelectionPath::item(idx);
        lines.push(render_tool_item_row(item, is_parent_selected, w, spinner));
        row_kinds.push(BlockRowKind::ToolItem(idx));

        if let Some(tool) = item.as_tool() {
            if !split_active && tool.status == ToolStatus::Pending {
                let preview_lines = render_single_col_approval_preview(tool, w, highlights);
                for pl in preview_lines {
                    lines.push(pl);
                    row_kinds.push(BlockRowKind::Preview);
                }
            }
            if tool.is_tree_expanded() {
                let (vis_children, hidden_earlier) =
                    tool.visible_child_indices(thoughts_cfg, false);
                if hidden_earlier > 0 {
                    lines.push(render_child_overflow_row(hidden_earlier, w));
                    row_kinds.push(BlockRowKind::ChildOverflow(idx));
                }
                let vis_len = vis_children.len();
                for (pos, cidx) in vis_children.into_iter().enumerate() {
                    if let Some(child) = tool.children.get(cidx) {
                        let is_child_selected = selected_path == SelectionPath::child(idx, cidx);
                        let is_last = pos + 1 == vis_len;
                        lines.push(render_child_item_row(
                            child,
                            is_child_selected,
                            is_last,
                            w,
                            spinner,
                        ));
                        row_kinds.push(BlockRowKind::ChildItem(idx, cidx));
                        if !split_active {
                            if let Some(ct) = child.as_tool() {
                                if ct.status == ToolStatus::Pending {
                                    let preview_lines =
                                        render_single_col_approval_preview(ct, w, highlights);
                                    for pl in preview_lines {
                                        lines.push(pl);
                                        row_kinds.push(BlockRowKind::Preview);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Batch approval action footer (shown while active and pending approvals exist)
    if block.active {
        if let Some(front) = pending_approvals.front() {
            let count = front.call_count.max(1);
            let tool_noun = if count == 1 { "tool" } else { "tools" };
            let queued = if pending_approvals.len() > 1 {
                format!(" (+{} queued)", pending_approvals.len() - 1)
            } else {
                String::new()
            };
            let parts = [
                ("  ", Face::MUTED),
                ("[Y]", Face::HIGHLIGHT_BOLD),
                (&format!(" approve {count} {tool_noun} · "), Face::MUTED),
                ("[N]", Face::DANGER_BOLD),
                (&format!(" reject{queued}"), Face::MUTED),
            ];
            let line = clip_line_spans(&parts, w);
            lines.push(line);
            row_kinds.push(BlockRowKind::ApprovalFooter);
            if let Some(hint) = front.always_allow.as_ref() {
                let is_shell_prefix = matches!(
                    crate::rpc::pb::AlwaysAllowKind::try_from(hint.kind),
                    Ok(crate::rpc::pb::AlwaysAllowKind::ShellPrefix)
                );
                let prefix_label = if is_shell_prefix {
                    " always: "
                } else {
                    " session: "
                };
                let items = if is_shell_prefix && !hint.targets.is_empty() {
                    hint.targets.clone()
                } else {
                    vec![hint.label.clone()]
                };
                for always_line in wrap_always_allow_footer_lines(&items, prefix_label, w) {
                    lines.push(always_line);
                    row_kinds.push(BlockRowKind::ApprovalFooter);
                }
            }
        }
    }

    // Inline split minimum height padding + bottom border
    let mut has_bottom_border = false;
    if let Some((split_left_w, split_right_w)) = inline_split {
        let want_min = if block.active {
            active_min_rows.unwrap_or_else(|| active_min_block_rows(viewport, 0, 0))
        } else if after_turn == AfterTurnPolicy::Keep || block.expanded_override == Some(true) {
            sealed_expanded_block_rows(viewport)
        } else {
            0
        };
        while lines.len() < want_min {
            lines.push(Vec::new());
            row_kinds.push(BlockRowKind::Padding);
        }
        let border = format!(
            "{}┴{}",
            "─".repeat(usize::from(split_left_w)),
            "─".repeat(usize::from(split_right_w))
        );
        lines.push(vec![Span {
            text: border,
            face: Face::SUBTLE,
        }]);
        row_kinds.push(BlockRowKind::BottomBorder);
        has_bottom_border = true;
    }

    RenderedBlockLeft {
        lines,
        row_kinds,
        has_bottom_border,
    }
}

struct ParsedReadFileOutput<'a> {
    start: u64,
    end: u64,
    total: u64,
    header_note: &'a str,
    body: &'a str,
}

fn parse_read_file_header(output: &str) -> Option<ParsedReadFileOutput<'_>> {
    let (first_line, body) = match output.split_once('\n') {
        Some((h, rest)) => (h, rest),
        None => (output, ""),
    };
    let rest = first_line.strip_prefix("File: ")?;
    let (_, after_lparen) = rest.rsplit_once(" (lines ")?;
    let (range_part, after_rparen) = after_lparen.split_once(')')?;
    let (bounds, total_str) = range_part.split_once(" of ")?;
    let (start_str, end_str) = bounds.split_once("..=")?;
    let start = start_str.trim().parse::<u64>().ok()?;
    let end = end_str.trim().parse::<u64>().ok()?;
    let total = total_str.trim().parse::<u64>().ok()?;
    Some(ParsedReadFileOutput {
        start,
        end,
        total,
        header_note: after_rparen.trim(),
        body,
    })
}

/// For long file paths that overflow `max_width`, preserve the trailing filename (`…/render.rs`)
/// so the file identity and line-range suffix remain legible in narrow left panes.
fn clip_preserving_tail(text: &str, max_width: usize) -> String {
    let cleaned = markdown::clean_cow(text);
    if cleaned.width() <= max_width {
        return cleaned.into_owned();
    }
    if !(cleaned.contains('/') || cleaned.contains('\\')) || max_width < 4 {
        return clip(&cleaned, max_width);
    }
    let keep_budget = max_width.saturating_sub(1); // reserve 1 col for `…`
    let mut rev_chars = Vec::new();
    let mut used = 0usize;
    for ch in cleaned.chars().rev() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > keep_budget {
            break;
        }
        used += cw;
        rev_chars.push(ch);
    }
    rev_chars.reverse();
    let mut out = String::with_capacity(rev_chars.len() + 3);
    out.push('…');
    out.extend(rev_chars);
    out
}

fn render_standalone_thought_block(
    block: &ToolBlock,
    width: usize,
    cfg: ThoughtsConfig,
    after_turn: AfterTurnPolicy,
    spinner: &str,
) -> RenderedBlockLeft {
    if cfg.display == ThoughtsDisplayMode::Off {
        return RenderedBlockLeft {
            lines: Vec::new(),
            row_kinds: Vec::new(),
            has_bottom_border: false,
        };
    }
    let Some(thought) = block.items.iter().rev().find_map(ActivityItem::as_thought) else {
        return RenderedBlockLeft {
            lines: Vec::new(),
            row_kinds: Vec::new(),
            has_bottom_border: false,
        };
    };
    let w = width.max(1);
    let metrics = thought.compact_metrics();
    let is_live = thought.status == ToolStatus::Running;
    let is_expandable = thought.availability == ThoughtStatus::Available
        && (!thought.blocks.is_empty() || thought.redacted_count > 0);
    let show_full = match block.expanded_override {
        Some(v) => v && is_expandable,
        None => match cfg.display {
            ThoughtsDisplayMode::Minimal => false,
            ThoughtsDisplayMode::Preview => false,
            ThoughtsDisplayMode::Expanded => {
                is_expandable && (is_live || after_turn != AfterTurnPolicy::Collapse)
            }
            ThoughtsDisplayMode::Off => false,
        },
    };
    let show_preview = !show_full
        && is_live
        && cfg.display == ThoughtsDisplayMode::Preview
        && block.expanded_override != Some(false)
        && is_expandable;

    if !show_full && !show_preview {
        let mut parts: Vec<(String, Face)> = Vec::new();
        if is_live {
            parts.push(("  ▸ ".into(), Face::MUTED));
            parts.push((format!("{spinner} "), Face::ACCENT_BOLD));
            parts.push(("Thinking".into(), Face::MUTED));
            if !metrics.is_empty() {
                parts.push((format!(" · {metrics}"), Face::MUTED));
            }
        } else {
            let prefix = if is_expandable { "  ▸ " } else { "  · " };
            parts.push((prefix.into(), Face::MUTED));
            parts.push(("Thought".into(), Face::MUTED));
            if !metrics.is_empty() {
                parts.push((format!(" · {metrics}"), Face::MUTED));
            }
            let suffix = match thought.availability {
                ThoughtStatus::Available if is_expandable => " · click or Ctrl+O / Alt+T",
                ThoughtStatus::Available => "",
                ThoughtStatus::HiddenByProvider => " (hidden by provider)",
                ThoughtStatus::Pruned => " (pruned after retention)",
                ThoughtStatus::TempStatsOnly => " (temp mode: stats only)",
            };
            if !suffix.is_empty() {
                parts.push((suffix.into(), Face::SUBTLE));
            }
        }
        let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
        return RenderedBlockLeft {
            lines: vec![clip_line_spans(&refs, w)],
            row_kinds: vec![BlockRowKind::CollapsedHeader],
            has_bottom_border: false,
        };
    }

    let mut lines = Vec::new();
    let mut row_kinds = Vec::new();
    let mut header_parts: Vec<(String, Face)> = Vec::new();
    header_parts.push(("  ▾ ".into(), Face::MUTED));
    if is_live {
        header_parts.push((format!("{spinner} "), Face::ACCENT_BOLD));
        header_parts.push(("Thinking".into(), Face::MUTED));
    } else {
        header_parts.push(("Thought".into(), Face::MUTED));
    }
    if !metrics.is_empty() {
        header_parts.push((format!(" · {metrics}"), Face::MUTED));
    }
    header_parts.push((" · click or Alt+T to collapse".into(), Face::SUBTLE));
    let refs: Vec<(&str, Face)> = header_parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
    lines.push(clip_line_spans(&refs, w));
    row_kinds.push(BlockRowKind::Header);

    let body_w = w.saturating_sub(4).max(1);
    let body_lines = render_thought_detail_lines(thought, body_w, false);
    let slice_start = if show_preview {
        body_lines
            .len()
            .saturating_sub(usize::from(cfg.live_preview_lines.max(2)))
    } else {
        0
    };
    for body_line in &body_lines[slice_start..] {
        let mut row = vec![Span {
            text: "  │ ".into(),
            face: Face::SUBTLE,
        }];
        row.extend(body_line.iter().cloned());
        lines.push(clip_rendered_line(&row, w));
        row_kinds.push(BlockRowKind::Preview);
    }
    RenderedBlockLeft {
        lines,
        row_kinds,
        has_bottom_border: false,
    }
}

pub(super) fn render_thought_detail_lines(
    thought: &ThoughtActivity,
    width: usize,
    show_raw_redacted: bool,
) -> Vec<markdown::Line> {
    let w = width.max(1);
    let mut out = Vec::new();
    match thought.availability {
        ThoughtStatus::HiddenByProvider => {
            out.extend(markdown::literal(
                "Reasoning tokens were billed, but the provider did not expose plaintext or redacted blocks.",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::Pruned => {
            out.extend(markdown::literal(
                "Raw thought blocks were pruned after retention (change via /thoughts retention <days|unlimited>).",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::TempStatsOnly => {
            out.extend(markdown::literal(
                "Temporary mode (/temp): only quantitative statistics were persisted.",
                Face::MUTED,
                w,
            ));
            return out;
        }
        ThoughtStatus::Available => {}
    }

    let mut redacted_idx = 0usize;
    for (idx, block) in thought.blocks.iter().enumerate() {
        if idx > 0 {
            out.push(Vec::new());
        }
        match block {
            ThoughtBlock::Plain { text, .. } => {
                let cleaned = markdown::clean_cow(text);
                for raw_line in cleaned.split('\n') {
                    out.extend(markdown::literal(raw_line, Face::THOUGHT, w));
                }
            }
            ThoughtBlock::Redacted { data } => {
                redacted_idx += 1;
                let hash = digest(data.as_bytes());
                let short_hash = &hash[..12.min(hash.len())];
                out.extend(markdown::literal(
                    &format!(
                        "[Redacted Thinking #{redacted_idx} · {} bytes · encrypted by provider]",
                        data.len()
                    ),
                    Face::HEADING,
                    w,
                ));
                out.extend(markdown::literal(
                    &format!("Opaque encrypted payload stored locally (sha256:{short_hash}…)."),
                    Face::MUTED,
                    w,
                ));
                if show_raw_redacted && !data.is_empty() {
                    out.extend(markdown::literal(data, Face::SUBTLE, w));
                }
            }
        }
    }
    if thought.live_capped {
        out.push(Vec::new());
        out.extend(markdown::literal(
            "… (live preview capped at 64 KiB; full thought persisted after step completes)",
            Face::MUTED,
            w,
        ));
    }
    if out.is_empty() {
        out.extend(markdown::literal("(no thought text yet)", Face::MUTED, w));
    }
    out
}

pub(super) fn render_tool_item_row(
    entry: &ActivityItem,
    selected: bool,
    width: usize,
    spinner: &str,
) -> markdown::Line {
    let marker = if selected { "› " } else { "  " };
    let marker_face = if selected {
        Face::ACCENT_BOLD
    } else {
        Face::MUTED
    };
    let item = match entry {
        ActivityItem::Thought(thought) => {
            let (icon, icon_face) = if thought.status == ToolStatus::Running {
                (spinner, Face::ACCENT_BOLD)
            } else {
                (
                    "✦",
                    if selected {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    },
                )
            };
            let label_face = if selected {
                Face::ACCENT_BOLD
            } else {
                Face::MUTED
            };
            let mut parts: Vec<(String, Face)> = vec![
                (marker.into(), marker_face),
                (format!("{icon} "), icon_face),
                ("thought".into(), label_face),
                (format!("  step {}", thought.step), Face::MUTED),
            ];
            let metrics = thought.compact_metrics();
            if !metrics.is_empty() {
                parts.push((format!(" ({metrics})"), Face::MUTED));
            }
            let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
            return clip_line_spans(&refs, width);
        }
        ActivityItem::Tool(tool) => tool,
    };
    let (icon, icon_face) = item.status.icon(spinner);
    let tool_face = if selected {
        Face::ACCENT_BOLD
    } else {
        Face::BOLD
    };
    let mut parts: Vec<(String, Face)> = if item.is_subagent() {
        let caret = if item.is_tree_expanded() {
            "▾ "
        } else {
            "▸ "
        };
        let caret_face = if selected {
            Face::ACCENT_BOLD
        } else {
            Face::MUTED
        };
        if selected {
            vec![
                ("›".into(), Face::ACCENT_BOLD),
                (caret.into(), caret_face),
                (format!("{icon} "), icon_face),
                (item.tool.clone(), tool_face),
            ]
        } else {
            vec![
                (caret.into(), caret_face),
                (format!("{icon} "), icon_face),
                (item.tool.clone(), tool_face),
            ]
        }
    } else {
        vec![
            (marker.into(), marker_face),
            (format!("{icon} "), icon_face),
            (item.tool.clone(), tool_face),
        ]
    };
    let prefix_w: usize = parts.iter().map(|(t, _)| t.width()).sum();
    let target = item.target_summary();
    let mut subagent_err_badge: Option<String> = None;
    let suffix = if item.is_subagent() {
        let mode = item
            .subagent
            .as_ref()
            .map(|m| m.mode.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                crate::tools::SubagentMode::parse_from_json(&item.args)
                    .map(crate::tools::SubagentMode::as_str)
            })
            .unwrap_or("subagent");
        if item.status == ToolStatus::Running {
            let mut segs = vec![mode.to_owned()];
            if let Some(meta) = &item.subagent {
                if !meta.resolved_model.is_empty() {
                    segs.push(clip(&meta.resolved_model, 24));
                }
                if meta.max_steps > 0 && meta.current_step > 0 {
                    segs.push(format!("{}/{}", meta.current_step, meta.max_steps));
                }
            }
            format!(" ({})", segs.join(" · "))
        } else {
            let (tool_n, err_n, _) = item.child_stats();
            let files_n = item.subagent.as_ref().map_or(0, |m| m.files_changed.len());
            let mut segs = vec![mode.to_owned()];
            if tool_n > 0 {
                segs.push(format!(
                    "{tool_n} {}",
                    if tool_n == 1 { "tool" } else { "tools" }
                ));
            }
            if err_n > 0 {
                subagent_err_badge = Some(format!(" · {err_n} err"));
            } else if files_n > 0 {
                segs.push(format!(
                    "{files_n} {}",
                    if files_n == 1 { "file" } else { "files" }
                ));
            }
            if let Some(el) = item.elapsed_display() {
                segs.push(el);
            }
            format!(" ({})", segs.join(" · "))
        }
    } else {
        item.compact_option_suffix()
    };
    let src_suffix = item
        .source
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!(" ({s})"))
        .unwrap_or_default();
    if !target.is_empty() || !suffix.is_empty() {
        parts.push(("  ".into(), Face::MUTED));
        let err_w = subagent_err_badge
            .as_deref()
            .map_or(0, UnicodeWidthStr::width);
        let fixed_w = prefix_w + 2 + suffix.width() + err_w + src_suffix.width();
        let target_budget = width.saturating_sub(fixed_w);
        let fitted_target = if target_budget > 0 && target.width() > target_budget {
            clip_preserving_tail(&target, target_budget)
        } else {
            target
        };
        if !fitted_target.is_empty() {
            parts.push((
                fitted_target,
                if selected { Face::TEXT } else { Face::MUTED },
            ));
        }
        if !suffix.is_empty() {
            if let Some(err_badge) = subagent_err_badge {
                if let Some(without_close) = suffix.strip_suffix(')') {
                    parts.push((without_close.to_owned(), Face::MUTED));
                    parts.push((err_badge, Face::DANGER_BOLD));
                    parts.push((")".into(), Face::MUTED));
                } else {
                    parts.push((suffix, Face::MUTED));
                    parts.push((err_badge, Face::DANGER_BOLD));
                }
            } else {
                let opt_face = if item.tool == "read_file" {
                    if selected {
                        Face::ACCENT
                    } else {
                        Face::MUTED
                    }
                } else {
                    Face::MUTED
                };
                parts.push((suffix, opt_face));
            }
        }
    }
    if !src_suffix.is_empty() {
        parts.push((src_suffix, Face::MUTED));
    }
    let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
    clip_line_spans(&refs, width)
}

pub(super) fn render_child_overflow_row(hidden_count: usize, width: usize) -> markdown::Line {
    let text = format!("… +{hidden_count} earlier (click or Ctrl+O)");
    clip_line_spans(
        &[
            ("    ├─ ", Face::SUBTLE),
            ("· ", Face::MUTED),
            (&text, Face::MUTED),
        ],
        width,
    )
}

pub(super) fn render_child_item_row(
    entry: &ActivityItem,
    selected: bool,
    is_last: bool,
    width: usize,
    spinner: &str,
) -> markdown::Line {
    let branch = if is_last { "└─ " } else { "├─ " };
    let lead = if selected { "  › " } else { "    " };
    let lead_face = if selected {
        Face::ACCENT_BOLD
    } else {
        Face::MUTED
    };
    match entry {
        ActivityItem::Thought(thought) => {
            let (icon, icon_face) = if thought.status == ToolStatus::Running {
                (spinner, Face::ACCENT_BOLD)
            } else {
                (
                    "✦",
                    if selected {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    },
                )
            };
            let label_face = if selected {
                Face::ACCENT_BOLD
            } else {
                Face::MUTED
            };
            let mut parts: Vec<(String, Face)> = vec![
                (lead.into(), lead_face),
                (branch.into(), Face::SUBTLE),
                (format!("{icon} "), icon_face),
                ("thought".into(), label_face),
                (format!(" · step {}", thought.step), Face::MUTED),
            ];
            let metrics = thought.compact_metrics();
            if !metrics.is_empty() {
                parts.push((format!(" ({metrics})"), Face::MUTED));
            }
            let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
            clip_line_spans(&refs, width)
        }
        ActivityItem::Tool(item) => {
            let (icon, icon_face) = item.status.icon(spinner);
            let tool_face = if selected {
                Face::ACCENT_BOLD
            } else {
                Face::TEXT
            };
            let mut parts: Vec<(String, Face)> = vec![
                (lead.into(), lead_face),
                (branch.into(), Face::SUBTLE),
                (format!("{icon} "), icon_face),
                (item.tool.clone(), tool_face),
            ];
            let target = item.target_summary();
            let opt_suffix = item.compact_option_suffix();
            let elapsed = item.elapsed_display();
            let elapsed_w = elapsed.as_deref().map_or(0, |e| e.width() + 2);
            let prefix_w: usize = parts.iter().map(|(t, _)| t.width()).sum();
            if !target.is_empty() || !opt_suffix.is_empty() {
                parts.push((" ".into(), Face::MUTED));
                let fixed_w = prefix_w + 1 + opt_suffix.width() + elapsed_w;
                let target_budget = width.saturating_sub(fixed_w);
                let fitted = if target_budget > 0 && target.width() > target_budget {
                    clip_preserving_tail(&target, target_budget)
                } else {
                    target
                };
                if !fitted.is_empty() {
                    parts.push((fitted, if selected { Face::TEXT } else { Face::MUTED }));
                }
                if !opt_suffix.is_empty() {
                    parts.push((opt_suffix, Face::MUTED));
                }
            }
            if let Some(el) = elapsed {
                parts.push((format!("  {el}"), Face::SUBTLE));
            }
            let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
            clip_line_spans(&refs, width)
        }
    }
}

fn render_single_col_approval_preview(
    item: &ToolItem,
    width: usize,
    highlights: &HighlightCache,
) -> Vec<markdown::Line> {
    let call_val = json!({ "tool": item.tool, "args": item.args });
    let preview = crate::cli::describe_tool_approval_call(&call_val);
    let path_lang = item.args["path"]
        .as_str()
        .and_then(|p| SupportedLanguage::from_path(Path::new(p)));
    let mut out = Vec::new();
    if !preview.detail.is_empty() && (preview.detail_muted || preview.detail.contains('(')) {
        let face = if preview.detail_muted {
            Face::MUTED
        } else {
            Face::TEXT
        };
        let detail = preview.detail.trim_start_matches(": ").trim_start();
        out.push(clip_line_spans(
            &[("      ", Face::MUTED), (detail, face)],
            width,
        ));
    }
    for block in preview.blocks {
        let (face, diff_bg, block_lang) = match block.kind {
            crate::cli::ToolPreviewKind::Removed => (
                Face::DANGER.with_diff_bg(DiffBg::Removed),
                DiffBg::Removed,
                path_lang,
            ),
            crate::cli::ToolPreviewKind::Added => (
                Face::HIGHLIGHT.with_diff_bg(DiffBg::Added),
                DiffBg::Added,
                path_lang,
            ),
            crate::cli::ToolPreviewKind::Code => (Face::CODE, DiffBg::None, path_lang),
            crate::cli::ToolPreviewKind::Command => {
                (Face::CODE, DiffBg::None, Some(SupportedLanguage::Bash))
            }
            crate::cli::ToolPreviewKind::Muted => (Face::MUTED, DiffBg::None, None),
        };
        let cleaned = markdown::clean_cow(&block.text);
        let hl_doc = block_lang.and_then(|lang| {
            match highlights.lookup_or_schedule(HighlightLang::Code(lang), &cleaned) {
                Lookup::Ready(doc) => Some(doc),
                Lookup::Pending | Lookup::Unsupported => None,
            }
        });
        let token_lines = hl_doc.as_deref().and_then(HighlightedDoc::code_lines);
        let all_lines: Vec<&str> = cleaned.split('\n').collect();
        let cap = block.max_lines.min(6);
        if all_lines.is_empty() || (all_lines.len() == 1 && all_lines[0].is_empty()) {
            out.push(clip_line_spans(
                &[(block.prefix, face), ("(empty)", Face::MUTED)],
                width,
            ));
        } else {
            for (idx, line) in all_lines.iter().take(cap).enumerate() {
                if let Some(tokens) = token_lines.and_then(|tl| tl.get(idx)) {
                    let prefix_face = match block.kind {
                        crate::cli::ToolPreviewKind::Removed => {
                            Face::DANGER_BOLD.with_diff_bg(DiffBg::Removed)
                        }
                        crate::cli::ToolPreviewKind::Added => {
                            Face::HIGHLIGHT_BOLD.with_diff_bg(DiffBg::Added)
                        }
                        _ => face,
                    };
                    let mut parts = vec![(block.prefix, prefix_face)];
                    parts.extend(highlight::line_spans(line, tokens, diff_bg));
                    out.push(clip_line_spans(&parts, width));
                } else {
                    out.push(clip_line_spans(
                        &[(block.prefix, face), (*line, face)],
                        width,
                    ));
                }
            }
            if all_lines.len() > cap {
                let rem = format!("… ({} more line(s))", all_lines.len() - cap);
                out.push(clip_line_spans(
                    &[(block.prefix, face), (&rem, Face::MUTED)],
                    width,
                ));
            }
        }
    }
    out.push(clip_line_spans(
        &[("      Ctrl+O: full view", Face::MUTED)],
        width,
    ));
    out
}

pub(super) fn inspector_header_line(
    block: &ToolBlock,
    width: usize,
    spinner: &str,
) -> markdown::Line {
    let total = block.items.len();
    if block.follow_tool && total > 1 && block.selected.child.is_none() {
        let running = block
            .items
            .iter()
            .filter(|i| i.status() == ToolStatus::Running)
            .count();
        let pending = block
            .items
            .iter()
            .filter(|i| i.status() == ToolStatus::Pending)
            .count();
        let title = if block.active { "Live Feed" } else { "Feed" };
        let (status_text, status_face) = if running > 0 {
            (format!("{spinner} {running} running"), Face::ACCENT_BOLD)
        } else if pending > 0 {
            (format!("? {pending} pending"), Face::HIGHLIGHT_BOLD)
        } else {
            (format_elapsed_ms(block.total_elapsed_ms()), Face::MUTED)
        };
        let noun = if block.has_thoughts() {
            "items"
        } else {
            "tools"
        };
        let parts: Vec<(String, Face)> = vec![
            (" Inspector · ".into(), Face::MUTED),
            (title.into(), Face::ACCENT_BOLD),
            (format!(" · {total} {noun} · "), Face::MUTED),
            (status_text, status_face),
        ];
        let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
        return clip_line_spans(&refs, width);
    }
    let Some((parent_entry, child_opt)) = block.selected_entry() else {
        return clip_line_spans(&[(" Inspector", Face::MUTED)], width);
    };
    if let (Some(parent_tool), Some(child_entry)) = (parent_entry.as_tool(), child_opt) {
        let cidx = block.selected.child.unwrap_or(0) + 1;
        let ctotal = parent_tool.children.len();
        let parent_label = clip(&parent_tool.target_summary(), 24);
        match child_entry {
            ActivityItem::Thought(thought) => {
                let metrics = thought.compact_metrics();
                let mut parts: Vec<(String, Face)> = vec![
                    (
                        format!(
                            " Inspector · {} [{parent_label}] › [{cidx}/{ctotal}] ",
                            parent_tool.tool
                        ),
                        Face::MUTED,
                    ),
                    ("thought".into(), Face::ACCENT_BOLD),
                    (format!(" · step {}", thought.step), Face::TEXT),
                ];
                if !metrics.is_empty() {
                    parts.push((" · ".into(), Face::MUTED));
                    parts.push((metrics, Face::MUTED));
                }
                let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
                return clip_line_spans(&refs, width);
            }
            ActivityItem::Tool(child) => {
                let (_, icon_face) = child.status.icon(spinner);
                let status_text = match child.elapsed_display() {
                    Some(el) => format!("{} {el}", child.status.label()),
                    None => child.status.label().to_owned(),
                };
                let mut parts: Vec<(String, Face)> = vec![
                    (
                        format!(
                            " Inspector · {} [{parent_label}] › [{cidx}/{ctotal}] ",
                            parent_tool.tool
                        ),
                        Face::MUTED,
                    ),
                    (child.tool.clone(), Face::ACCENT_BOLD),
                ];
                let target = child.target_summary();
                if !target.is_empty() {
                    let target_budget = width / 4;
                    if target_budget >= 8 {
                        parts.push((" · ".into(), Face::MUTED));
                        parts.push((clip_preserving_tail(&target, target_budget), Face::TEXT));
                    }
                }
                parts.push((" · ".into(), Face::MUTED));
                parts.push((status_text, icon_face));
                let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
                return clip_line_spans(&refs, width);
            }
        }
    }
    let entry = parent_entry;
    let idx = block.selected.item.min(total.saturating_sub(1)) + 1;
    let item = match entry {
        ActivityItem::Thought(thought) => {
            let metrics = thought.compact_metrics();
            let mut parts: Vec<(String, Face)> = vec![
                (format!(" Inspector · [{idx}/{total}] "), Face::MUTED),
                ("thought".into(), Face::ACCENT_BOLD),
                (format!(" · step {}", thought.step), Face::TEXT),
            ];
            if !metrics.is_empty() {
                parts.push((" · ".into(), Face::MUTED));
                parts.push((metrics, Face::MUTED));
            }
            let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
            return clip_line_spans(&refs, width);
        }
        ActivityItem::Tool(tool) => tool,
    };
    let (_, icon_face) = item.status.icon(spinner);
    let status_text = match item.elapsed_display() {
        Some(el) => format!("{} {el}", item.status.label()),
        None => item.status.label().to_owned(),
    };
    let mut parts: Vec<(String, Face)> = vec![
        (format!(" Inspector · [{idx}/{total}] "), Face::MUTED),
        (item.tool.clone(), Face::ACCENT_BOLD),
    ];
    let target = item.target_summary();
    let range_label = item.read_file_range_label();
    let opt_suffix = if range_label.is_some() {
        String::new()
    } else {
        item.compact_option_suffix()
    };
    if !target.is_empty() {
        let target_budget = width / 3;
        if target_budget >= 8 {
            parts.push((" · ".into(), Face::MUTED));
            parts.push((clip_preserving_tail(&target, target_budget), Face::TEXT));
        }
    }
    if let Some(range) = range_label {
        parts.push((" · ".into(), Face::MUTED));
        parts.push((range, Face::ACCENT));
    } else if !opt_suffix.is_empty() {
        parts.push((opt_suffix, Face::MUTED));
    }
    parts.push((" · ".into(), Face::MUTED));
    parts.push((status_text, icon_face));
    let refs: Vec<(&str, Face)> = parts.iter().map(|(t, f)| (t.as_str(), *f)).collect();
    clip_line_spans(&refs, width)
}

pub(super) fn inspector_footer_line(
    block: &ToolBlock,
    has_active_block: bool,
    total_lines: usize,
    body_rows: usize,
    eff_scroll: usize,
    width: usize,
) -> (markdown::Line, Option<(usize, usize, InspectorBadgeAction)>) {
    let max_scroll = total_lines.saturating_sub(body_rows.max(1));
    let eff_scroll = eff_scroll.min(max_scroll);
    let pct = if max_scroll == 0 {
        100
    } else {
        let bottom_shown = total_lines.saturating_sub(eff_scroll);
        ((bottom_shown * 100) / total_lines.max(1)).clamp(1, 100)
    };
    let (badge, badge_face, action) = if block.active {
        if !block.follow_tool {
            let label = if eff_scroll > 0 {
                format!("[▶ Follow {pct}%]")
            } else {
                "[▶ Follow]".to_owned()
            };
            (
                label,
                Face::ACCENT_BOLD,
                Some(InspectorBadgeAction::ToggleFollow),
            )
        } else if eff_scroll > 0 {
            (
                format!("[↓ Live {pct}%]"),
                Face::ACCENT_BOLD,
                Some(InspectorBadgeAction::JumpToBottom),
            )
        } else {
            (
                "[● Follow]".to_owned(),
                Face::HIGHLIGHT,
                Some(InspectorBadgeAction::ToggleFollow),
            )
        }
    } else if has_active_block {
        (
            "[▶ Follow]".to_owned(),
            Face::ACCENT_BOLD,
            Some(InspectorBadgeAction::ToggleFollow),
        )
    } else if eff_scroll > 0 {
        (
            format!("[↓ Bottom {pct}%]"),
            Face::ACCENT_BOLD,
            Some(InspectorBadgeAction::JumpToBottom),
        )
    } else {
        (format!("[{pct}%]"), Face::MUTED, None)
    };
    let left_hint = if (block.active && !block.follow_tool) || (!block.active && has_active_block) {
        " ←/→ tool · Alt+L follow · Ctrl+O"
    } else {
        " ←/→ tool · Alt+↑↓ · Ctrl+O"
    };
    let badge_clean = clip(&badge, width);
    let badge_w = badge_clean.width();
    let left_budget = width.saturating_sub(badge_w + 1);
    let left_text = if left_budget >= 8 {
        clip(left_hint, left_budget)
    } else {
        String::new()
    };
    let left_w = left_text.width();
    let pad = width.saturating_sub(left_w + badge_w);
    let mut line = Vec::new();
    if !left_text.is_empty() {
        line.push(Span {
            text: left_text,
            face: Face::MUTED,
        });
    }
    if pad > 0 {
        line.push(Span {
            text: " ".repeat(pad),
            face: Face::MUTED,
        });
    }
    let badge_start = left_w + pad;
    if !badge_clean.is_empty() {
        line.push(Span {
            text: badge_clean,
            face: badge_face,
        });
    }
    let hit = action.map(|act| (badge_start, badge_start + badge_w, act));
    (line, hit)
}

fn wrap_always_allow_footer_lines(
    prefixes: &[String],
    prefix_label: &str,
    max_width: usize,
) -> Vec<markdown::Line> {
    use unicode_width::UnicodeWidthChar;
    if prefixes.is_empty() || max_width == 0 {
        return Vec::new();
    }
    let mut out: Vec<markdown::Line> = Vec::new();
    let mut line: markdown::Line = Vec::new();
    let mut used = 0usize;
    let mut has_item_on_line = false;

    let full_header = [
        ("  ", Face::MUTED),
        ("[A]", Face::ACCENT_BOLD),
        (prefix_label, Face::MUTED),
    ];
    let compact_header = [
        ("  ", Face::MUTED),
        ("[A]", Face::ACCENT_BOLD),
        (" ", Face::MUTED),
    ];
    let full_header_w = 5 + prefix_label.width();
    let header: &[(&str, Face)] = if full_header_w <= max_width {
        &full_header
    } else if 6 <= max_width {
        &compact_header
    } else {
        &[("[A]", Face::ACCENT_BOLD)]
    };
    for &(text, face) in header {
        let w = text.width();
        if used + w <= max_width {
            push_span(&mut line, text, face);
            used += w;
        }
    }
    let cont_indent = if max_width > 12 {
        "      "
    } else if max_width > 4 {
        "  "
    } else {
        ""
    };
    let cont_indent_w = cont_indent.width();

    let flush_and_indent = |out: &mut Vec<markdown::Line>,
                            line: &mut markdown::Line,
                            used: &mut usize,
                            has_item: &mut bool| {
        if !line.is_empty() {
            out.push(std::mem::take(line));
        }
        *used = 0;
        *has_item = false;
        if !cont_indent.is_empty() && cont_indent_w < max_width {
            push_span(line, cont_indent, Face::MUTED);
            *used = cont_indent_w;
        }
    };

    for (idx, raw) in prefixes.iter().enumerate() {
        let is_last = idx + 1 == prefixes.len();
        let sep = if is_last { "" } else { ", " };
        let cleaned: String = markdown::clean_cow(raw)
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\r' | '\t'))
            .map(|ch| {
                if matches!(ch, '\n' | '\r' | '\t') {
                    ' '
                } else {
                    ch
                }
            })
            .collect();
        let item_w = cleaned.width();
        let sep_w = sep.width();

        // Wrap to the next line if the item (plus separator) won't fit on the current line,
        // including when it's the first item after the header but fits whole on a continuation line.
        let need_wrap = if has_item_on_line {
            used + item_w + sep_w > max_width
        } else {
            used > cont_indent_w
                && used + item_w + sep_w > max_width
                && cont_indent_w + item_w + sep_w <= max_width
        };
        if need_wrap {
            flush_and_indent(&mut out, &mut line, &mut used, &mut has_item_on_line);
        }

        if used + item_w <= max_width {
            push_span(&mut line, &cleaned, Face::ACCENT);
            used += item_w;
            has_item_on_line = true;
        } else {
            // Single prefix wider than remaining line: wrap by character without ever exceeding max_width.
            let mut chunk = String::new();
            for ch in cleaned.chars() {
                let cw = ch.width().unwrap_or(0);
                if used + cw > max_width {
                    if !chunk.is_empty() {
                        push_span(&mut line, &chunk, Face::ACCENT);
                        chunk.clear();
                    }
                    if used > 0 {
                        flush_and_indent(&mut out, &mut line, &mut used, &mut has_item_on_line);
                    }
                    // If even continuation indent + ch exceeds max_width, drop indent on this row.
                    if used + cw > max_width && used > 0 {
                        line.clear();
                        used = 0;
                    }
                }
                chunk.push(ch);
                used += cw;
                has_item_on_line = true;
            }
            if !chunk.is_empty() {
                push_span(&mut line, &chunk, Face::ACCENT);
            }
        }

        if !sep.is_empty() {
            if used + sep_w <= max_width {
                push_span(&mut line, sep, Face::MUTED);
                used += sep_w;
            } else if used < max_width {
                push_span(&mut line, ",", Face::MUTED);
                flush_and_indent(&mut out, &mut line, &mut used, &mut has_item_on_line);
            } else {
                flush_and_indent(&mut out, &mut line, &mut used, &mut has_item_on_line);
                if used + sep_w <= max_width {
                    push_span(&mut line, ", ", Face::MUTED);
                    used += sep_w;
                } else if used < max_width {
                    push_span(&mut line, ",", Face::MUTED);
                    used += 1;
                }
            }
        }
    }

    if !line.is_empty() {
        out.push(line);
    }
    out
}

pub(super) fn clip_line_spans(parts: &[(&str, Face)], max_width: usize) -> markdown::Line {
    use unicode_width::UnicodeWidthChar;
    let mut out: markdown::Line = Vec::new();
    let mut used = 0usize;
    for (raw, face) in parts {
        let cleaned = markdown::clean_cow(raw);
        let mut kept = String::new();
        for ch in cleaned.chars() {
            let ch = if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            };
            if ch.is_control() {
                continue;
            }
            let cw = ch.width().unwrap_or(0);
            if used + cw > max_width {
                if !kept.is_empty() {
                    push_span(&mut out, &kept, *face);
                }
                return out;
            }
            used += cw;
            kept.push(ch);
        }
        if !kept.is_empty() {
            push_span(&mut out, &kept, *face);
        }
        if used >= max_width {
            break;
        }
    }
    out
}

pub(super) fn clip_rendered_line(line: &markdown::Line, max_width: usize) -> markdown::Line {
    let refs: Vec<(&str, Face)> = line.iter().map(|s| (s.text.as_str(), s.face)).collect();
    clip_line_spans(&refs, max_width)
}

fn push_span(out: &mut markdown::Line, text: &str, face: Face) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut().filter(|s| s.face == face) {
        last.text.push_str(text);
    } else {
        out.push(Span {
            text: text.to_owned(),
            face,
        });
    }
}

fn lookup_code_doc(
    lang: Option<SupportedLanguage>,
    cleaned: &str,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) -> Option<Arc<HighlightedDoc>> {
    let lang = lang?;
    match highlights.lookup_or_schedule(HighlightLang::Code(lang), cleaned) {
        Lookup::Ready(doc) => Some(doc),
        Lookup::Pending => {
            *had_pending = true;
            None
        }
        Lookup::Unsupported => None,
    }
}

fn push_highlighted_plain_code(
    out: &mut Vec<markdown::Line>,
    text: &str,
    fallback_face: Face,
    width: usize,
    lang: Option<SupportedLanguage>,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(text);
    let doc = lookup_code_doc(lang, &cleaned, highlights, had_pending);
    let token_lines = doc.as_deref().and_then(HighlightedDoc::code_lines);
    for (i, raw_line) in cleaned.split('\n').enumerate() {
        if let Some(tokens) = token_lines.and_then(|tl| tl.get(i)) {
            let parts = highlight::line_spans(raw_line, tokens, DiffBg::None);
            out.extend(markdown::spans(&parts, width));
        } else {
            out.extend(markdown::literal(raw_line, fallback_face, width));
        }
    }
}

fn push_numbered_code(
    out: &mut Vec<markdown::Line>,
    text: &str,
    start_line: usize,
    width: usize,
    lang: Option<SupportedLanguage>,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(text);
    let doc = lookup_code_doc(lang, &cleaned, highlights, had_pending);
    let token_lines = doc.as_deref().and_then(HighlightedDoc::code_lines);
    for (i, raw_line) in cleaned.split('\n').enumerate() {
        let line_no = start_line + i;
        let prefix = format!("{line_no:>4} │ ");
        if let Some(tokens) = token_lines.and_then(|tl| tl.get(i)) {
            let parts = highlight::line_spans(raw_line, tokens, DiffBg::None);
            out.extend(markdown::prefixed_spans(
                &prefix,
                Face::MUTED,
                &parts,
                width,
            ));
        } else {
            out.extend(markdown::prefixed(
                &prefix,
                Face::MUTED,
                raw_line,
                Face::CODE,
                width,
            ));
        }
    }
}

/// Renders `read_file` / `find_symbol` output: if lines already have `N | code` numbering
/// from `ReadFileTool`, style the existing gutter cleanly without double-numbering and style
/// trailing `... [N more line(s)...]` continuation hints in `Face::MUTED`.
#[allow(clippy::too_many_arguments)]
fn push_prenumbered_or_plain_code(
    out: &mut Vec<markdown::Line>,
    text: &str,
    start_line: usize,
    width: usize,
    lang: Option<SupportedLanguage>,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(text);
    let has_own_nums = cleaned.lines().next().is_some_and(|l| {
        l.split_once(" | ").is_some_and(|(num, _)| {
            !num.trim().is_empty() && num.trim().bytes().all(|b| b.is_ascii_digit())
        })
    });
    if !has_own_nums {
        push_numbered_code(
            out,
            &cleaned,
            start_line,
            width,
            lang,
            highlights,
            had_pending,
        );
        return;
    }

    enum ReadRow<'a> {
        Continuation(&'a str),
        Numbered { num: &'a str, code: &'a str },
        Raw(&'a str),
    }

    let mut rows = Vec::new();
    let mut pure_code_lines = Vec::new();
    for raw_line in cleaned.split('\n') {
        if raw_line.starts_with("... [") {
            rows.push(ReadRow::Continuation(raw_line));
        } else if let Some((num, code)) = raw_line.split_once(" | ") {
            let trimmed = num.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                pure_code_lines.push(code);
                rows.push(ReadRow::Numbered { num: trimmed, code });
            } else {
                pure_code_lines.push(raw_line);
                rows.push(ReadRow::Raw(raw_line));
            }
        } else {
            pure_code_lines.push(raw_line);
            rows.push(ReadRow::Raw(raw_line));
        }
    }

    let doc = if lang.is_some() && !pure_code_lines.is_empty() {
        let joined = pure_code_lines.join("\n");
        lookup_code_doc(lang, &joined, highlights, had_pending)
    } else {
        None
    };
    let token_lines = doc.as_deref().and_then(HighlightedDoc::code_lines);
    let mut code_idx = 0usize;
    for row in rows {
        match row {
            ReadRow::Continuation(raw_line) => {
                out.extend(markdown::literal(raw_line, Face::MUTED, width));
            }
            ReadRow::Numbered { num, code } => {
                let prefix = format!("{num:>4} │ ");
                if let Some(tokens) = token_lines.and_then(|tl| tl.get(code_idx)) {
                    let parts = highlight::line_spans(code, tokens, DiffBg::None);
                    out.extend(markdown::prefixed_spans(
                        &prefix,
                        Face::MUTED,
                        &parts,
                        width,
                    ));
                } else {
                    out.extend(markdown::prefixed(
                        &prefix,
                        Face::MUTED,
                        code,
                        Face::CODE,
                        width,
                    ));
                }
                code_idx += 1;
            }
            ReadRow::Raw(raw_line) => {
                if let Some(tokens) = token_lines.and_then(|tl| tl.get(code_idx)) {
                    let parts = highlight::line_spans(raw_line, tokens, DiffBg::None);
                    out.extend(markdown::spans(&parts, width));
                } else {
                    out.extend(markdown::literal(raw_line, Face::CODE, width));
                }
                code_idx += 1;
            }
        }
    }
}

fn render_item_detail_lines(
    item: &ToolItem,
    width: usize,
    zoom_mode: bool,
    highlights: &HighlightCache,
) -> (Vec<markdown::Line>, bool) {
    let w = width.max(1);
    let mut out = Vec::new();
    let mut had_pending = false;
    if matches!(
        item.payload_state,
        PayloadState::Pruned | PayloadState::PermanentlyPruned
    ) || (item.payload_state == PayloadState::Hydrating && item.output.is_none())
    {
        let target = item.target_summary();
        if !target.is_empty() {
            out.extend(markdown::prefixed(
                "Target: ",
                Face::MUTED,
                &target,
                Face::TEXT,
                w,
            ));
        }
        let status_summary = match item.elapsed_display() {
            Some(el) => format!("{} ({el})", item.status.label()),
            None => item.status.label().to_owned(),
        };
        out.extend(markdown::prefixed(
            "Status: ",
            Face::MUTED,
            &status_summary,
            Face::TEXT,
            w,
        ));
        out.push(Vec::new());
        let notice = match item.payload_state {
            PayloadState::Pruned => "Output unloaded from memory · select to reload from history",
            PayloadState::Hydrating => "Loading full output from session history…",
            PayloadState::PermanentlyPruned => "Details pruned after retention",
            PayloadState::Loaded | PayloadState::Truncated => unreachable!(),
        };
        out.extend(markdown::literal(notice, Face::MUTED, w));
        return (out, false);
    }

    let args = &item.args;
    match item.tool.as_str() {
        "edit_file" => {
            let path = args["path"].as_str().unwrap_or("");
            let lang = SupportedLanguage::from_path(Path::new(path));
            let replace_all = args["replace_all"].as_bool().unwrap_or(false);
            let meta = if replace_all {
                format!("{path} (replace_all)")
            } else {
                path.to_owned()
            };
            if !meta.is_empty() {
                out.extend(markdown::literal(&meta, Face::ACCENT_BOLD, w));
            }
            if let Some(old_text) = args["old_text"].as_str() {
                let cleaned = markdown::clean_cow(old_text);
                let doc = lookup_code_doc(lang, &cleaned, highlights, &mut had_pending);
                let token_lines = doc.as_deref().and_then(HighlightedDoc::code_lines);
                let gutter_face = Face::DANGER_BOLD.with_diff_bg(DiffBg::Removed);
                let plain_face = Face::DANGER.with_diff_bg(DiffBg::Removed);
                for (i, line) in cleaned.split('\n').enumerate() {
                    if let Some(tokens) = token_lines.and_then(|tl| tl.get(i)) {
                        let parts = highlight::line_spans(line, tokens, DiffBg::Removed);
                        out.extend(markdown::prefixed_spans("- ", gutter_face, &parts, w));
                    } else {
                        out.extend(markdown::prefixed("- ", gutter_face, line, plain_face, w));
                    }
                }
            }
            if let Some(new_text) = args["new_text"].as_str() {
                let cleaned = markdown::clean_cow(new_text);
                let doc = lookup_code_doc(lang, &cleaned, highlights, &mut had_pending);
                let token_lines = doc.as_deref().and_then(HighlightedDoc::code_lines);
                let gutter_face = Face::HIGHLIGHT_BOLD.with_diff_bg(DiffBg::Added);
                let plain_face = Face::HIGHLIGHT.with_diff_bg(DiffBg::Added);
                for (i, line) in cleaned.split('\n').enumerate() {
                    if let Some(tokens) = token_lines.and_then(|tl| tl.get(i)) {
                        let parts = highlight::line_spans(line, tokens, DiffBg::Added);
                        out.extend(markdown::prefixed_spans("+ ", gutter_face, &parts, w));
                    } else {
                        out.extend(markdown::prefixed("+ ", gutter_face, line, plain_face, w));
                    }
                }
            }
            append_output_section(&mut out, item, w, "Result");
        }
        "write_file" => {
            let path = args["path"].as_str().unwrap_or("");
            let lang = SupportedLanguage::from_path(Path::new(path));
            let content = args["content"].as_str().unwrap_or("");
            let line_count = content.lines().count();
            out.extend(markdown::literal(
                &format!("{path} · {line_count} lines · {} bytes", content.len()),
                Face::ACCENT_BOLD,
                w,
            ));
            if !content.is_empty() {
                push_numbered_code(&mut out, content, 1, w, lang, highlights, &mut had_pending);
            }
            append_output_section(&mut out, item, w, "Result");
        }
        "read_file" => {
            let mut meta = item.target_summary();
            let lang = SupportedLanguage::from_path(Path::new(&meta));
            let parsed_read = item.output.as_deref().and_then(parse_read_file_header);
            if let Some(range) = item.read_file_range_label() {
                if !meta.is_empty() {
                    meta.push_str(" · ");
                }
                meta.push_str(&range);
            }
            if !meta.is_empty() {
                out.extend(markdown::literal(&meta, Face::ACCENT_BOLD, w));
            }
            if let Some(parsed) = parsed_read {
                if !parsed.header_note.is_empty() {
                    out.extend(markdown::literal(parsed.header_note, Face::MUTED, w));
                }
                if !parsed.body.is_empty() {
                    push_prenumbered_or_plain_code(
                        &mut out,
                        parsed.body,
                        parsed.start as usize,
                        w,
                        lang,
                        highlights,
                        &mut had_pending,
                    );
                }
            } else if let Some(output) = &item.output {
                if item.ok == Some(false) {
                    out.extend(markdown::literal(output, Face::DANGER, w));
                } else {
                    let start = args["start_line"].as_u64().unwrap_or(1) as usize;
                    push_prenumbered_or_plain_code(
                        &mut out,
                        output,
                        start,
                        w,
                        lang,
                        highlights,
                        &mut had_pending,
                    );
                }
            } else {
                out.extend(markdown::literal(
                    match item.status {
                        ToolStatus::Pending => "(awaiting approval)",
                        ToolStatus::Running => "(reading…)",
                        _ => "(no output)",
                    },
                    Face::MUTED,
                    w,
                ));
            }
        }
        "find_symbol" => {
            let mut meta = vec![item.target_summary()];
            if let Some(path) = args["path"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("path={path}"));
            }
            if args["include_body"].as_bool() == Some(true) {
                meta.push("include_body=true".into());
            }
            let meta_str = meta
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !meta_str.is_empty() {
                out.extend(markdown::literal(&meta_str, Face::ACCENT_BOLD, w));
            }
            if let Some(output) = &item.output {
                if item.ok == Some(false) {
                    out.extend(markdown::literal(output, Face::DANGER, w));
                } else {
                    render_ast_find_symbol(&mut out, output, w, highlights, &mut had_pending);
                }
            } else {
                out.extend(markdown::literal(
                    match item.status {
                        ToolStatus::Pending => "(awaiting approval)",
                        ToolStatus::Running => "(searching AST…)",
                        _ => "(no output)",
                    },
                    Face::MUTED,
                    w,
                ));
            }
        }
        "run_shell" => {
            let cmd = args["command"].as_str().unwrap_or("");
            let cleaned_cmd = markdown::clean_cow(cmd);
            let cmd_doc = lookup_code_doc(
                Some(SupportedLanguage::Bash),
                &cleaned_cmd,
                highlights,
                &mut had_pending,
            );
            let cmd_tokens = cmd_doc.as_deref().and_then(HighlightedDoc::code_lines);
            for (idx, line) in cleaned_cmd.split('\n').enumerate() {
                let pfx = if idx == 0 { "$ " } else { "  " };
                if let Some(tokens) = cmd_tokens.and_then(|tl| tl.get(idx)) {
                    let parts = highlight::line_spans(line, tokens, DiffBg::None);
                    out.extend(markdown::prefixed_spans(pfx, Face::ACCENT_BOLD, &parts, w));
                } else {
                    out.extend(markdown::prefixed(
                        pfx,
                        Face::ACCENT_BOLD,
                        line,
                        Face::CODE_BOLD,
                        w,
                    ));
                }
            }
            let mut shell_opts = Vec::new();
            if let Some(cwd) = args["cwd"].as_str().filter(|s| !s.is_empty()) {
                shell_opts.push(format!("cwd={cwd}"));
            }
            if let Some(timeout) = args["timeout_secs"].as_u64() {
                shell_opts.push(format!("timeout={timeout}s"));
            }
            if !shell_opts.is_empty() {
                out.extend(markdown::literal(&shell_opts.join(" · "), Face::MUTED, w));
            }
            if let Some(output) = &item.output {
                if !output.is_empty() {
                    let cleaned_out = markdown::clean_cow(output);
                    if item.ok != Some(false) && highlight::looks_like_unified_diff(&cleaned_out) {
                        let doc = match highlights
                            .lookup_or_schedule(HighlightLang::UnifiedDiff, &cleaned_out)
                        {
                            Lookup::Ready(doc) => Some(doc),
                            Lookup::Pending => {
                                had_pending = true;
                                None
                            }
                            Lookup::Unsupported => None,
                        };
                        highlight::push_unified_diff(&mut out, &cleaned_out, doc.as_deref(), w);
                    } else {
                        let mut in_stderr = false;
                        for raw_line in cleaned_out.split('\n') {
                            if raw_line.starts_with("STDERR:") || raw_line == "--- stderr ---" {
                                in_stderr = true;
                                out.extend(markdown::literal(raw_line, Face::DANGER_BOLD, w));
                                continue;
                            } else if raw_line.starts_with("STDOUT:")
                                || raw_line == "--- stdout ---"
                            {
                                in_stderr = false;
                                out.extend(markdown::literal(raw_line, Face::MUTED, w));
                                continue;
                            }
                            let face = if in_stderr
                                || item.ok == Some(false) && raw_line.starts_with("error")
                            {
                                Face::DANGER
                            } else {
                                Face::TEXT
                            };
                            out.extend(markdown::literal(raw_line, face, w));
                        }
                    }
                } else if !item.live_chunks.is_empty() {
                    append_live_chunks(&mut out, item, w);
                }
            } else if !item.live_chunks.is_empty() {
                append_live_chunks(&mut out, item, w);
            } else if item.status == ToolStatus::Running {
                out.extend(markdown::literal("(running…)", Face::MUTED, w));
            }
        }
        "start_process" | "process_output" | "stop_process" => {
            if let Some(cmd) = args["command"].as_str() {
                let cleaned_cmd = markdown::clean_cow(cmd);
                let cmd_doc = lookup_code_doc(
                    Some(SupportedLanguage::Bash),
                    &cleaned_cmd,
                    highlights,
                    &mut had_pending,
                );
                let cmd_tokens = cmd_doc.as_deref().and_then(HighlightedDoc::code_lines);
                for (idx, line) in cleaned_cmd.split('\n').enumerate() {
                    let pfx = if idx == 0 { "$ " } else { "  " };
                    if let Some(tokens) = cmd_tokens.and_then(|tl| tl.get(idx)) {
                        let parts = highlight::line_spans(line, tokens, DiffBg::None);
                        out.extend(markdown::prefixed_spans(pfx, Face::ACCENT_BOLD, &parts, w));
                    } else {
                        out.extend(markdown::prefixed(
                            pfx,
                            Face::ACCENT_BOLD,
                            line,
                            Face::CODE_BOLD,
                            w,
                        ));
                    }
                }
            } else if let Some(pid) = args["id"].as_u64() {
                let wait = args["wait_secs"]
                    .as_u64()
                    .map(|s| format!(" · wait={s}s"))
                    .unwrap_or_default();
                out.extend(markdown::literal(
                    &format!("process #{pid}{wait}"),
                    Face::ACCENT_BOLD,
                    w,
                ));
            }
            if let Some(cwd) = args["cwd"].as_str().filter(|s| !s.is_empty()) {
                out.extend(markdown::literal(&format!("cwd={cwd}"), Face::MUTED, w));
            }
            if let Some(output) = &item.output {
                let face = if item.ok == Some(false) {
                    Face::DANGER
                } else {
                    Face::CODE
                };
                out.extend(markdown::literal(output, face, w));
            }
        }
        "grep_search" | "find_files" => {
            let mut meta = Vec::new();
            if let Some(pat) = args["pattern"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("pattern={pat:?}"));
            }
            if let Some(path) = args["path"]
                .as_str()
                .or_else(|| args["dir"].as_str())
                .filter(|s| !s.is_empty())
            {
                meta.push(format!("path={path}"));
            }
            if let Some(glob) = args["glob"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("glob={glob}"));
            }
            if let Some(mode) = args["output_mode"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("mode={mode}"));
            }
            if args["fixed_strings"].as_bool() == Some(true) {
                meta.push("fixed_strings=true".into());
            }
            if let Some(ctx) = args["context"].as_u64() {
                meta.push(format!("context={ctx}"));
            }
            if let Some(lim) = args["head_limit"]
                .as_u64()
                .or_else(|| args["limit"].as_u64())
            {
                meta.push(format!("limit={lim}"));
            }
            if let Some(output) = &item.output {
                let count = output.lines().filter(|l| !l.trim().is_empty()).count();
                meta.push(format!("{count} lines"));
            }
            if !meta.is_empty() {
                out.extend(markdown::literal(&meta.join(" · "), Face::MUTED, w));
            }
            if let Some(output) = &item.output {
                if item.ok == Some(false) {
                    out.extend(markdown::literal(output, Face::DANGER, w));
                } else if item.tool == "grep_search" {
                    render_grep_search(&mut out, args, output, w, highlights, &mut had_pending);
                } else {
                    out.extend(markdown::literal(output, Face::TEXT, w));
                }
            }
        }
        "code_outline" | "find_references" => {
            let mut meta = vec![item.target_summary()];
            if item.tool == "find_references" {
                if let Some(p) = args["path"].as_str().filter(|s| !s.is_empty()) {
                    meta.push(format!("path={p}"));
                }
                if args["include_tests"].as_bool() == Some(true) {
                    meta.push("include_tests=true".into());
                }
                if let Some(max) = args["max_results"].as_u64() {
                    meta.push(format!("max_results={max}"));
                }
            }
            let meta_str = meta
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !meta_str.is_empty() {
                out.extend(markdown::literal(&meta_str, Face::ACCENT_BOLD, w));
            }
            if let Some(output) = &item.output {
                if item.ok == Some(false) {
                    out.extend(markdown::literal(output, Face::DANGER, w));
                } else if item.tool == "code_outline" {
                    render_ast_code_outline(&mut out, output, w, highlights, &mut had_pending);
                } else {
                    render_ast_find_references(&mut out, output, w, highlights, &mut had_pending);
                }
            } else {
                out.extend(markdown::literal(
                    match item.status {
                        ToolStatus::Pending => "(awaiting approval)",
                        ToolStatus::Running => "(analyzing AST…)",
                        _ => "(no output)",
                    },
                    Face::MUTED,
                    w,
                ));
            }
        }
        "web_fetch" | "browser_fetch" | "browser_control" => {
            let mut meta = vec![item.target_summary()];
            if let Some(fmt) = args["format"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("format={fmt}"));
            }
            if let Some(wait) = args["wait_ms"].as_u64() {
                meta.push(format!("wait={wait}ms"));
            }
            if let Some(max_c) = args["max_chars"].as_u64() {
                meta.push(format!("max_chars={max_c}"));
            }
            if let Some(acct) = args["account_id"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("account={acct}"));
            }
            let meta_str = meta
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            if !meta_str.is_empty() {
                out.extend(markdown::literal(&meta_str, Face::ACCENT_BOLD, w));
            }
            if item.tool == "browser_control" && args.as_object().is_some_and(|m| m.len() > 1) {
                let pretty =
                    serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
                push_highlighted_plain_code(
                    &mut out,
                    &pretty,
                    Face::MUTED,
                    w,
                    Some(SupportedLanguage::Json),
                    highlights,
                    &mut had_pending,
                );
            }
            append_output_section(&mut out, item, w, "Response");
        }
        "spawn_agent" | "resume_agent" => {
            render_spawn_agent_overview(&mut out, item, w, zoom_mode);
        }
        _ => {
            if !args.is_null() && args.as_object().is_none_or(|m| !m.is_empty()) {
                out.extend(markdown::literal("Arguments", Face::MUTED, w));
                let pretty =
                    serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
                push_highlighted_plain_code(
                    &mut out,
                    &pretty,
                    Face::CODE,
                    w,
                    Some(SupportedLanguage::Json),
                    highlights,
                    &mut had_pending,
                );
            }
            append_output_section(&mut out, item, w, "Output");
        }
    }

    match item.payload_state {
        PayloadState::Hydrating => {
            out.push(Vec::new());
            out.extend(markdown::literal(
                "Loading full output from session history…",
                Face::MUTED,
                w,
            ));
        }
        PayloadState::Truncated => {
            out.push(Vec::new());
            let banner = if item.timeline_item_id.is_none() {
                "… (truncated at 64 KiB during live stream; full output available after turn finishes)"
            } else {
                "… (truncated at 64 KiB; re-select tool to load full output from history)"
            };
            out.extend(markdown::literal(banner, Face::MUTED, w));
        }
        PayloadState::Loaded | PayloadState::Pruned | PayloadState::PermanentlyPruned => {}
    }

    if out.is_empty() {
        out.extend(markdown::literal("(no details)", Face::MUTED, w));
    }
    (out, had_pending)
}

fn format_token_count_short(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn render_spawn_agent_overview(
    out: &mut Vec<markdown::Line>,
    item: &ToolItem,
    w: usize,
    zoom_mode: bool,
) {
    let args = &item.args;
    let label = item
        .subagent
        .as_ref()
        .map(|m| m.label.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| args["label"].as_str().filter(|s| !s.is_empty()))
        .or_else(|| args["agent_id"].as_str().filter(|s| !s.is_empty()))
        .unwrap_or("worker");
    let mode_str = item
        .subagent
        .as_ref()
        .map(|m| m.mode.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            crate::tools::SubagentMode::parse_from_json(args)
                .map(crate::tools::SubagentMode::as_str)
        })
        .unwrap_or("invalid");
    let resolved_model = item
        .subagent
        .as_ref()
        .map(|m| m.resolved_model.as_str())
        .filter(|s| !s.is_empty());

    let mut header_parts = vec![format!("worker [{label}]"), mode_str.to_owned()];
    if let Some(m) = resolved_model {
        header_parts.push(m.to_owned());
    }
    out.extend(markdown::literal(
        &header_parts.join(" · "),
        Face::ACCENT_BOLD,
        w,
    ));

    // Stats line
    let (tool_n, err_n, run_n) = item.child_stats();
    let mut stats_parts = Vec::new();
    if let Some(meta) = &item.subagent {
        if meta.max_steps > 0 {
            stats_parts.push(format!("step {}/{}", meta.current_step, meta.max_steps));
        } else if meta.current_step > 0 {
            stats_parts.push(format!("step {}", meta.current_step));
        }
        if meta.phase == "synthesizing" {
            stats_parts.push("synthesizing".into());
        } else if meta.phase == "timed_out" || meta.phase == "idle_timeout" {
            stats_parts.push("idle timeout".into());
        } else if meta.phase == "stuck" {
            stats_parts.push("stuck".into());
        } else if meta.phase == "max_steps" {
            stats_parts.push("max steps".into());
        }
        if let Some(detail) = meta
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            stats_parts.push(clip(detail, 64));
        }
    }
    if tool_n > 0 {
        let mut tool_seg = format!("{tool_n} {}", if tool_n == 1 { "tool" } else { "tools" });
        if run_n > 0 {
            tool_seg.push_str(&format!(" ({run_n} running)"));
        } else if err_n > 0 {
            tool_seg.push_str(&format!(" ({err_n} err)"));
        }
        stats_parts.push(tool_seg);
    }
    if let Some(usage) = item.subagent.as_ref().and_then(|m| m.usage.as_ref()) {
        if usage.input_tokens > 0 || usage.output_tokens > 0 {
            stats_parts.push(format!(
                "{} in / {} out",
                format_token_count_short(usage.input_tokens),
                format_token_count_short(usage.output_tokens)
            ));
        }
    }
    if let Some(el) = item.elapsed_display() {
        stats_parts.push(el);
    }
    if !stats_parts.is_empty() {
        out.extend(markdown::literal(&stats_parts.join(" · "), Face::MUTED, w));
    }

    // Optional scope & fallback badges
    let scope_suffix = format_scope_inline(args);
    let fallback_reason = item
        .subagent
        .as_ref()
        .and_then(|m| m.fallback_reason.as_deref())
        .filter(|s| !s.is_empty());
    if !scope_suffix.is_empty() || fallback_reason.is_some() {
        let mut badges: Vec<(String, Face)> = Vec::new();
        if !scope_suffix.is_empty() {
            badges.push((format!("[scope: {scope_suffix}]"), Face::ACCENT));
        }
        if let Some(reason) = fallback_reason {
            if !badges.is_empty() {
                badges.push(("  ".into(), Face::MUTED));
            }
            badges.push((
                format!("[fallback→parent: {}]", clip(reason, 48)),
                Face::HEADING,
            ));
        }
        let refs: Vec<(&str, Face)> = badges.iter().map(|(t, f)| (t.as_str(), *f)).collect();
        out.push(clip_line_spans(&refs, w));
    }

    // Task section (auto-collapse to 3 lines when completed with a summary)
    if let Some(task) = args["task"].as_str().filter(|s| !s.is_empty()) {
        out.push(Vec::new());
        out.extend(markdown::literal("Task", Face::HEADING, w));
        let has_summary = item.output.as_deref().is_some_and(|s| !s.trim().is_empty())
            && item.status != ToolStatus::Running;
        let task_lines: Vec<&str> = task.lines().collect();
        if !zoom_mode && has_summary && task_lines.len() > 4 {
            let preview = task_lines[..3].join("\n");
            out.extend(markdown::prefixed(
                "  ",
                Face::MUTED,
                &preview,
                Face::MUTED,
                w,
            ));
            out.extend(markdown::literal(
                &format!("  … (+{} lines)", task_lines.len() - 3),
                Face::SUBTLE,
                w,
            ));
        } else {
            out.extend(markdown::prefixed("  ", Face::MUTED, task, Face::MUTED, w));
        }
    }

    // Structured Tool Calls table
    if tool_n > 0 {
        out.push(Vec::new());
        out.push(clip_line_spans(
            &[
                (&format!("Tool Calls ({tool_n})"), Face::HEADING),
                ("  · select child or → for detail", Face::SUBTLE),
            ],
            w,
        ));
        let mut num = 0usize;
        for child in &item.children {
            let Some(ct) = child.as_tool() else {
                continue;
            };
            num += 1;
            let (icon, icon_face) = ct.status.icon("⠋");
            let target = ct.target_summary();
            let opt = ct.compact_option_suffix();
            let right_meta = match (ct.summary.as_deref(), ct.elapsed_display()) {
                (Some(sum), Some(el)) if !sum.contains(&el) => format!("{sum} · {el}"),
                (Some(sum), _) => sum.to_owned(),
                (None, Some(el)) => {
                    if ct.status == ToolStatus::Running {
                        format!("running · {el}")
                    } else {
                        el
                    }
                }
                (None, None) => ct.status.label().to_owned(),
            };
            let prefix = format!("  {icon} {num}. {} ", ct.tool);
            let right_str = format!("  {right_meta}");
            let target_full = format!("{target}{opt}");
            let budget = w.saturating_sub(prefix.width() + right_str.width());
            let fitted_target = if budget > 4 && target_full.width() > budget {
                clip_preserving_tail(&target_full, budget)
            } else if budget > 0 {
                target_full
            } else {
                String::new()
            };
            let right_face = match ct.status {
                ToolStatus::Done(false) | ToolStatus::Rejected | ToolStatus::Cancelled => {
                    Face::DANGER
                }
                ToolStatus::Running => Face::ACCENT,
                _ => Face::SUBTLE,
            };
            out.push(clip_line_spans(
                &[
                    ("  ", Face::MUTED),
                    (icon, icon_face),
                    (&format!(" {num}. "), Face::SUBTLE),
                    (&ct.tool, Face::BOLD),
                    (" ", Face::MUTED),
                    (&fitted_target, Face::TEXT),
                    (&right_str, right_face),
                ],
                w,
            ));

            // Live 3-line tail preview for running child with streamed output
            if ct.status == ToolStatus::Running && !ct.live_chunks.is_empty() {
                let mut tail_lines: Vec<(&str, OutputStream)> = Vec::new();
                for (stream, chunk) in &ct.live_chunks {
                    for line in chunk.lines() {
                        let trimmed = line.trim_end();
                        if !trimmed.is_empty() {
                            tail_lines.push((trimmed, *stream));
                        }
                    }
                }
                let start = tail_lines.len().saturating_sub(3);
                for (line, stream) in &tail_lines[start..] {
                    let face = match stream {
                        OutputStream::Stderr => Face::DANGER,
                        OutputStream::Stdout => Face::MUTED,
                    };
                    out.push(clip_line_spans(
                        &[("      │ ", Face::SUBTLE), (line, face)],
                        w,
                    ));
                }
            }
        }
    }

    // Files Changed section
    if let Some(files) = item
        .subagent
        .as_ref()
        .map(|m| &m.files_changed)
        .filter(|f| !f.is_empty())
    {
        out.push(Vec::new());
        out.extend(markdown::literal(
            &format!("Files Changed ({})", files.len()),
            Face::HEADING,
            w,
        ));
        for path in files {
            out.push(clip_line_spans(
                &[("  M ", Face::HIGHLIGHT_BOLD), (path, Face::TEXT)],
                w,
            ));
        }
    }

    // Summary section (rendered as Markdown when present)
    if let Some(output) = item.output.as_deref() {
        if !output.trim().is_empty() {
            out.push(Vec::new());
            out.extend(markdown::literal("Summary", Face::HEADING, w));
            let rendered = markdown::lines(output, w.saturating_sub(2).max(1));
            for line in rendered {
                let mut indented = vec![Span {
                    text: "  ".into(),
                    face: Face::TEXT,
                }];
                indented.extend(line);
                out.push(clip_rendered_line(&indented, w));
            }
        }
    } else if item.status == ToolStatus::Running {
        out.push(Vec::new());
        let phase_msg = item
            .subagent
            .as_ref()
            .and_then(|m| match m.phase.as_str() {
                "synthesizing" => Some("Synthesizing findings…"),
                _ => m.detail.as_deref().filter(|d| !d.is_empty()),
            })
            .unwrap_or("Running subagent…");
        out.extend(markdown::literal(phase_msg, Face::MUTED, w));
    } else if matches!(
        item.payload_state,
        PayloadState::Pruned | PayloadState::PermanentlyPruned
    ) {
        out.push(Vec::new());
        out.extend(markdown::literal(
            "(summary pruned; child tool skeleton preserved above)",
            Face::MUTED,
            w,
        ));
    }
}

fn split_grep_content_line(raw_line: &str, allow_context: bool) -> Option<(&str, bool, &str)> {
    let bytes = raw_line.as_bytes();
    let digit_end = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    if digit_end == 0 || digit_end >= bytes.len() {
        return None;
    }
    match bytes[digit_end] {
        b':' => Some((&raw_line[..digit_end], true, &raw_line[digit_end + 1..])),
        b'-' if allow_context => Some((&raw_line[..digit_end], false, &raw_line[digit_end + 1..])),
        _ => None,
    }
}

/// Splits `base` spans (which partition `0..line.len()`) to overlay `Face::SEARCH_MATCH`
/// onto every non-empty regex match without altering text or wrap geometry.
fn overlay_search_matches<'a>(
    line: &'a str,
    base: Vec<(&'a str, Face)>,
    re: &regex::Regex,
) -> Vec<(&'a str, Face)> {
    let matches: Vec<(usize, usize)> = re
        .find_iter(line)
        .filter(|m| m.start() < m.end())
        .map(|m| (m.start(), m.end()))
        .collect();
    if matches.is_empty() {
        return base;
    }
    let mut out = Vec::with_capacity(base.len() + matches.len() * 2);
    let mut m_idx = 0usize;
    let mut seg_start = 0usize;
    for (seg, face) in base {
        let seg_end = seg_start + seg.len();
        while m_idx < matches.len() && matches[m_idx].1 <= seg_start {
            m_idx += 1;
        }
        let mut pos = seg_start;
        while pos < seg_end {
            if m_idx >= matches.len() {
                out.push((&line[pos..seg_end], face));
                break;
            }
            let (ms, me) = matches[m_idx];
            if ms >= seg_end {
                out.push((&line[pos..seg_end], face));
                break;
            }
            if ms > pos {
                out.push((&line[pos..ms], face));
                pos = ms;
            }
            let ov_end = me.min(seg_end);
            if ov_end > pos {
                out.push((&line[pos..ov_end], Face::SEARCH_MATCH));
                pos = ov_end;
            }
            if me <= seg_end {
                m_idx += 1;
            }
        }
        seg_start = seg_end;
    }
    out
}

/// Structured rendering for `grep_search`:
/// - Highlights matched pattern substrings immediately with `Face::SEARCH_MATCH` (smart-case / regex / fixed_strings).
/// - Groups code lines per file header for async parallel Tree-sitter syntax highlighting.
fn render_grep_search(
    out: &mut Vec<markdown::Line>,
    args: &Value,
    output: &str,
    width: usize,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(output);
    let mode = args["output_mode"].as_str().unwrap_or("content");
    if mode == "files_with_matches" || mode == "files" {
        for raw_line in cleaned.split('\n') {
            if raw_line.is_empty() {
                out.push(Vec::new());
            } else if raw_line.starts_with('[')
                || raw_line.starts_with("Found ")
                || raw_line.starts_with("No matches ")
            {
                out.extend(markdown::literal(raw_line, Face::MUTED, width));
            } else {
                out.extend(markdown::literal(raw_line, Face::ACCENT, width));
            }
        }
        return;
    }
    if mode == "count" {
        for raw_line in cleaned.split('\n') {
            if raw_line.is_empty() {
                out.push(Vec::new());
            } else if raw_line.starts_with('[')
                || raw_line.starts_with("Found ")
                || raw_line.starts_with("No matches ")
            {
                out.extend(markdown::literal(raw_line, Face::MUTED, width));
            } else if let Some((path, count)) = raw_line.rsplit_once(':') {
                if !count.is_empty() && count.bytes().all(|b| b.is_ascii_digit()) {
                    out.extend(markdown::spans(
                        &[
                            (path, Face::ACCENT_BOLD),
                            (":", Face::MUTED),
                            (count, Face::HIGHLIGHT_BOLD),
                        ],
                        width,
                    ));
                } else {
                    out.extend(markdown::literal(raw_line, Face::TEXT, width));
                }
            } else {
                out.extend(markdown::literal(raw_line, Face::TEXT, width));
            }
        }
        return;
    }

    let pattern = args["pattern"].as_str().unwrap_or("");
    let fixed = args["fixed_strings"].as_bool().unwrap_or(false);
    let allow_context = args["context"].as_u64().unwrap_or(0) > 0;
    let re = crate::tools::builtin::fs::compile_grep_regex(pattern, fixed);

    enum GrepRow<'a> {
        Empty,
        Notice(&'a str),
        GroupSep,
        FileHeader(&'a str),
        CodeLine {
            num: &'a str,
            is_match: bool,
            code: &'a str,
        },
    }

    let raw_lines: Vec<&str> = cleaned.split('\n').collect();
    let mut rows = Vec::with_capacity(raw_lines.len());
    let mut section_docs: Vec<Option<Arc<HighlightedDoc>>> = Vec::new();
    let mut line_lookup: Vec<Option<(usize, usize)>> = vec![None; raw_lines.len()];
    let mut cur_lang: Option<SupportedLanguage> = None;
    let mut cur_code: Vec<(usize, &str)> = Vec::new();
    let mut saw_file_header = false;

    let flush_code = |lang: Option<SupportedLanguage>,
                      code_lines: &mut Vec<(usize, &str)>,
                      docs: &mut Vec<Option<Arc<HighlightedDoc>>>,
                      lookup: &mut [Option<(usize, usize)>],
                      pending: &mut bool| {
        if code_lines.is_empty() {
            return;
        }
        let sec_id = docs.len();
        let joined = code_lines
            .iter()
            .map(|(_, s)| *s)
            .collect::<Vec<_>>()
            .join("\n");
        let doc = lookup_code_doc(lang, &joined, highlights, pending);
        for (sub_idx, (line_idx, _)) in code_lines.drain(..).enumerate() {
            lookup[line_idx] = Some((sec_id, sub_idx));
        }
        docs.push(doc);
    };

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty() {
            rows.push(GrepRow::Empty);
        } else if raw_line.starts_with('[')
            || raw_line.starts_with("Found ")
            || raw_line.starts_with("No matches ")
        {
            rows.push(GrepRow::Notice(raw_line));
        } else if allow_context && saw_file_header && raw_line == "--" {
            rows.push(GrepRow::GroupSep);
        } else if let Some((num, is_match, code)) =
            split_grep_content_line(raw_line, allow_context && saw_file_header)
        {
            cur_code.push((idx, code));
            rows.push(GrepRow::CodeLine {
                num,
                is_match,
                code,
            });
        } else {
            flush_code(
                cur_lang,
                &mut cur_code,
                &mut section_docs,
                &mut line_lookup,
                had_pending,
            );
            saw_file_header = true;
            cur_lang = SupportedLanguage::from_path(Path::new(raw_line.trim()));
            rows.push(GrepRow::FileHeader(raw_line));
        }
    }
    flush_code(
        cur_lang,
        &mut cur_code,
        &mut section_docs,
        &mut line_lookup,
        had_pending,
    );

    for (idx, row) in rows.into_iter().enumerate() {
        match row {
            GrepRow::Empty => out.push(Vec::new()),
            GrepRow::Notice(s) => out.extend(markdown::literal(s, Face::MUTED, width)),
            GrepRow::GroupSep => out.extend(markdown::literal("--", Face::SUBTLE, width)),
            GrepRow::FileHeader(s) => out.extend(markdown::literal(s, Face::ACCENT_BOLD, width)),
            GrepRow::CodeLine {
                num,
                is_match,
                code,
            } => {
                let (prefix, prefix_face, fallback_face) = if is_match {
                    (format!("{num:>4} │ "), Face::ACCENT, Face::TEXT)
                } else {
                    (format!("{num:>4} · "), Face::SUBTLE, Face::MUTED)
                };
                let tokens = line_lookup[idx].and_then(|(sec_id, sub_idx)| {
                    section_docs[sec_id]
                        .as_deref()
                        .and_then(HighlightedDoc::code_lines)
                        .and_then(|tl| tl.get(sub_idx))
                });
                let base_spans = match tokens {
                    Some(tokens) => highlight::line_spans(code, tokens, DiffBg::None),
                    None if code.is_empty() => Vec::new(),
                    None => vec![(code, fallback_face)],
                };
                let final_spans = match (is_match, re.as_ref()) {
                    (true, Some(regex)) => overlay_search_matches(code, base_spans, regex),
                    _ => base_spans,
                };
                out.extend(markdown::prefixed_spans(
                    &prefix,
                    prefix_face,
                    &final_spans,
                    width,
                ));
            }
        }
    }
}

fn is_line_span_token(tok: &str) -> bool {
    if tok.is_empty() {
        return false;
    }
    match tok.split_once('-') {
        Some((a, b)) => {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|c| c.is_ascii_digit())
                && b.bytes().all(|c| c.is_ascii_digit())
        }
        None => tok.bytes().all(|c| c.is_ascii_digit()),
    }
}

fn parse_outline_header_lang(header: &str) -> Option<SupportedLanguage> {
    if let Some((path, rest)) = header.split_once(" (") {
        if let Some(lang_tok) = rest.split(',').next() {
            if let Some(lang) = SupportedLanguage::from_name(lang_tok) {
                return Some(lang);
            }
        }
        return SupportedLanguage::from_path(Path::new(path.trim()));
    }
    None
}

/// Structured rendering for `code_outline` (`<file> (lang, N lines)` headers,
/// `<indent><start-end>  <signature>  // <doc>` entries, and `[...]` folding notices).
fn render_ast_code_outline(
    out: &mut Vec<markdown::Line>,
    output: &str,
    width: usize,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(output);
    let raw_lines: Vec<&str> = cleaned.split('\n').collect();

    // Pre-collect per-file signature batches so each file's outline signatures highlight in 1 job.
    let mut section_docs: Vec<Option<Arc<HighlightedDoc>>> = Vec::new();
    let mut line_lookup: Vec<Option<(usize, usize)>> = vec![None; raw_lines.len()];
    let mut cur_lang: Option<SupportedLanguage> = None;
    let mut cur_sigs: Vec<(usize, &str)> = Vec::new();
    let flush_sigs = |lang: Option<SupportedLanguage>,
                      sigs: &mut Vec<(usize, &str)>,
                      docs: &mut Vec<Option<Arc<HighlightedDoc>>>,
                      lookup: &mut [Option<(usize, usize)>],
                      pending: &mut bool| {
        if sigs.is_empty() {
            return;
        }
        let sec_id = docs.len();
        let joined = sigs.iter().map(|(_, s)| *s).collect::<Vec<_>>().join("\n");
        let doc = lookup_code_doc(lang, &joined, highlights, pending);
        for (sub_idx, (line_idx, _)) in sigs.drain(..).enumerate() {
            lookup[line_idx] = Some((sec_id, sub_idx));
        }
        docs.push(doc);
    };

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty()
            || raw_line.starts_with('[')
            || raw_line.starts_with("No definitions")
            || raw_line.starts_with("No supported source")
        {
            continue;
        }
        let trimmed_start = raw_line.trim_start_matches(' ');
        let indent_len = raw_line.len() - trimmed_start.len();
        if let Some((span_tok, rest)) = trimmed_start.split_once("  ") {
            if is_line_span_token(span_tok) {
                let sig = rest.split_once("  // ").map_or(rest, |(s, _)| s);
                cur_sigs.push((idx, sig));
                continue;
            }
        }
        if indent_len == 0 && raw_line.contains(" lines") && raw_line.ends_with(')') {
            flush_sigs(
                cur_lang,
                &mut cur_sigs,
                &mut section_docs,
                &mut line_lookup,
                had_pending,
            );
            cur_lang = parse_outline_header_lang(raw_line);
        }
    }
    flush_sigs(
        cur_lang,
        &mut cur_sigs,
        &mut section_docs,
        &mut line_lookup,
        had_pending,
    );

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty() {
            out.push(Vec::new());
            continue;
        }
        if raw_line.starts_with('[')
            || raw_line.starts_with("No definitions")
            || raw_line.starts_with("No supported source")
        {
            out.extend(markdown::literal(raw_line, Face::MUTED, width));
            continue;
        }
        let trimmed_start = raw_line.trim_start_matches(' ');
        let indent_len = raw_line.len() - trimmed_start.len();
        if let Some((span_tok, rest)) = trimmed_start.split_once("  ") {
            if is_line_span_token(span_tok) {
                let prefix = &raw_line[..indent_len + span_tok.len() + 2];
                let tokens = line_lookup[idx].and_then(|(sec_id, sub_idx)| {
                    section_docs[sec_id]
                        .as_deref()
                        .and_then(HighlightedDoc::code_lines)
                        .and_then(|tl| tl.get(sub_idx))
                });
                if let Some((sig, doc)) = rest.split_once("  // ") {
                    if let Some(tokens) = tokens {
                        let mut parts = vec![(prefix, Face::MUTED)];
                        parts.extend(highlight::line_spans(sig, tokens, DiffBg::None));
                        parts.push(("  // ", Face::MUTED));
                        parts.push((doc, Face::MUTED));
                        out.extend(markdown::spans(&parts, width));
                    } else {
                        out.extend(markdown::spans(
                            &[
                                (prefix, Face::MUTED),
                                (sig, Face::CODE),
                                ("  // ", Face::MUTED),
                                (doc, Face::MUTED),
                            ],
                            width,
                        ));
                    }
                } else if let Some(tokens) = tokens {
                    let parts = highlight::line_spans(rest, tokens, DiffBg::None);
                    out.extend(markdown::prefixed_spans(prefix, Face::MUTED, &parts, width));
                } else {
                    out.extend(markdown::prefixed(
                        prefix,
                        Face::MUTED,
                        rest,
                        Face::CODE,
                        width,
                    ));
                }
                continue;
            }
        }
        if indent_len == 0 && raw_line.contains(" lines") && raw_line.ends_with(')') {
            out.extend(markdown::literal(raw_line, Face::ACCENT_BOLD, width));
        } else {
            out.extend(markdown::literal(raw_line, Face::CODE, width));
        }
    }
}

/// Structured rendering for `find_symbol` (summary header, `path:span  Parent::child` headers,
/// single-gutter `N │ code` bodies with NO double line-numbering, and `[...]` notices).
fn render_ast_find_symbol(
    out: &mut Vec<markdown::Line>,
    output: &str,
    width: usize,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(output);
    let raw_lines: Vec<&str> = cleaned.split('\n').collect();

    // Group `N | code` body runs under each `<path>:<span-lines>` header for multi-line parsing.
    let mut section_docs: Vec<Option<Arc<HighlightedDoc>>> = Vec::new();
    let mut line_lookup: Vec<Option<(usize, usize)>> = vec![None; raw_lines.len()];
    let mut cur_lang: Option<SupportedLanguage> = None;
    let mut cur_body: Vec<(usize, &str)> = Vec::new();
    let flush_body = |lang: Option<SupportedLanguage>,
                      body: &mut Vec<(usize, &str)>,
                      docs: &mut Vec<Option<Arc<HighlightedDoc>>>,
                      lookup: &mut [Option<(usize, usize)>],
                      pending: &mut bool| {
        if body.is_empty() {
            return;
        }
        let sec_id = docs.len();
        let joined = body.iter().map(|(_, s)| *s).collect::<Vec<_>>().join("\n");
        let doc = lookup_code_doc(lang, &joined, highlights, pending);
        for (sub_idx, (line_idx, _)) in body.drain(..).enumerate() {
            lookup[line_idx] = Some((sec_id, sub_idx));
        }
        docs.push(doc);
    };

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if let Some((num, code)) = raw_line.split_once(" | ") {
            let trimmed = num.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                cur_body.push((idx, code));
                continue;
            }
        }
        let loc_part = raw_line.split_once("  ").map_or(raw_line, |(loc, _)| loc);
        if let Some((path_str, span)) = loc_part.rsplit_once(':') {
            if !path_str.is_empty() && is_line_span_token(span) {
                flush_body(
                    cur_lang,
                    &mut cur_body,
                    &mut section_docs,
                    &mut line_lookup,
                    had_pending,
                );
                cur_lang = SupportedLanguage::from_path(Path::new(path_str.trim()));
            }
        }
    }
    flush_body(
        cur_lang,
        &mut cur_body,
        &mut section_docs,
        &mut line_lookup,
        had_pending,
    );

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty() {
            out.push(Vec::new());
            continue;
        }
        if raw_line.starts_with('[')
            || raw_line.starts_with("... [")
            || raw_line.starts_with("Found ")
            || raw_line.starts_with("No definitions")
        {
            out.extend(markdown::literal(raw_line, Face::MUTED, width));
            continue;
        }
        if let Some((num, code)) = raw_line.split_once(" | ") {
            let trimmed = num.trim();
            if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                let prefix = format!("{trimmed:>4} │ ");
                let tokens = line_lookup[idx].and_then(|(sec_id, sub_idx)| {
                    section_docs[sec_id]
                        .as_deref()
                        .and_then(HighlightedDoc::code_lines)
                        .and_then(|tl| tl.get(sub_idx))
                });
                if let Some(tokens) = tokens {
                    let parts = highlight::line_spans(code, tokens, DiffBg::None);
                    out.extend(markdown::prefixed_spans(
                        &prefix,
                        Face::MUTED,
                        &parts,
                        width,
                    ));
                } else {
                    out.extend(markdown::prefixed(
                        &prefix,
                        Face::MUTED,
                        code,
                        Face::CODE,
                        width,
                    ));
                }
                continue;
            }
        }
        // Match header or signature row: `<path>:<span-lines>[  <qualified>][  <sig>][  // <doc>]`
        let (loc_part, rest_opt) = match raw_line.split_once("  ") {
            Some((loc, rest)) => (loc, Some(rest)),
            None => (raw_line, None),
        };
        let is_loc_header = loc_part
            .rsplit_once(':')
            .is_some_and(|(p, span)| !p.is_empty() && is_line_span_token(span));
        if is_loc_header {
            match rest_opt {
                Some(rest) => {
                    if let Some((code_part, doc)) = rest.split_once("  // ") {
                        out.extend(markdown::spans(
                            &[
                                (loc_part, Face::ACCENT_BOLD),
                                ("  ", Face::MUTED),
                                (code_part, Face::CODE),
                                ("  // ", Face::MUTED),
                                (doc, Face::MUTED),
                            ],
                            width,
                        ));
                    } else if let Some(doc) = rest.strip_prefix("// ") {
                        out.extend(markdown::spans(
                            &[
                                (loc_part, Face::ACCENT_BOLD),
                                ("  // ", Face::MUTED),
                                (doc, Face::MUTED),
                            ],
                            width,
                        ));
                    } else {
                        out.extend(markdown::spans(
                            &[
                                (loc_part, Face::ACCENT_BOLD),
                                ("  ", Face::MUTED),
                                (rest, Face::CODE),
                            ],
                            width,
                        ));
                    }
                }
                None => out.extend(markdown::literal(loc_part, Face::ACCENT_BOLD, width)),
            }
        } else {
            out.extend(markdown::literal(raw_line, Face::CODE, width));
        }
    }
}

/// Structured rendering for `find_references` (summary header, file group headers,
/// `  <line> [<enclosing_scope>]  <call_line>` entries, and `[...]` notices).
fn render_ast_find_references(
    out: &mut Vec<markdown::Line>,
    output: &str,
    width: usize,
    highlights: &HighlightCache,
    had_pending: &mut bool,
) {
    let cleaned = markdown::clean_cow(output);
    let raw_lines: Vec<&str> = cleaned.split('\n').collect();

    let mut section_docs: Vec<Option<Arc<HighlightedDoc>>> = Vec::new();
    let mut line_lookup: Vec<Option<(usize, usize)>> = vec![None; raw_lines.len()];
    let mut cur_lang: Option<SupportedLanguage> = None;
    let mut cur_calls: Vec<(usize, &str)> = Vec::new();
    let flush_calls = |lang: Option<SupportedLanguage>,
                       calls: &mut Vec<(usize, &str)>,
                       docs: &mut Vec<Option<Arc<HighlightedDoc>>>,
                       lookup: &mut [Option<(usize, usize)>],
                       pending: &mut bool| {
        if calls.is_empty() {
            return;
        }
        let sec_id = docs.len();
        let joined = calls.iter().map(|(_, s)| *s).collect::<Vec<_>>().join("\n");
        let doc = lookup_code_doc(lang, &joined, highlights, pending);
        for (sub_idx, (line_idx, _)) in calls.drain(..).enumerate() {
            lookup[line_idx] = Some((sec_id, sub_idx));
        }
        docs.push(doc);
    };

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty()
            || raw_line.starts_with('[')
            || raw_line.starts_with("Found ")
            || raw_line.starts_with("No references")
        {
            continue;
        }
        if let Some(after_indent) = raw_line.strip_prefix("  ") {
            if let Some((line_tok, after_num)) = after_indent.split_once(" [") {
                if !line_tok.is_empty() && line_tok.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some((_, call_rest)) = after_num.split_once("]  ") {
                        cur_calls.push((idx, call_rest));
                    }
                }
            }
        } else {
            flush_calls(
                cur_lang,
                &mut cur_calls,
                &mut section_docs,
                &mut line_lookup,
                had_pending,
            );
            cur_lang = SupportedLanguage::from_path(Path::new(raw_line.trim()));
        }
    }
    flush_calls(
        cur_lang,
        &mut cur_calls,
        &mut section_docs,
        &mut line_lookup,
        had_pending,
    );

    for (idx, &raw_line) in raw_lines.iter().enumerate() {
        if raw_line.is_empty() {
            out.push(Vec::new());
            continue;
        }
        if raw_line.starts_with('[')
            || raw_line.starts_with("Found ")
            || raw_line.starts_with("No references")
        {
            out.extend(markdown::literal(raw_line, Face::MUTED, width));
            continue;
        }
        if let Some(after_indent) = raw_line.strip_prefix("  ") {
            if let Some((line_tok, after_num)) = after_indent.split_once(" [") {
                if !line_tok.is_empty() && line_tok.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some((scope, call_rest)) = after_num.split_once("]  ") {
                        let line_prefix = format!("{line_tok:>4} │ ");
                        let scope_badge = format!("[{scope}] ");
                        let tokens = line_lookup[idx].and_then(|(sec_id, sub_idx)| {
                            section_docs[sec_id]
                                .as_deref()
                                .and_then(HighlightedDoc::code_lines)
                                .and_then(|tl| tl.get(sub_idx))
                        });
                        if let Some(tokens) = tokens {
                            let mut parts = vec![
                                (line_prefix.as_str(), Face::MUTED),
                                (scope_badge.as_str(), Face::ACCENT),
                            ];
                            parts.extend(highlight::line_spans(call_rest, tokens, DiffBg::None));
                            out.extend(markdown::spans(&parts, width));
                        } else {
                            out.extend(markdown::spans(
                                &[
                                    (line_prefix.as_str(), Face::MUTED),
                                    (scope_badge.as_str(), Face::ACCENT),
                                    (call_rest, Face::CODE),
                                ],
                                width,
                            ));
                        }
                        continue;
                    }
                }
            }
            out.extend(markdown::literal(raw_line, Face::CODE, width));
        } else {
            out.extend(markdown::literal(raw_line, Face::ACCENT_BOLD, width));
        }
    }
}

fn append_live_chunks(out: &mut Vec<markdown::Line>, item: &ToolItem, width: usize) {
    for (stream, text) in &item.live_chunks {
        let face = match stream {
            OutputStream::Stdout => Face::TEXT,
            OutputStream::Stderr => Face::DANGER,
        };
        out.extend(markdown::literal(text, face, width));
    }
    if item.live_capped {
        out.extend(markdown::literal(
            "… [live stream capped at 64 KiB]",
            Face::MUTED,
            width,
        ));
    }
}

fn append_output_section(
    out: &mut Vec<markdown::Line>,
    item: &ToolItem,
    width: usize,
    heading: &str,
) {
    let Some(output) = item.output.as_deref().filter(|s| !s.is_empty()) else {
        return;
    };
    if !out.is_empty() {
        out.push(Vec::new());
    }
    let heading_face = if item.ok == Some(false) {
        Face::DANGER_BOLD
    } else {
        Face::MUTED
    };
    out.extend(markdown::literal(heading, heading_face, width));
    let body_face = if item.ok == Some(false) {
        Face::DANGER
    } else {
        Face::TEXT
    };
    out.extend(markdown::literal(output, body_face, width));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{ToolCallRequest, ToolOutput};

    #[test]
    fn approval_promotes_parallel_same_tool_calls_in_place_by_call_index() {
        let mut store = ToolBlockStore::default();
        let calls = vec![
            json!({"tool": "read_file", "args": {"path": "a.rs"}}),
            json!({"tool": "read_file", "args": {"path": "b.rs"}}),
        ];
        let block_id =
            store.on_approval_requested("apr_1".into(), 1, &calls, &[0, 2], None, None, true);
        assert_eq!(store.get(block_id).unwrap().items.len(), 2);
        assert_eq!(
            store.get(block_id).unwrap().items[0]
                .as_tool()
                .unwrap()
                .index,
            0
        );
        assert_eq!(
            store.get(block_id).unwrap().items[1]
                .as_tool()
                .unwrap()
                .index,
            2
        );

        // Main-agent approval keeps items Pending until ToolStarted promotes them.
        store.on_approval_resolved("apr_1", true);
        assert_eq!(
            store.get(block_id).unwrap().items[0].status(),
            ToolStatus::Pending
        );
        assert_eq!(
            store.get(block_id).unwrap().items[1].status(),
            ToolStatus::Pending
        );

        // Out-of-order parallel starts promote exact indices with zero duplicate rows.
        store.on_tool_started(1, 2, "read_file".into(), json!({"path": "b.rs"}), true);
        store.on_tool_started(1, 0, "read_file".into(), json!({"path": "a.rs"}), true);
        let block = store.get(block_id).unwrap();
        assert_eq!(block.items.len(), 2);
        assert_eq!(block.items[0].status(), ToolStatus::Running);
        assert_eq!(block.items[1].status(), ToolStatus::Running);

        store.on_tool_finished(
            1,
            2,
            "s1_c2",
            None,
            "read_file",
            true,
            "b body".into(),
            false,
            12,
            None,
        );
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "a body".into(),
            false,
            8,
            None,
        );
        let block = store.get(block_id).unwrap();
        assert_eq!(
            block.items[0].as_tool().unwrap().output.as_deref(),
            Some("a body")
        );
        assert_eq!(
            block.items[1].as_tool().unwrap().output.as_deref(),
            Some("b body")
        );
    }

    #[test]
    fn subagent_child_approval_lives_under_parent_and_transitions_via_real_events() {
        let mut store = ToolBlockStore::default();
        let block_id = store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c0".into()),
            None,
            "spawn_agent".into(),
            json!({"label": "research", "task": "check", "mode": "verify"}),
            true,
        );
        let calls = vec![json!({"tool": "run_shell", "args": {"command": "echo hi"}})];
        store.on_approval_requested(
            "sub_apr_ok".into(),
            1,
            &calls,
            &[0],
            Some("subagent: research".into()),
            Some("s1_c0"),
            true,
        );
        {
            let parent = store.get(block_id).unwrap().items[0].as_tool().unwrap();
            assert_eq!(parent.children.len(), 1);
            assert_eq!(parent.children[0].status(), ToolStatus::Pending);
        }
        // Approving keeps child Pending until actual child ToolStarted arrives (no fake Done!)
        store.on_approval_resolved("sub_apr_ok", true);
        assert_eq!(
            store.get(block_id).unwrap().items[0]
                .as_tool()
                .unwrap()
                .children[0]
                .status(),
            ToolStatus::Pending
        );
        store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c0/s1_c0".into()),
            Some("s1_c0"),
            "run_shell".into(),
            json!({"command": "echo hi"}),
            true,
        );
        assert_eq!(
            store.get(block_id).unwrap().items[0]
                .as_tool()
                .unwrap()
                .children[0]
                .status(),
            ToolStatus::Running
        );
        store.on_tool_finished(
            1,
            0,
            "s1_c0/s1_c0",
            Some("s1_c0"),
            "run_shell",
            true,
            "exit_code: 0\nhi".into(),
            false,
            15,
            Some("exit 0 · 15ms".into()),
        );
        assert_eq!(
            store.get(block_id).unwrap().items[0]
                .as_tool()
                .unwrap()
                .children[0]
                .status(),
            ToolStatus::Done(true)
        );

        // Rejection marks child Rejected in-place
        store.on_approval_requested(
            "sub_apr_no".into(),
            2,
            &calls,
            &[0],
            Some("subagent: research".into()),
            Some("s1_c0"),
            true,
        );
        store.on_approval_resolved("sub_apr_no", false);
        assert_eq!(
            store.get(block_id).unwrap().items[0]
                .as_tool()
                .unwrap()
                .children[1]
                .status(),
            ToolStatus::Rejected
        );
    }

    #[test]
    fn seal_cancels_incomplete_and_spawn_agent_tracks_status_and_children() {
        let mut store = ToolBlockStore::default();
        let block_id = store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c0".into()),
            None,
            "spawn_agent".into(),
            json!({"label": "audit", "task": "check files", "mode": "explore"}),
            true,
        );
        store.on_subagent_status(&crate::rpc::pb::SubagentStatus {
            run_id: "r1".into(),
            parent_call_id: "s1_c0".into(),
            subagent_id: "sub_1".into(),
            mode: "explore".into(),
            label: "audit".into(),
            phase: crate::rpc::pb::SubagentPhase::Started as i32,
            resolved_model: "gemini/flash".into(),
            current_step: 1,
            max_steps: 8,
            detail: None,
            usage: None,
            elapsed_ms: 0,
        });
        for i in 0..6 {
            store.on_tool_started_with_call_id(
                1,
                i,
                Some(format!("s1_c0/s1_c{i}")),
                Some("s1_c0"),
                "read_file".into(),
                json!({"path": format!("src/f{i}.rs")}),
                true,
            );
        }
        let item = store.get(block_id).unwrap().items[0].as_tool().unwrap();
        assert_eq!(
            item.subagent.as_ref().map(|m| m.subagent_id.as_str()),
            Some("sub_1")
        );
        assert!(item.is_tree_expanded());
        // Live window shows latest 4 children + 2 hidden earlier
        let (vis, hidden) = item.visible_child_indices(ThoughtsConfig::default(), false);
        assert_eq!(vis, vec![2, 3, 4, 5]);
        assert_eq!(hidden, 2);
        // Zoom mode shows all 6 children with 0 hidden
        let (vis_zoom, hidden_zoom) = item.visible_child_indices(ThoughtsConfig::default(), true);
        assert_eq!(vis_zoom.len(), 6);
        assert_eq!(hidden_zoom, 0);

        let sealed = store.seal_active_block(AfterTurnPolicy::Collapse, true);
        assert!(sealed.is_some());
        let block = store.get(block_id).unwrap();
        assert!(!block.active);
        assert!(block.is_collapsed());
        assert_eq!(block.items[0].status(), ToolStatus::Cancelled);
        assert_eq!(
            block.items[0].as_tool().unwrap().children[0].status(),
            ToolStatus::Cancelled
        );
    }

    #[test]
    fn parallel_spawn_agents_with_identical_labels_isolate_children_by_parent_call_id() {
        let mut store = ToolBlockStore::default();
        let b1 = store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c0".into()),
            None,
            "spawn_agent".into(),
            json!({"label": "worker", "task": "task A", "mode": "explore"}),
            true,
        );
        let b2 = store.on_tool_started_with_call_id(
            1,
            1,
            Some("s1_c1".into()),
            None,
            "spawn_agent".into(),
            json!({"label": "worker", "task": "task B", "mode": "explore"}),
            true,
        );
        assert_eq!(b1, b2);
        store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c0/s1_c0".into()),
            Some("s1_c0"),
            "read_file".into(),
            json!({"path": "a.rs"}),
            true,
        );
        store.on_tool_started_with_call_id(
            1,
            0,
            Some("s1_c1/s1_c0".into()),
            Some("s1_c1"),
            "read_file".into(),
            json!({"path": "b.rs"}),
            true,
        );

        let block = store.get(b1).unwrap();
        let item_a = block.items[0].as_tool().unwrap();
        let item_b = block.items[1].as_tool().unwrap();
        assert_eq!(item_a.children.len(), 1);
        assert_eq!(item_b.children.len(), 1);
        assert_eq!(item_a.children[0].as_tool().unwrap().args["path"], "a.rs");
        assert_eq!(item_b.children[0].as_tool().unwrap().args["path"], "b.rs");
    }

    #[test]
    fn spawn_agent_approval_preview_inspector_and_retention_preserve_mode_and_scope() {
        let verify_preview = crate::cli::describe_tool_approval_call(&json!({
            "tool": "spawn_agent",
            "args": {"label": "Run tests", "task": "cargo test", "mode": "verify"}
        }));
        assert_eq!(verify_preview.detail, ": [Run tests] (mode=verify)");
        let scoped_edit_preview = crate::cli::describe_tool_approval_call(&json!({
            "tool": "spawn_agent",
            "args": {"label": "Frontend", "task": "patch", "mode": "edit", "scope": ["frontend/"]}
        }));
        assert_eq!(
            scoped_edit_preview.detail,
            ": [Frontend] (mode=edit, scope=[frontend/])"
        );
        let review_preview = crate::cli::describe_tool_approval_call(&json!({
            "tool": "spawn_agent",
            "args": {"label": "Audit", "task": "check", "mode": "review"}
        }));
        assert_eq!(review_preview.detail, ": [Audit] (mode=review)");
        let invalid_preview = crate::cli::describe_tool_approval_call(&json!({
            "tool": "spawn_agent",
            "args": {"label": "Bad", "task": "x", "mode": "VERIFY"}
        }));
        assert_eq!(invalid_preview.detail, ": [Bad] (mode=invalid)");

        // Inspector list suffix and detail header reflect mode + scope, and retention keeps both.
        let mut store = ToolBlockStore::default();
        let hl = HighlightCache::default();
        let block_id = store.on_tool_started(
            1,
            0,
            "spawn_agent".into(),
            json!({"label": "Frontend", "task": "update ui", "mode": "edit", "scope": ["frontend/"]}),
            true,
        );
        let item = store.get(block_id).unwrap().items[0].as_tool().unwrap();
        assert_eq!(item.compact_option_suffix(), " (edit · frontend/)");
        let detail_lines = store.detail_lines(block_id, 80, &hl);
        let rendered: String = detail_lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            rendered.contains("worker [Frontend] · edit")
                && rendered.contains("[scope: frontend/]"),
            "{rendered}"
        );

        let retained = compact_args_for_retention(&json!({
            "label": "Frontend",
            "task": "very long prompt",
            "mode": "edit",
            "scope": ["frontend/"]
        }));
        assert_eq!(retained["mode"], json!("edit"));
        assert_eq!(retained["scope"], json!(["frontend/"]));
    }

    #[test]
    fn lazy_detail_cache_hits_and_invalidates_on_rev_or_width_change() {
        let mut store = ToolBlockStore::default();
        let hl = HighlightCache::default();
        let block_id = store.on_tool_started(
            1,
            0,
            "run_shell".into(),
            json!({"command": "cargo test"}),
            true,
        );
        let a = store.detail_lines(block_id, 50, &hl);
        let b = store.detail_lines(block_id, 50, &hl);
        assert!(Rc::ptr_eq(&a, &b));
        assert_eq!(store.detail_cache_stats(), (1, 1));

        // Streaming chunk bumps rev -> invalidates cache
        store.on_tool_output_chunk(1, 0, "s1_c0", None, OutputStream::Stdout, "running tests\n");
        let c = store.detail_lines(block_id, 50, &hl);
        assert!(!Rc::ptr_eq(&a, &c));
        assert_eq!(store.detail_cache_stats(), (1, 2));

        // Width change invalidates cache
        let d = store.detail_lines(block_id, 40, &hl);
        assert!(!Rc::ptr_eq(&c, &d));
        assert_eq!(store.detail_cache_stats(), (1, 3));
    }

    #[test]
    fn payload_budget_prunes_oldest_sealed_block_keeping_headers() {
        let mut store = ToolBlockStore::default();
        let hl = HighlightCache::default();
        store.set_max_payload_bytes_for_test(200);

        let b1 = store.on_tool_started(1, 0, "run_shell".into(), json!({"command": "cmd1"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "run_shell",
            true,
            "x".repeat(150),
            false,
            10,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        let b2 = store.on_tool_started(1, 0, "run_shell".into(), json!({"command": "cmd2"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "run_shell",
            true,
            "y".repeat(150),
            false,
            20,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        assert!(store.get(b1).unwrap().pruned);
        let b1_tool = store.get(b1).unwrap().items[0].as_tool().unwrap();
        assert!(matches!(
            b1_tool.payload_state,
            PayloadState::Pruned | PayloadState::PermanentlyPruned
        ));
        assert!(b1_tool.output.is_none());
        assert_eq!(b1_tool.tool, "run_shell");
        assert_eq!(b1_tool.args["command"], "cmd1");
        assert!(store.payload_bytes() <= 200);
        assert!(!store.get(b2).unwrap().pruned);

        let pruned_view = store.detail_lines(b1, 50, &hl);
        let text: String = pruned_view
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Details pruned after retention"));
    }

    #[test]
    fn build_from_turn_steps_restores_completed_cancelled_and_pruned() {
        let mut store = ToolBlockStore::default();
        let steps = vec![AgentStepRecord {
            step: 1,
            model_response: String::new(),
            tool_calls: vec![
                ToolCallRequest {
                    call_id: None,
                    tool: "read_file".into(),
                    args: json!({"path": "src/lib.rs"}),
                },
                ToolCallRequest {
                    call_id: None,
                    tool: "edit_file".into(),
                    args: json!({"path": "src/lib.rs", "old_text": "a", "new_text": "b"}),
                },
            ],
            observations: vec![ToolOutput {
                call_id: None,
                tool: "read_file".into(),
                ok: true,
                output: "fn main() {}".into(),
                artifacts: vec![],
                elapsed_ms: 5,
                subagent_trace: None,
            }],
            notes: vec![],
            thought: None,
            timing: crate::domain::StepTiming::default(),
            usage: None,
            finish_reason: None,
        }];
        let (id, _) = store
            .build_from_turn_steps(&steps, false, AfterTurnPolicy::Fit, true)
            .unwrap();
        let block = store.get(id).unwrap();
        assert_eq!(block.items[0].status(), ToolStatus::Done(true));
        assert_eq!(block.items[1].status(), ToolStatus::Cancelled);

        let (pruned_id, _) = store
            .build_from_turn_steps(&steps, true, AfterTurnPolicy::Fit, true)
            .unwrap();
        assert!(store.get(pruned_id).unwrap().pruned);
        let p_tool = store.get(pruned_id).unwrap().items[0].as_tool().unwrap();
        assert_eq!(p_tool.payload_state, PayloadState::PermanentlyPruned);
        assert!(p_tool.output.is_none());
    }

    #[test]
    fn read_file_displays_line_range_in_list_header_and_body_without_double_numbering() {
        let mut store = ToolBlockStore::default();
        let b = store.on_tool_started(
            1,
            0,
            "read_file".into(),
            json!({"path": "src/very/deep/module/render.rs", "start_line": 100, "end_line": 102}),
            true,
        );
        // Before completion: left list row preserves `:100-102` even when narrow, and Inspector
        // header & body explicitly show `lines 100..=102`.
        let block = store.get(b).unwrap();
        let row_text: String = render_tool_item_row(&block.items[0], true, 36, "⠋")
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(
            row_text.contains("render.rs:100-102"),
            "narrow left row must keep filename and range: {row_text:?}"
        );
        let hdr_before: String = inspector_header_line(block, 90, "⠋")
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(hdr_before.contains("lines 100..=102"), "{hdr_before:?}");

        // After completion with real ReadFileTool output: shows `lines 100..=102 of 644`
        // and renders single clean line numbers (NO double numbering).
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "File: src/very/deep/module/render.rs (lines 100..=102 of 644)\n 100 | fn alpha() {}\n 101 | fn beta() {}\n 102 | fn gamma() {}\n... [542 more line(s); call read_file with start_line=103]".into(),
            false,
            6,
            None,
        );
        let block = store.get(b).unwrap();
        let hdr_after: String = inspector_header_line(block, 90, "⠋")
            .into_iter()
            .map(|s| s.text)
            .collect();
        assert!(
            hdr_after.contains("lines 100..=102 of 644"),
            "{hdr_after:?}"
        );

        let hl = HighlightCache::default();
        let body_text: String = store
            .detail_lines(b, 80, &hl)
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(body_text.contains("lines 100..=102 of 644"), "{body_text}");
        assert!(body_text.contains(" 100 │ fn alpha() {}"), "{body_text}");
        assert!(
            !body_text.contains("100 │ File:"),
            "ReadFileTool header must not be double-numbered: {body_text}"
        );
        assert!(
            !body_text.contains("101 │  100 |"),
            "ReadFileTool code lines must not be double-numbered: {body_text}"
        );
        assert!(body_text.contains("... [542 more line(s)"), "{body_text}");

        // Default read_file (no explicit start/end args) still shows explicit default range before
        // output and actual resolved range after output.
        let b2 = store.on_tool_started(
            2,
            0,
            "read_file".into(),
            json!({"path": "Cargo.toml"}),
            true,
        );
        let default_item = store.get(b2).unwrap().items[1].as_tool().unwrap();
        assert_eq!(default_item.compact_option_suffix(), ":1-500");
        assert_eq!(
            default_item.read_file_range_label().as_deref(),
            Some("lines 1..=500 (default)")
        );
        store.on_tool_finished(
            2,
            0,
            "s2_c0",
            None,
            "read_file",
            true,
            "File: Cargo.toml (lines 1..=42 of 42)\n   1 | [package]".into(),
            false,
            3,
            None,
        );
        let resolved_item = store.get(b2).unwrap().items[1].as_tool().unwrap();
        assert_eq!(resolved_item.compact_option_suffix(), ":1-42");
        assert_eq!(
            resolved_item.read_file_range_label().as_deref(),
            Some("lines 1..=42 of 42")
        );

        // Compact call options for other tools.
        let grep_b = store.on_tool_started(
            3,
            0,
            "grep_search".into(),
            json!({"pattern": "State", "path": "src/tui", "glob": "*.rs", "output_mode": "files_with_matches"}),
            true,
        );
        assert_eq!(
            store
                .get(grep_b)
                .unwrap()
                .items
                .last()
                .unwrap()
                .as_tool()
                .unwrap()
                .compact_option_suffix(),
            " (in src/tui, *.rs, files)"
        );
    }

    #[test]
    fn feed_mode_caches_completed_items_abbreviates_huge_items_and_single_view_shows_full() {
        let mut store = ToolBlockStore::default();
        let big_read = (1..=80)
            .map(|i| format!("line-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let b = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "a.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            big_read,
            false,
            5,
            None,
        );
        store.on_tool_started(
            2,
            0,
            "run_shell".into(),
            json!({"command": "cargo test"}),
            true,
        );

        let hl = HighlightCache::default();
        // First Feed render wraps both items once (wrap_count == 2), abbreviates the 80-line
        // earlier item in Live Feed to keep CPU/RAM light, keeping head & tail visible.
        let feed1 = store.detail_lines(b, 60, &hl);
        assert_eq!(store.item_wrap_count(), 2);
        let text1: String = feed1
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text1.contains("line-01") && text1.contains("line-80"));
        assert!(
            text1.contains("lines omitted in Live Feed"),
            "very long completed item should abbreviate in Live Feed: {text1}"
        );

        // Streaming 5 live chunks into item #1 MUST NOT re-wrap completed item #0 (only +1 wrap per chunk)!
        for c in 1..=5 {
            store.on_tool_output_chunk(
                2,
                0,
                "s2_c0",
                None,
                OutputStream::Stdout,
                &format!("chunk-{c}\n"),
            );
            let _ = store.detail_lines(b, 60, &hl);
        }
        assert_eq!(
            store.item_wrap_count(),
            2 + 5,
            "completed earlier tool must hit per-item cache with zero re-wraps on streaming chunks"
        );

        // Selecting item #0 directly (Single-Tool view) shows 100% of all 80 lines with 0 re-wraps!
        store.select_item(b, 0);
        let single = store.detail_lines(b, 60, &hl);
        assert_eq!(
            store.item_wrap_count(),
            2 + 5,
            "switching to single-tool view must reuse the per-item cache"
        );
        let single_text: String = single
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            single_text.contains("line-01")
                && single_text.contains("line-45")
                && single_text.contains("line-80"),
            "single-tool Inspector must show 100% of received content untruncated: {single_text}"
        );
        assert!(!single_text.contains("lines omitted"));
    }

    #[test]
    fn tool_finish_frees_live_chunks_and_active_mutations_keep_layout_rev_stable() {
        let mut store = ToolBlockStore::default();
        let rev0 = store.layout_rev();
        let b = store.on_tool_started(
            1,
            0,
            "run_shell".into(),
            json!({"command": "echo hi"}),
            true,
        );
        assert_eq!(
            store.layout_rev(),
            rev0,
            "active block tool start must not invalidate sealed transcript LineCache"
        );
        store.on_tool_output_chunk(1, 0, "s1_c0", None, OutputStream::Stdout, &"a".repeat(2048));
        let bytes_while_live = store.payload_bytes();
        assert!(bytes_while_live >= 2048);

        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "run_shell",
            true,
            "done".into(),
            false,
            12,
            None,
        );
        let item = store.get(b).unwrap().items[0].as_tool().unwrap();
        assert!(
            item.live_chunks.is_empty() && item.live_bytes == 0,
            "final non-empty output must release duplicate live_chunks RAM immediately"
        );
        assert!(
            store.payload_bytes() < 256,
            "payload_bytes must drop after freeing live_chunks: {}",
            store.payload_bytes()
        );

        assert!(store
            .seal_active_block(AfterTurnPolicy::Fit, false)
            .is_some());
        assert_eq!(
            store.layout_rev(),
            rev0,
            "sealing active block appends incrementally and must not reset sealed LineCache"
        );
    }

    #[test]
    fn ast_tools_render_structured_inspector_without_double_numbering() {
        let mut store = ToolBlockStore::default();

        // 1. find_symbol (include_body=true) must NOT stamp fake line numbers on headers or double-number body.
        let b = store.on_tool_started(
            1,
            0,
            "find_symbol".into(),
            json!({"name": "Grep::execute", "path": "src", "include_body": true}),
            false,
        );
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "find_symbol",
            true,
            "Found 1 definition(s) of 'Grep::execute':\nsrc/lib.rs:40-42  Grep::execute  // Runs grep\n  40 | fn execute() {\n  41 |     run()\n  42 | }\n... [10 more line(s); call read_file with start_line=43]".into(),
            false,
            8,
            None,
        );
        let hl = HighlightCache::default();
        let sym_lines = store.detail_lines(b, 90, &hl);
        let sym_text: String = sym_lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            sym_text.contains("Grep::execute · path=src · include_body=true"),
            "{sym_text}"
        );
        assert!(sym_text.contains("Found 1 definition(s)"), "{sym_text}");
        assert!(sym_text.contains("  40 │ fn execute() {"), "{sym_text}");
        assert!(
            !sym_text.contains("   1 │ Found"),
            "find_symbol header must NOT get fake line numbers: {sym_text}"
        );
        assert!(
            !sym_text.contains("   3 │   40 |"),
            "find_symbol body must NOT get double line numbers: {sym_text}"
        );

        // 2. code_outline structured rendering
        store.on_tool_started(
            1,
            1,
            "code_outline".into(),
            json!({"path": "src/lib.rs"}),
            false,
        );
        store.on_tool_finished(
            1,
            1,
            "s1_c1",
            None,
            "code_outline",
            true,
            "src/lib.rs (rust, 120 lines, 2 definitions)\n10-30  pub struct App  // Main app\n  12-20  pub fn run(&self)".into(),
            false,
            5,
            None,
        );
        store.select_item(b, 1);
        let outline_lines = store.detail_lines(b, 90, &hl);
        assert!(
            outline_lines.iter().any(|l| l
                .iter()
                .any(|s| s.text.contains("src/lib.rs (rust") && s.face == Face::ACCENT_BOLD)),
            "code_outline file header should be ACCENT_BOLD"
        );
        assert!(
            outline_lines.iter().any(|l| l
                .iter()
                .any(|s| s.text == "10-30  " && s.face == Face::MUTED)
                && l.iter()
                    .any(|s| s.text == "pub struct App" && s.face == Face::CODE)),
            "code_outline entries should split line span and signature faces"
        );

        // 3. find_references structured rendering
        store.on_tool_started(
            1,
            2,
            "find_references".into(),
            json!({"name": "Grep::execute", "path": "src", "include_tests": true, "max_results": 30}),
            false,
        );
        store.on_tool_finished(
            1,
            2,
            "s1_c2",
            None,
            "find_references",
            true,
            "Found 1 reference(s) to 'Grep::execute' in 1 file(s):\nsrc/main.rs\n  18 [fn main]  grep.execute()".into(),
            false,
            7,
            None,
        );
        store.select_item(b, 2);
        let ref_lines = store.detail_lines(b, 90, &hl);
        assert!(
            ref_lines.iter().any(|l| l
                .iter()
                .any(|s| s.text == "src/main.rs" && s.face == Face::ACCENT_BOLD)),
            "find_references file header should be ACCENT_BOLD"
        );
        assert!(
            ref_lines.iter().any(|l| l
                .iter()
                .any(|s| s.text.contains("[fn main]") && s.face == Face::ACCENT)
                && l.iter()
                    .any(|s| s.text.contains("grep.execute()") && s.face == Face::CODE)),
            "find_references rows should highlight enclosing scope and call line"
        );
    }

    #[cfg(feature = "tree-sitter")]
    #[test]
    fn inspector_async_highlighting_renders_plain_first_then_upgrades_without_reflow() {
        use super::super::{highlight::HighlightWorker, markdown::SyntaxRole, worker::Update};
        use std::time::Duration;

        let plain_of = |lines: &[markdown::Line]| -> String {
            lines
                .iter()
                .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let (tx, mut rx) = tokio::sync::mpsc::channel(32);
        let mut hl = HighlightCache::default();
        hl.attach_worker(HighlightWorker::spawn(tx));

        let mut store = ToolBlockStore::default();
        // 0: read_file (Rust with pre-numbered ReadFileTool output)
        let b = store.on_tool_started(
            1,
            0,
            "read_file".into(),
            json!({"path": "src/demo.rs", "start_line": 10, "end_line": 12}),
            false,
        );
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "File: src/demo.rs (lines 10..=12 of 50)\n  10 | pub fn greet(name: &str) -> String {\n  11 |     // greeting\n  12 |     format!(\"hi {name}\")\n... [38 more line(s)]".into(),
            false,
            4,
            None,
        );
        // 1: edit_file (Rust diff with old_text + new_text)
        store.on_tool_started(
            1,
            1,
            "edit_file".into(),
            json!({
                "path": "src/demo.rs",
                "old_text": "let old = 1;",
                "new_text": "let new = \"two\";"
            }),
            false,
        );
        // 2: write_file (Python)
        store.on_tool_started(
            1,
            2,
            "write_file".into(),
            json!({
                "path": "scripts/run.py",
                "content": "def main():\n    return \"ok\"\n"
            }),
            false,
        );
        // 3: run_shell with unified diff output (`git diff`)
        store.on_tool_started(
            1,
            3,
            "run_shell".into(),
            json!({"command": "git diff src/demo.rs"}),
            false,
        );
        store.on_tool_finished(
            1,
            3,
            "s1_c3",
            None,
            "run_shell",
            true,
            "diff --git a/src/demo.rs b/src/demo.rs\n--- a/src/demo.rs\n+++ b/src/demo.rs\n@@ -1,2 +1,2 @@\n-let a = 1;\n+let a = \"hi\";".into(),
            false,
            9,
            None,
        );

        // Capture immediate plain first-frame outputs (schedules all items in background).
        let mut before = Vec::new();
        for idx in 0..4 {
            store.select_item(b, idx);
            let lines = store.detail_lines(b, 50, &hl);
            assert!(
                lines
                    .iter()
                    .flatten()
                    .all(|s| s.face.syntax == SyntaxRole::None),
                "first paint for item {idx} must be instant plain text without blocking"
            );
            before.push((lines.len(), plain_of(&lines)));
        }

        // Wait for all scheduled background worker jobs to finish and apply into HighlightCache.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            while let Ok(Update::HighlightReady { key, doc }) = rx.try_recv() {
                hl.apply_result(key, doc);
            }
            if hl.in_flight_len() == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            hl.in_flight_len(),
            0,
            "all scheduled highlight jobs must finish before deadline"
        );

        // Re-render every item: exact same line count and plain text (ZERO reflow), now syntax-colored!
        for (idx, (before_len, before_text)) in before.iter().enumerate() {
            store.select_item(b, idx);
            let after = store.detail_lines(b, 50, &hl);
            assert_eq!(
                after.len(),
                *before_len,
                "item {idx} wrapped line count must stay identical after highlight"
            );
            assert_eq!(
                plain_of(&after),
                *before_text,
                "item {idx} text must stay identical after highlight"
            );
            assert!(
                after.iter().flatten().any(
                    |s| s.face.syntax != SyntaxRole::None && s.face.syntax != SyntaxRole::Plain
                ),
                "item {idx} must now contain semantic syntax tokens"
            );
        }

        // Specifically verify edit_file keeps DiffBg::Removed / DiffBg::Added alongside syntax roles.
        store.select_item(b, 1);
        let edit_lines = store.detail_lines(b, 50, &hl);
        assert!(
            edit_lines.iter().flatten().any(|s| s.text == "let"
                && s.face.syntax == SyntaxRole::Keyword
                && s.face.diff_bg == DiffBg::Removed),
            "edit_file removed line must have Keyword fg + Removed diff bg"
        );
        assert!(
            edit_lines.iter().flatten().any(|s| s.text.contains("two")
                && s.face.syntax == SyntaxRole::String
                && s.face.diff_bg == DiffBg::Added),
            "edit_file added line must have String fg + Added diff bg"
        );
    }

    #[test]
    fn grep_search_highlights_matched_substrings_immediately_and_overlays_async_syntax() {
        let plain_of = |lines: &[markdown::Line]| -> String {
            lines
                .iter()
                .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };

        let mut store = ToolBlockStore::default();
        let b = store.on_tool_started(
            1,
            0,
            "grep_search".into(),
            json!({"pattern": "render_\\w+", "path": "src", "context": 1}),
            false,
        );
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "grep_search",
            true,
            concat!(
                "Found 2 match(es) in 1 file(s):\n",
                "src/tui/render.rs\n",
                "10-pub fn setup() {}\n",
                "11:pub fn render_frame() { render_footer(); }\n",
                "--\n",
                "42:    // call render_header\n",
                "[stopped at head_limit=50; more results may exist - narrow pattern/path/glob]"
            )
            .into(),
            false,
            6,
            None,
        );

        // Attach async worker (real TUI flow): frame 1 STILL renders plain + Face::SEARCH_MATCH
        // immediately without blocking, and schedules background Tree-sitter highlighting.
        #[cfg(feature = "tree-sitter")]
        let (mut hl, mut rx) = {
            use super::super::highlight::HighlightWorker;
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let mut cache = HighlightCache::default();
            cache.attach_worker(HighlightWorker::spawn(tx));
            (cache, rx)
        };
        #[cfg(not(feature = "tree-sitter"))]
        let hl = HighlightCache::default();

        let first = store.detail_lines(b, 80, &hl);
        let first_text = plain_of(&first);
        assert!(first_text.contains("src/tui/render.rs"), "{first_text}");
        assert!(
            first_text.contains("  11 │ pub fn render_frame() { render_footer(); }"),
            "{first_text}"
        );
        assert!(
            first_text.contains("  10 · pub fn setup() {}"),
            "{first_text}"
        );
        let matched_texts: Vec<&str> = first
            .iter()
            .flatten()
            .filter(|s| s.face == Face::SEARCH_MATCH)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(
            matched_texts,
            vec!["render_frame", "render_footer", "render_header"]
        );

        // Once async Tree-sitter worker finishes: non-matched code upgrades to syntax colors
        // while matched substrings remain Face::SEARCH_MATCH with ZERO reflow!
        #[cfg(feature = "tree-sitter")]
        {
            use super::super::{markdown::SyntaxRole, worker::Update};
            use std::time::Duration;

            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline && hl.rev() == 0 {
                while let Ok(Update::HighlightReady { key, doc }) = rx.try_recv() {
                    hl.apply_result(key, doc);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(hl.rev() > 0);
            let second = store.detail_lines(b, 80, &hl);
            assert_eq!(second.len(), first.len(), "no reflow on syntax upgrade");
            assert_eq!(plain_of(&second), first_text, "exact text preserved");
            assert!(
                second
                    .iter()
                    .flatten()
                    .any(|s| s.text == "fn" && s.face.syntax == SyntaxRole::Keyword),
                "surrounding Rust tokens must be syntax highlighted"
            );
            let matched_after: Vec<&str> = second
                .iter()
                .flatten()
                .filter(|s| s.face == Face::SEARCH_MATCH)
                .map(|s| s.text.as_str())
                .collect();
            assert_eq!(
                matched_after,
                vec!["render_frame", "render_footer", "render_header"]
            );
        }

        // Smart-case + fixed_strings
        store.on_tool_started(
            1,
            1,
            "grep_search".into(),
            json!({"pattern": "Foo[0]", "fixed_strings": true}),
            false,
        );
        store.on_tool_finished(
            1,
            1,
            "s1_c1",
            None,
            "grep_search",
            true,
            "Found 1 match(es) in 1 file(s):\nnotes.txt\n3:value = Foo[0] and foo[0]".into(),
            false,
            2,
            None,
        );
        store.select_item(b, 1);
        let fixed_lines = store.detail_lines(b, 80, &hl);
        let fixed_matches: Vec<&str> = fixed_lines
            .iter()
            .flatten()
            .filter(|s| s.face == Face::SEARCH_MATCH)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(
            fixed_matches,
            vec!["Foo[0]"],
            "smart-case uppercase literal must match Foo[0] only"
        );
    }

    #[test]
    fn standalone_chat_thought_minimal_toggle_and_agent_unified_block() {
        let mut store = ToolBlockStore::default();
        let hl = HighlightCache::default();

        // 1. Standalone Chat Thought: no 2-col split (`has_any_tools() == false`)
        let b = store.on_thought_delta(
            1,
            0,
            "Checking lock order in store.rs\nStep 2: verify WAL",
            None,
            true,
        );
        store.on_thought_redacted(1, 1, 64, None, true);
        store.finish_active_thought(Some(320));

        assert!(!store.has_any_tools());
        let block = store.get(b).unwrap();
        assert!(block.is_standalone_thought());
        assert!(!block.has_tools());

        // Minimal mode: compact 1-line summary (no body text leaked)
        let min_render = render_block_left(
            block,
            80,
            None,
            false,
            &std::collections::VecDeque::new(),
            AfterTurnPolicy::Fit,
            crate::domain::ThoughtsConfig::default(),
            24,
            None,
            "⠋",
            &hl,
        );
        let min_text: String = min_render
            .lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(min_text.contains("Thought"), "{min_text}");
        assert!(min_text.contains("1 redacted"), "{min_text}");
        assert!(!min_text.contains("Checking lock order"), "{min_text}");

        // Alt+T toggle expands standalone thought inline to show plain + redacted summary
        assert!(store.toggle_latest_thought());
        let exp_render = render_block_left(
            store.get(b).unwrap(),
            80,
            None,
            false,
            &std::collections::VecDeque::new(),
            AfterTurnPolicy::Fit,
            crate::domain::ThoughtsConfig::default(),
            24,
            None,
            "⠋",
            &hl,
        );
        let exp_text: String = exp_render
            .lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(exp_text.contains("Checking lock order"), "{exp_text}");
        assert!(exp_text.contains("Redacted"), "{exp_text}");

        // 2. Agent mode: tool call after thought merges into the SAME ToolBlock (zero fragmentation!)
        let b_tool = store.on_tool_started(
            1,
            0,
            "read_file".into(),
            json!({"path": "src/store.rs"}),
            true,
        );
        assert_eq!(b_tool, b);
        assert!(store.has_any_tools());
        let unified = store.get(b).unwrap();
        assert!(unified.has_tools());
        assert!(!unified.is_standalone_thought());
        assert_eq!(unified.items.len(), 2);
        assert!(unified.items[0].as_thought().is_some());
        assert!(unified.items[1].as_tool().is_some());
    }

    #[test]
    fn build_from_turn_steps_restores_all_four_thought_statuses() {
        use crate::domain::{StepThought, StepTiming, ThoughtBlock, ThoughtStatus};
        let mut store = ToolBlockStore::default();
        let make_step =
            |step: usize, status: ThoughtStatus, blocks: Vec<ThoughtBlock>| AgentStepRecord {
                step,
                model_response: String::new(),
                tool_calls: vec![],
                observations: vec![],
                notes: vec![],
                thought: Some(StepThought {
                    status,
                    blocks,
                    plain_chars: 16,
                    redacted_count: 0,
                    redacted_bytes: 0,
                    tokens: Some(150),
                }),
                timing: StepTiming {
                    thinking_ms: 600,
                    answer_ms: 200,
                    tools_ms: 0,
                },
                usage: None,
                finish_reason: None,
            };
        let steps = vec![
            make_step(
                1,
                ThoughtStatus::Available,
                vec![ThoughtBlock::Plain {
                    text: "Restored thought".into(),
                    signature: None,
                }],
            ),
            make_step(2, ThoughtStatus::Pruned, vec![]),
            make_step(3, ThoughtStatus::TempStatsOnly, vec![]),
            make_step(4, ThoughtStatus::HiddenByProvider, vec![]),
        ];
        let (id, _) = store
            .build_from_turn_steps(&steps, false, AfterTurnPolicy::Fit, true)
            .unwrap();
        let block = store.get(id).unwrap();
        assert_eq!(block.items.len(), 4);
        assert_eq!(
            block.items[0].as_thought().unwrap().availability,
            ThoughtStatus::Available
        );
        assert_eq!(
            block.items[1].as_thought().unwrap().availability,
            ThoughtStatus::Pruned
        );
        assert_eq!(
            block.items[2].as_thought().unwrap().availability,
            ThoughtStatus::TempStatsOnly
        );
        assert_eq!(
            block.items[3].as_thought().unwrap().availability,
            ThoughtStatus::HiddenByProvider
        );
    }

    #[test]
    fn wrap_always_allow_footer_lines_never_exceeds_max_width() {
        let prefixes = vec![
            "cat".to_owned(),
            "grep".to_owned(),
            "git status".to_owned(),
            "한글명령".to_owned(),
            "superlongcommandprefixname".to_owned(),
        ];
        // Test exact boundary widths: tiny (8, 10), header-exact (14, 15), item-exact (17), normal (36)
        for max_w in [6, 8, 10, 14, 15, 17, 20, 36] {
            let lines = wrap_always_allow_footer_lines(&prefixes, " always: ", max_w);
            assert!(!lines.is_empty(), "max_w={max_w}");
            for (i, line) in lines.iter().enumerate() {
                let text: String = line.iter().map(|s| s.text.as_str()).collect();
                let w = text.width();
                assert!(
                    w <= max_w,
                    "max_w={max_w}, row {i} exceeded width ({w} > {max_w}): {text:?}"
                );
            }
            // In compact header widths (6..14), `[A]` must be separated by whitespace from the first command.
            if (6..14).contains(&max_w) {
                let first: String = lines[0].iter().map(|s| s.text.as_str()).collect();
                assert!(
                    !first.contains("[A]cat"),
                    "max_w={max_w}: missing space after [A] in {first:?}"
                );
            }
            // Every prefix's characters must be preserved across wrapped lines.
            let joined_no_ws: String = lines
                .iter()
                .flat_map(|l| l.iter().map(|s| s.text.as_str()))
                .collect::<String>()
                .chars()
                .filter(|c| !c.is_whitespace())
                .collect();
            for p in &prefixes {
                let compact: String = p.chars().filter(|c| !c.is_whitespace()).collect();
                assert!(
                    joined_no_ws.contains(&compact),
                    "max_w={max_w}: missing {p:?} in {joined_no_ws:?}"
                );
            }
        }
    }

    #[test]
    fn attach_timeline_item_matches_provider_call_id_across_multi_block_turn_and_upgrades_truncated(
    ) {
        let mut store = ToolBlockStore::default();
        // Block 1 (sealed mid-turn by steer/notice)
        let b1 = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "first.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "truncated_head".into(),
            true,
            10,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        // Block 2 (active)
        let b2 =
            store.on_tool_started(1, 1, "read_file".into(), json!({"path": "second.rs"}), true);
        store.on_tool_finished(
            1,
            1,
            "s1_c1",
            None,
            "read_file",
            true,
            "second_body".into(),
            false,
            12,
            None,
        );

        // Attach committed items using provider-native call_ids ("toolu_*") + call_index
        let exec1 = crate::rpc::pb::ToolExecutionItem {
            step: 1,
            call_id: "toolu_provider_0".into(),
            tool_name: "read_file".into(),
            args_json: json!({"path": "first.rs"}).to_string(),
            ok: true,
            output: "full_untruncated_body_from_db".into(),
            artifacts: vec![],
            elapsed_ms: 10,
            pruned: false,
            cancelled: false,
            call_index: 0,
            subagent: None,
            summary: None,
        };
        let exec2 = crate::rpc::pb::ToolExecutionItem {
            step: 1,
            call_id: "toolu_provider_1".into(),
            tool_name: "read_file".into(),
            args_json: json!({"path": "second.rs"}).to_string(),
            ok: true,
            output: "second_body".into(),
            artifacts: vec![],
            elapsed_ms: 12,
            pruned: false,
            cancelled: false,
            call_index: 1,
            subagent: None,
            summary: None,
        };
        assert!(store.attach_timeline_item("ti_1".into(), &exec1));
        assert!(store.attach_timeline_item("ti_2".into(), &exec2));

        let item1 = store.get(b1).unwrap().items[0].as_tool().unwrap();
        assert_eq!(item1.timeline_item_id.as_deref(), Some("ti_1"));
        assert_eq!(item1.payload_state, PayloadState::Loaded);
        assert_eq!(
            item1.output.as_deref(),
            Some("full_untruncated_body_from_db")
        );

        let item2 = store.get(b2).unwrap().items[0].as_tool().unwrap();
        assert_eq!(item2.timeline_item_id.as_deref(), Some("ti_2"));
        assert_eq!(item2.payload_state, PayloadState::Loaded);
    }

    #[test]
    fn hydrated_block_is_protected_from_immediate_re_prune_and_becomes_evictable_later() {
        let mut store = ToolBlockStore::default();
        store.set_max_payload_bytes_for_test(200);

        let b1 = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "a.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "a".repeat(180),
            false,
            5,
            None,
        );
        store.attach_timeline_item(
            "ti_b1".into(),
            &crate::rpc::pb::ToolExecutionItem {
                step: 1,
                call_id: "s1_c0".into(),
                tool_name: "read_file".into(),
                args_json: json!({"path": "a.rs"}).to_string(),
                ok: true,
                output: "a".repeat(180),
                artifacts: vec![],
                elapsed_ms: 5,
                pruned: false,
                cancelled: false,
                call_index: 0,
                subagent: None,
                summary: None,
            },
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        // Second block forces b1 to prune locally -> PayloadState::Pruned (reloadable)
        let _b2 = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "b.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "b".repeat(180),
            false,
            5,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        assert!(store.get(b1).unwrap().pruned);
        assert_eq!(
            store.get(b1).unwrap().items[0]
                .as_tool()
                .unwrap()
                .payload_state,
            PayloadState::Pruned
        );

        // Hydrate b1 with a 250-byte payload (> 200-byte budget!)
        store.set_focused(b1);
        let req = store
            .begin_hydration_for_focused(false)
            .expect("must start hydration");
        assert_eq!(req, (b1, 0, "ti_b1".to_string(), PayloadState::Pruned));
        assert_eq!(
            store.get(b1).unwrap().items[0]
                .as_tool()
                .unwrap()
                .payload_state,
            PayloadState::Hydrating
        );

        let hydrated_item = crate::rpc::pb::TimelineItem {
            id: "ti_b1".into(),
            session_id: "ses_1".into(),
            seq: 1,
            run_id: Some("r1".into()),
            created_at_ms: 1,
            body: Some(crate::rpc::pb::timeline_item::Body::ToolExecution(
                crate::rpc::pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "read_file".into(),
                    args_json: json!({"path": "a.rs", "extra": "restored_arg"}).to_string(),
                    ok: true,
                    output: "A".repeat(250),
                    artifacts: vec![],
                    elapsed_ms: 5,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        };
        assert!(store.apply_hydrated_timeline_item(b1, 0, "ti_b1", hydrated_item));

        // b1 must NOT be immediately re-pruned even though 250 > 200, and block.pruned must be false.
        assert!(!store.get(b1).unwrap().pruned);
        let b1_tool = store.get(b1).unwrap().items[0].as_tool().unwrap();
        assert_eq!(b1_tool.payload_state, PayloadState::Loaded);
        assert_eq!(b1_tool.output.as_deref(), Some("A".repeat(250).as_str()));
        assert_eq!(b1_tool.args["extra"], "restored_arg");

        // Moving to a new block b3 must allow b1 to be pruned again (block.pruned invariant).
        let _b3 = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "c.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "c".repeat(180),
            false,
            5,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);
        assert!(store.get(b1).unwrap().pruned);
        assert_eq!(
            store.get(b1).unwrap().items[0]
                .as_tool()
                .unwrap()
                .payload_state,
            PayloadState::Pruned
        );
    }

    #[test]
    fn follow_feed_renders_all_tools_in_long_turn_without_cache_thrashing() {
        let mut store = ToolBlockStore::default();
        let mut bid = BlockId(1);
        for i in 0..135 {
            bid = store.on_tool_started(
                1,
                i,
                "read_file".into(),
                json!({"path": format!("file_{i:03}.rs")}),
                true,
            );
            store.on_tool_finished(
                1,
                i,
                &format!("s1_c{i}"),
                None,
                "read_file",
                true,
                format!("content_{i:03}"),
                false,
                1,
                None,
            );
        }
        let hl = HighlightCache::default();
        let lines = store.detail_lines(bid, 90, &hl);
        let text: String = lines
            .iter()
            .map(|l| l.iter().map(|s| s.text.as_str()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !text.contains("earlier tool(s)"),
            "Follow feed must not truncate earlier tools: {text}"
        );
        assert!(text.contains("[1/135]") && text.contains("file_000.rs"));
        assert!(text.contains("[135/135]") && text.contains("file_134.rs"));

        let wraps_after_first = store.item_wrap_count();
        assert_eq!(wraps_after_first, 135);

        // Appending one more tool must only wrap the 1 new tool (no O(N^2) cache thrashing!).
        store.on_tool_started(
            1,
            135,
            "read_file".into(),
            json!({"path": "file_135.rs"}),
            true,
        );
        store.on_tool_finished(
            1,
            135,
            "s1_c135",
            None,
            "read_file",
            true,
            "content_135".into(),
            false,
            1,
            None,
        );
        let _ = store.detail_lines(bid, 90, &hl);
        assert_eq!(
            store.item_wrap_count(),
            wraps_after_first + 1,
            "dynamic cache cap must prevent re-wrapping prior 135 items"
        );
    }

    #[test]
    fn mid_turn_sealed_pruned_block_recovers_to_reloadable_pruned_when_timeline_item_attaches() {
        let mut store = ToolBlockStore::default();
        store.set_max_payload_bytes_for_test(200);

        // Block 1 sealed mid-turn before timeline_item_id exists
        let b1 = store.on_tool_started(1, 0, "read_file".into(), json!({"path": "a.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "a".repeat(180),
            false,
            5,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        // Block 2 exceeds budget -> Block 1 is pruned while timeline_item_id is None
        let _b2 = store.on_tool_started(1, 1, "read_file".into(), json!({"path": "b.rs"}), true);
        store.on_tool_finished(
            1,
            1,
            "s1_c1",
            None,
            "read_file",
            true,
            "b".repeat(180),
            false,
            5,
            None,
        );
        assert_eq!(
            store.get(b1).unwrap().items[0]
                .as_tool()
                .unwrap()
                .payload_state,
            PayloadState::PermanentlyPruned
        );

        // Turn finishes: ItemAdded(ToolExecution { pruned: false }) arrives -> must recover to Pruned!
        let exec1 = crate::rpc::pb::ToolExecutionItem {
            step: 1,
            call_id: "toolu_1".into(),
            tool_name: "read_file".into(),
            args_json: json!({"path": "a.rs"}).to_string(),
            ok: true,
            output: "a".repeat(180),
            artifacts: vec![],
            elapsed_ms: 5,
            pruned: false,
            cancelled: false,
            call_index: 0,
            subagent: None,
            summary: None,
        };
        assert!(store.attach_timeline_item("ti_b1".into(), &exec1));
        let item1 = store.get(b1).unwrap().items[0].as_tool().unwrap();
        assert_eq!(item1.timeline_item_id.as_deref(), Some("ti_b1"));
        assert_eq!(item1.payload_state, PayloadState::Pruned);
    }

    #[test]
    fn late_hydration_response_does_not_evict_currently_focused_block_and_zero_byte_block_does_not_halt_eviction(
    ) {
        let mut store = ToolBlockStore::default();
        store.set_max_payload_bytes_for_test(260);

        // b0: zero-byte cancelled block (freed == 0 when pruned)
        let (b0, _) = store
            .build_from_activities(
                &[crate::session_restore::RestoredActivity::Tool {
                    timeline_item_id: "ti_b0".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "run_shell".into(),
                    args: json!({}),
                    ok: false,
                    cancelled: true,
                    output: String::new(),
                    elapsed_ms: 0,
                    pruned: false,
                    summary: None,
                    subagent: None,
                }],
                AfterTurnPolicy::Fit,
                false,
                false,
            )
            .unwrap();

        // b1: large block
        let (b1, _) = store
            .build_from_activities(
                &[crate::session_restore::RestoredActivity::Tool {
                    timeline_item_id: "ti_b1".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "read_file".into(),
                    args: json!({"path": "a.rs"}),
                    ok: true,
                    cancelled: false,
                    output: "a".repeat(200),
                    elapsed_ms: 5,
                    pruned: false,
                    summary: None,
                    subagent: None,
                }],
                AfterTurnPolicy::Fit,
                false,
                false,
            )
            .unwrap();

        // b2: large block -> forces budget eviction past zero-byte b0 to also prune b1!
        let (b2, _) = store
            .build_from_activities(
                &[crate::session_restore::RestoredActivity::Tool {
                    timeline_item_id: "ti_b2".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "read_file".into(),
                    args: json!({"path": "b.rs"}),
                    ok: true,
                    cancelled: false,
                    output: "b".repeat(200),
                    elapsed_ms: 5,
                    pruned: false,
                    summary: None,
                    subagent: None,
                }],
                AfterTurnPolicy::Fit,
                false,
                false,
            )
            .unwrap();

        assert!(store.get(b0).unwrap().pruned);
        assert!(
            store.get(b1).unwrap().pruned,
            "zero-byte b0 must not halt eviction of b1"
        );
        assert!(!store.get(b2).unwrap().pruned);

        // Start hydrating b1, then move focus to b2 before b1's response arrives.
        store.set_focused(b1);
        assert!(store.begin_hydration_for_focused(false).is_some());
        store.set_focused(b2);

        let hydrated_b1 = crate::rpc::pb::TimelineItem {
            id: "ti_b1".into(),
            session_id: "ses_1".into(),
            seq: 2,
            run_id: None,
            created_at_ms: 2,
            body: Some(crate::rpc::pb::timeline_item::Body::ToolExecution(
                crate::rpc::pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "read_file".into(),
                    args_json: json!({"path": "a.rs"}).to_string(),
                    ok: true,
                    output: "A".repeat(200),
                    artifacts: vec![],
                    elapsed_ms: 5,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        };
        assert!(store.apply_hydrated_timeline_item(b1, 0, "ti_b1", hydrated_b1.clone()));
        // Currently focused b2 must stay intact!
        assert!(
            !store.get(b2).unwrap().pruned,
            "late hydration of unfocused b1 must not evict focused b2"
        );
        // Calling apply_hydrated_timeline_item again when not Hydrating must return false.
        assert!(!store.apply_hydrated_timeline_item(b1, 0, "ti_b1", hydrated_b1));
    }

    #[test]
    fn turn_boundary_prevents_attach_timeline_item_from_matching_prior_failed_turn() {
        let mut store = ToolBlockStore::default();
        // Prior turn failed without committing ToolExecution -> timeline_item_id stays None
        let b_old =
            store.on_tool_started(1, 0, "read_file".into(), json!({"path": "old.rs"}), true);
        store.on_tool_finished(
            1,
            0,
            "s1_c0",
            None,
            "read_file",
            true,
            "old".into(),
            false,
            5,
            None,
        );
        store.seal_active_block(AfterTurnPolicy::Fit, false);

        // New turn starts
        store.mark_turn_boundary();
        let exec = crate::rpc::pb::ToolExecutionItem {
            step: 1,
            call_id: "toolu_new".into(),
            tool_name: "read_file".into(),
            args_json: json!({"path": "new.rs"}).to_string(),
            ok: true,
            output: "new".into(),
            artifacts: vec![],
            elapsed_ms: 5,
            pruned: false,
            cancelled: false,
            call_index: 0,
            subagent: None,
            summary: None,
        };
        assert!(!store.attach_timeline_item("ti_new".into(), &exec));
        assert_eq!(
            store.get(b_old).unwrap().items[0]
                .as_tool()
                .unwrap()
                .timeline_item_id,
            None
        );
    }
}
