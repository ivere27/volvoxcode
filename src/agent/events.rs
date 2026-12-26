use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::approval::{LivePolicy, ToolApprovalGate};
use super::cancel::CancelToken;

pub const DEFAULT_MAX_AGENT_STEPS: usize = usize::MAX;
pub const DEFAULT_SHELL_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SubagentTrace {
    pub subagent_id: String,
    pub mode: String,
    pub label: String,
    pub resolved_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub steps_used: u32,
    pub max_steps: u32,
    pub final_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::domain::TokenUsage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files_changed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<AgentStepRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub tool: String,
    pub ok: bool,
    pub output: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_trace: Option<Box<SubagentTrace>>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    /// The model produced a final answer without further tool calls.
    #[default]
    Completed,
    /// The step budget ran out before the model finished.
    MaxSteps,
    /// The loop was stopped by the stuck detector (repeated identical calls or consecutive errors).
    Stuck,
    /// The run was stopped because the model became inactive past the idle watchdog threshold.
    IdleTimeout,
    /// The run was cancelled by the user / supervisor.
    Cancelled,
}

impl AgentStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::MaxSteps => "max_steps",
            Self::Stuck => "stuck",
            Self::IdleTimeout => "idle_timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Snapshot of a finished agent's conversation state used by `resume_agent`.
#[derive(Debug, Clone, Default)]
pub struct AgentResumeState {
    /// Structured message history for API / native-tools backends.
    pub msg_history: Option<super::transcript::MessageHistory>,
    /// Plain-text conversation transcript for Web / text-fallback backends.
    pub transcript: Option<super::transcript::Transcript>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AgentStepRecord {
    pub step: usize,
    pub model_response: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought: Option<crate::domain::StepThought>,
    #[serde(default)]
    pub timing: crate::domain::StepTiming,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::domain::TokenUsage>,
    pub tool_calls: Vec<ToolCallRequest>,
    pub observations: Vec<ToolOutput>,
    /// Harness-side remarks for this step (malformed tool blocks, repeated calls, steering ...).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentRunResult {
    pub task: String,
    pub status: AgentStatus,
    pub final_response: String,
    pub steps: Vec<AgentStepRecord>,
    /// Workspace-relative paths created/modified through `write_file` / `edit_file`.
    pub files_changed: Vec<String>,
    pub temp_chat: bool,
    pub elapsed_ms: u128,
    /// True once heavy step payloads have been compacted by SQLite retention.
    #[serde(default)]
    pub inspector_pruned: bool,
    /// Aggregated upstream token usage across all steps when reported by the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<crate::domain::TokenUsage>,
    /// Optional detail explaining why the run stopped (e.g. stuck reason or idle duration).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_detail: Option<String>,
    /// Optional non-intrusive advisory hint for the user (e.g. Web built-in tool confusion).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_hint: Option<String>,
    /// Resumable conversation snapshot captured at run exit (in-memory only, not persisted to SQLite).
    #[serde(skip)]
    pub final_state: Option<AgentResumeState>,
}

/// Progress notifications emitted while an agent runs. Consumers (CLI renderer, job log,
/// NDJSON output) subscribe through [`EventSink`].
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Durable ownership links used when deleting this saved agent conversation.
    BrowserTurn {
        run_id: String,
    },
    BrowserSession {
        session_id: String,
    },
    BrowserStage {
        stage: String,
        detail: String,
    },
    RequestPayload {
        request: Value,
        prompt: String,
    },
    ModelInput {
        chars: usize,
    },
    ModelInfo {
        model: String,
    },
    StepUsage {
        input_tokens: u64,
        output_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cached_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
    },
    Started {
        task: String,
        workspace: String,
        max_steps: usize,
        temp_chat: bool,
    },
    StepStarted {
        step: usize,
    },
    /// Emitted when `synthesize_on_max_steps` begins its final tool-disabled synthesis turn.
    Synthesizing {
        step: usize,
    },
    /// Server-originated SSE keep-alive / comment frame proving the upstream connection is alive.
    StreamAlive,
    /// Incremental model output (only emitted by backends that stream).
    ModelChunk {
        step: usize,
        text: String,
    },
    /// Incremental plaintext thought delta emitted by ApiProviders (ephemeral, RAM-only).
    ThoughtDelta {
        step: usize,
        block_index: usize,
        text: String,
    },
    /// Provider emitted an opaque encrypted redacted_thinking block (ephemeral, RAM-only).
    ThoughtRedacted {
        step: usize,
        block_index: usize,
        bytes: usize,
    },
    ModelResponse {
        step: usize,
        text: String,
    },
    /// Thought blocks and timing captured for a completed model reply, emitted immediately before
    /// [`AgentEvent::ModelResponse`] so hosts can persist `Thought` ahead of step prose.
    StepThought {
        step: usize,
        thought: crate::domain::StepThought,
        timing: crate::domain::StepTiming,
    },
    /// Emitted once a step record (tool calls, observations, timing, and notes) is finalized.
    StepCompleted {
        record: AgentStepRecord,
    },
    ToolApprovalRequested {
        id: String,
        step: usize,
        calls: Vec<ToolCallRequest>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        call_indices: Vec<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    ToolApprovalResolved {
        id: String,
        step: usize,
        approved: bool,
    },
    ToolStarted {
        step: usize,
        index: usize,
        tool: String,
        args: Value,
    },
    /// Live incremental stdout/stderr chunk from a running tool (RAM-only, never persisted to SQLite).
    ToolOutputChunk {
        step: usize,
        index: usize,
        tool: String,
        stream: OutputStream,
        text: String,
    },
    ToolFinished {
        step: usize,
        index: usize,
        tool: String,
        ok: bool,
        output: String,
        elapsed_ms: u64,
    },
    /// A user message was injected into a running agent.
    Steered {
        message: String,
    },
    Retrying {
        step: usize,
        attempt: u32,
        error: String,
    },
    Warning {
        message: String,
    },
    Finished {
        result: AgentRunResult,
    },
    Failed {
        error: String,
    },
}

impl AgentEvent {
    /// High-frequency or large transient events delivered exclusively via the in-memory
    /// `SessionEventBus` ephemeral ringbuffer (0 SQLite INSERTs).
    pub fn is_ephemeral(&self) -> bool {
        matches!(
            self,
            Self::ToolOutputChunk { .. }
                | Self::ModelChunk { .. }
                | Self::ThoughtDelta { .. }
                | Self::ThoughtRedacted { .. }
                | Self::StreamAlive
                | Self::BrowserStage { .. }
                | Self::Synthesizing { .. }
                | Self::RequestPayload { .. }
                | Self::ModelInput { .. }
        )
    }
}

type SinkFn = dyn Fn(AgentEvent) + Send + Sync;

/// Thread-safe event callback. The default sink discards everything.
#[derive(Clone, Default)]
pub struct EventSink(Option<Arc<SinkFn>>);

impl EventSink {
    pub fn new(f: impl Fn(AgentEvent) + Send + Sync + 'static) -> Self {
        Self(Some(Arc::new(f)))
    }

    pub fn emit(&self, ev: AgentEvent) {
        if let Some(f) = &self.0 {
            f(ev);
        }
    }

    pub fn emit_with(&self, make_event: impl FnOnce() -> AgentEvent) {
        if let Some(f) = &self.0 {
            f(make_event());
        }
    }
}

impl std::fmt::Debug for EventSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "EventSink(active)"
        } else {
            "EventSink(none)"
        })
    }
}

/// Mailbox used to inject user messages into an agent that is already running.
#[derive(Debug, Clone, Default)]
pub struct SteerInbox(Arc<Mutex<VecDeque<Steering>>>);

#[derive(Debug, Clone)]
pub struct Steering {
    pub message: String,
    pub artifacts: Vec<String>,
}

impl SteerInbox {
    pub fn push(&self, msg: impl Into<String>) {
        self.push_with_artifacts(msg.into(), Vec::new());
    }

    pub fn push_with_artifacts(&self, message: String, artifacts: Vec<String>) {
        if let Ok(mut q) = self.0.lock() {
            q.push_back(Steering { message, artifacts });
        }
    }

    pub fn drain(&self) -> Vec<Steering> {
        self.0
            .lock()
            .map(|mut q| q.drain(..).collect())
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.0.lock().map(|q| q.is_empty()).unwrap_or(true)
    }
}

/// Everything a supervisor needs to observe and steer one agent run.
#[derive(Debug, Clone, Default)]
pub struct RunControl {
    pub cancel: CancelToken,
    /// Optional per-step cancel token separate from hard `cancel`, allowing an idle watchdog
    /// to interrupt a hung model turn while still permitting grace synthesis afterward.
    pub step_cancel: Option<CancelToken>,
    /// Flag set by the idle watchdog before cancelling `step_cancel`.
    pub idle_triggered: Option<Arc<std::sync::atomic::AtomicBool>>,
    pub inbox: SteerInbox,
    pub approvals: ToolApprovalGate,
    pub events: EventSink,
}

impl RunControl {
    pub fn with_events(events: EventSink) -> Self {
        Self {
            events,
            ..Self::default()
        }
    }

    pub fn effective_step_cancel(&self) -> CancelToken {
        self.step_cancel
            .clone()
            .unwrap_or_else(|| self.cancel.clone())
    }

    pub fn is_idle_triggered(&self) -> bool {
        self.idle_triggered
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
    }
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub environment: Option<std::collections::BTreeMap<String, String>>,
    pub workspace_root: std::path::PathBuf,
    pub max_steps: usize,
    pub temp_chat: bool,
    pub shell_timeout: Duration,
    /// Upper bound of tool calls executed from a single model reply (the rest is reported back).
    pub max_tool_calls_per_step: usize,
    /// Extra attempts for a failed model step (CDP hiccups, tab crashes, timeouts).
    pub step_retries: u32,
    /// Prompt budget (chars) for stateless temp-chat transcript replay only.
    /// Persistent sessions send deltas and never roll over based on this budget.
    pub context_budget_chars: usize,
    /// Optional override directory for `system.md` / `tools.toml` / `tools/*.md` / `subagent.md`.
    /// When `None`, reads `<VOLVOXCODE_HOME>/prompts` (`~/.volvoxcode/prompts`) at run start.
    pub prompts_dir: Option<std::path::PathBuf>,
    /// Whether to inject global and workspace `AGENTS.md` instruction files into the initial prompt.
    pub load_instructions: bool,
    /// Additional declarative instructions (e.g. `AgentProfile.system_instructions`,
    /// `Workspace.instructions`) appended alongside `AGENTS.md`.
    pub extra_instructions: Vec<(String, String)>,
    /// Bounded prior conversation messages loaded from durable `timeline_items`
    /// for multi-turn continuity across runs.
    pub prior_history: Vec<crate::domain::Message>,
    /// Skip prepending the non-native system prompt (`Workspace`, `Rules`, `[TOOLS]`)
    /// when the live remote session has already been seeded with the same prompt digest.
    pub omit_system_prompt: bool,
    /// Single live policy view driving approval evaluation, `WorkspaceJail`, OS sandbox, and network checks.
    pub policy: LivePolicy,
    /// Daemon home directory (`<VOLVOXCODE_HOME>`) masked from agent reads except carve-outs.
    pub volvoxcode_home: Option<std::path::PathBuf>,
    /// Per-session writable temp directory (`<VOLVOXCODE_HOME>/tmp/<session_id>`).
    pub session_tmp_dir: Option<std::path::PathBuf>,
    /// Optional host network proxy UDS path (Linux `bwrap` relay) when `shell_mode` allows proxied access.
    pub proxy_uds_path: Option<std::path::PathBuf>,
    /// Optional host network proxy loopback TCP port (macOS Seatbelt / Windows).
    pub proxy_tcp_port: Option<u16>,
    /// Lazy-startable proxy handle for runs that switch to `Allowlist`/`AllowPublic` mid-turn.
    pub live_proxy: Option<super::sandbox::LiveNetworkProxy>,
    /// Optional workspace-relative path prefixes restricting where file-editing tools may write
    /// (enforced by `WorkspaceJail` for scoped `edit` subagents).
    pub write_scope: Option<Vec<std::path::PathBuf>>,
    /// When `true` (used by subagents), hitting `max_steps`, `stuck`, or `idle_timeout` triggers
    /// one final tool-disabled synthesis turn so collected findings are compressed and returned.
    pub synthesize_on_stop: bool,
    /// Maximum duration allowed for the grace synthesis turn (zero disables grace synthesis).
    pub grace_timeout: Duration,
    /// Optional limit on identical consecutive tool-call batches before stopping with `Stuck`.
    /// `None` or `Some(0)` disables repeat stuck termination.
    pub stuck_repeat_limit: Option<u32>,
    /// Optional limit on consecutive all-failing tool steps before stopping with `Stuck`.
    /// `None` or `Some(0)` disables consecutive-error stuck termination.
    pub stuck_error_limit: Option<u32>,
    /// Optional saved conversation state injected by `resume_agent` to continue a prior worker.
    pub initial_state: Option<AgentResumeState>,
    /// Optional per-turn idle/first-byte timeout hint forwarded to the backend (`Some(0)` = unlimited).
    pub turn_idle_timeout_secs: Option<u64>,
    /// Whether the backing provider uses a web/browser session (e.g. `gemini-web`) that requires
    /// explicit anti-hallucination and JSON `tool_calls` reminders.
    pub is_web_provider: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            environment: None,
            workspace_root: std::env::current_dir()
                .unwrap_or_else(|_| std::path::PathBuf::from(".")),
            max_steps: DEFAULT_MAX_AGENT_STEPS,
            temp_chat: false,
            shell_timeout: Duration::from_secs(DEFAULT_SHELL_TIMEOUT_SECS),
            max_tool_calls_per_step: 8,
            step_retries: 2,
            context_budget_chars: 60_000,
            prompts_dir: None,
            load_instructions: true,
            extra_instructions: Vec::new(),
            prior_history: Vec::new(),
            omit_system_prompt: false,
            policy: LivePolicy::new(super::sandbox::ExecutionPolicy::default_coding()),
            volvoxcode_home: None,
            session_tmp_dir: None,
            proxy_uds_path: None,
            proxy_tcp_port: None,
            live_proxy: None,
            write_scope: None,
            synthesize_on_stop: false,
            grace_timeout: Duration::from_secs(90),
            stuck_repeat_limit: None,
            stuck_error_limit: None,
            initial_state: None,
            turn_idle_timeout_secs: None,
            is_web_provider: false,
        }
    }
}

/// Format an elapsed duration concisely (`18ms`, `1.2s`).
pub fn format_elapsed_short(elapsed_ms: u64) -> String {
    if elapsed_ms < 1000 {
        format!("{elapsed_ms}ms")
    } else {
        format!("{:.1}s", elapsed_ms as f64 / 1000.0)
    }
}

fn format_bytes_short(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn extract_shell_exit_code(output: &str) -> Option<i32> {
    let first_line = output.lines().next()?;
    let rest = first_line.strip_prefix("exit_code:")?;
    rest.split_whitespace().next()?.parse::<i32>().ok()
}

/// Deterministic, zero-LLM-token 1-line summary of a tool execution result.
pub fn summarize_tool_result(
    tool: &str,
    args: &Value,
    ok: bool,
    output: &str,
    elapsed_ms: u64,
) -> String {
    if !ok {
        if matches!(tool, "run_shell" | "start_process") {
            if let Some(code) = extract_shell_exit_code(output) {
                return format!("exit {code} · {}", format_elapsed_short(elapsed_ms));
            }
        }
        let first = output
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("failed");
        let cleaned = first
            .strip_prefix("error:")
            .or_else(|| first.strip_prefix("Error:"))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(first);
        let mut chars = cleaned.chars();
        let taken: String = chars.by_ref().take(64).collect();
        return if chars.next().is_some() {
            format!("{taken}…")
        } else {
            taken
        };
    }

    match tool {
        "read_file" => {
            if let Some(first) = output.lines().next() {
                if first.contains("is empty (0 lines)") {
                    return "0 lines".to_owned();
                }
                if let Some(rest) = first.split("(lines ").nth(1) {
                    if let Some((range, tail)) = rest.split_once(" of ") {
                        let total = tail.split(')').next().unwrap_or("").trim();
                        let bounds = range.split_once("..=").or_else(|| range.split_once('-'));
                        if let Some((a, b)) = bounds {
                            if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>()) {
                                let shown = end.saturating_sub(start).saturating_add(1);
                                if !total.is_empty() {
                                    return format!("{shown} lines (of {total})");
                                }
                                return format!("{shown} lines");
                            }
                        }
                    }
                }
            }
            let lines = output.lines().count();
            format!("{lines} lines")
        }
        "grep_search" => {
            let trimmed = output.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("no matches")
                || trimmed.lines().any(|l| l.starts_with("No matches"))
            {
                return "no matches".to_owned();
            }
            for line in trimmed.lines().take(3) {
                let l = line.trim();
                if let Some(rest) = l.strip_prefix("Found ") {
                    if let Some((m_str, after)) = rest.split_once(" match(es) in ") {
                        if let Some((f_str, _)) = after.split_once(" file(s)") {
                            if let (Ok(m), Ok(f)) = (m_str.parse::<usize>(), f_str.parse::<usize>())
                            {
                                return if f <= 1 {
                                    format!("{m} {}", if m == 1 { "match" } else { "matches" })
                                } else {
                                    format!("{m} matches in {f} files")
                                };
                            }
                        }
                    } else if let Some((f_str, _)) = rest.split_once(" file(s)") {
                        if let Ok(f) = f_str.parse::<usize>() {
                            return format!("{f} {}", if f == 1 { "file" } else { "files" });
                        }
                    }
                }
            }
            let mut matches = 0usize;
            let mut files = std::collections::BTreeSet::new();
            for line in trimmed.lines() {
                let l = line.trim();
                if l.is_empty() || l.starts_with("... [") || l.starts_with('[') {
                    continue;
                }
                if let Some((head, _)) = l.split_once(':') {
                    if !head.is_empty() && !head.chars().all(|c| c.is_ascii_digit()) {
                        matches += 1;
                        files.insert(head);
                    }
                }
            }
            if matches == 0 {
                let count = trimmed.lines().count();
                format!("{count} lines")
            } else if files.len() <= 1 {
                format!(
                    "{matches} {}",
                    if matches == 1 { "match" } else { "matches" }
                )
            } else {
                format!("{matches} matches in {} files", files.len())
            }
        }
        "find_references" => {
            let trimmed = output.trim();
            if trimmed.is_empty()
                || trimmed.starts_with("No references")
                || trimmed.starts_with("No matches")
            {
                return "no matches".to_owned();
            }
            if let Some(first) = trimmed.lines().next() {
                if let Some(rest) = first.strip_prefix("Found ") {
                    if let Some((m_str, after)) = rest.split_once(" reference(s)") {
                        if let Ok(m) = m_str.parse::<usize>() {
                            if let Some((_, tail)) = after.rsplit_once(" in ") {
                                if let Some((f_str, _)) = tail.split_once(" file(s)") {
                                    if let Ok(f) = f_str.parse::<usize>() {
                                        return if f <= 1 {
                                            format!(
                                                "{m} {}",
                                                if m == 1 { "match" } else { "matches" }
                                            )
                                        } else {
                                            format!("{m} matches in {f} files")
                                        };
                                    }
                                }
                            }
                            return format!("{m} {}", if m == 1 { "match" } else { "matches" });
                        }
                    }
                }
            }
            let count = trimmed.lines().count();
            format!("{count} lines")
        }
        "find_files" => {
            let trimmed = output.trim();
            if trimmed.is_empty() || trimmed.starts_with("No files matched") {
                return "0 files".to_owned();
            }
            if let Some(first) = trimmed.lines().next() {
                if let Some(rest) = first.strip_prefix("Found ") {
                    if let Some((n_str, _)) = rest.split_once(" file(s)") {
                        if let Ok(n) = n_str.parse::<usize>() {
                            return format!("{n} {}", if n == 1 { "file" } else { "files" });
                        }
                    }
                }
            }
            let count = trimmed
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("... [") && !l.starts_with('['))
                .count();
            format!("{count} {}", if count == 1 { "file" } else { "files" })
        }
        "find_symbol" => {
            let trimmed = output.trim();
            if trimmed.is_empty() || trimmed.starts_with("No definitions") {
                return "0 symbols".to_owned();
            }
            for line in trimmed.lines().take(3) {
                if let Some(rest) = line.trim().strip_prefix("Found ") {
                    if let Some((n_str, _)) = rest.split_once(" definition(s)") {
                        if let Ok(n) = n_str.parse::<usize>() {
                            return format!("{n} {}", if n == 1 { "symbol" } else { "symbols" });
                        }
                    }
                }
            }
            let count = trimmed
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with("... [") && !l.starts_with('['))
                .count();
            format!("{count} {}", if count == 1 { "symbol" } else { "symbols" })
        }
        "code_outline" => {
            let trimmed = output.trim();
            if trimmed.is_empty() || trimmed.starts_with("No supported source files") {
                return "0 symbols".to_owned();
            }
            if let Some(first) = trimmed.lines().next() {
                if let Some((before_def, _)) = first.rsplit_once(" definition") {
                    if let Some(n_str) = before_def.split([',', ' ', '(']).next_back() {
                        if let Ok(n) = n_str.parse::<usize>() {
                            return format!("{n} {}", if n == 1 { "symbol" } else { "symbols" });
                        }
                    }
                }
            }
            let count = trimmed
                .lines()
                .map(str::trim)
                .filter(|l| {
                    !l.is_empty()
                        && !l.starts_with("... [")
                        && !l.starts_with('[')
                        && !(l.ends_with(" lines)") && l.contains(" ("))
                })
                .count();
            format!("{count} {}", if count == 1 { "symbol" } else { "symbols" })
        }
        "edit_file" => {
            let old_s = args
                .get("old_text")
                .or_else(|| args.get("old_string"))
                .and_then(Value::as_str);
            let new_s = args
                .get("new_text")
                .or_else(|| args.get("new_string"))
                .and_then(Value::as_str);
            match (old_s, new_s) {
                (Some(o), Some(n)) => {
                    let old_n = if o.is_empty() { 0 } else { o.lines().count() };
                    let new_n = if n.is_empty() { 0 } else { n.lines().count() };
                    format!("-{old_n} +{new_n} lines")
                }
                _ => "edited".to_owned(),
            }
        }
        "write_file" => {
            if let Some(content) = args.get("content").and_then(Value::as_str) {
                let n = if content.is_empty() {
                    0
                } else {
                    content.lines().count()
                };
                format!("{n} lines")
            } else {
                "written".to_owned()
            }
        }
        "run_shell" | "start_process" => {
            if let Some(code) = extract_shell_exit_code(output) {
                format!("exit {code} · {}", format_elapsed_short(elapsed_ms))
            } else {
                format!("ok · {}", format_elapsed_short(elapsed_ms))
            }
        }
        "spawn_agent" => {
            let mode = args
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("subagent");
            format!("{mode} · {}", format_elapsed_short(elapsed_ms))
        }
        "resume_agent" => {
            let agent_id = args
                .get("agent_id")
                .and_then(Value::as_str)
                .unwrap_or("subagent");
            format!("resume {agent_id} · {}", format_elapsed_short(elapsed_ms))
        }
        _ => format!("ok · {}", format_bytes_short(output.len())),
    }
}

/// Deterministic 1-line summary for a completed `spawn_agent` using its `SubagentTrace`.
pub fn summarize_subagent_trace(trace: &SubagentTrace, elapsed_ms: u64) -> String {
    let mut tool_count = 0usize;
    let mut err_count = 0usize;
    for step in &trace.steps {
        let n = step.tool_calls.len().max(step.observations.len());
        for idx in 0..n {
            let tc = step.tool_calls.get(idx).filter(|c| !c.tool.is_empty());
            let obs = step.observations.get(idx).filter(|o| !o.tool.is_empty());
            match (tc, obs) {
                (_, Some(obs)) => {
                    tool_count += 1;
                    if !obs.ok {
                        err_count += 1;
                    }
                }
                (Some(_), None) => {
                    tool_count += 1;
                    err_count += 1;
                }
                (None, None) => {}
            }
        }
    }
    let mut parts = vec![
        trace.mode.clone(),
        format!(
            "{tool_count} {}",
            if tool_count == 1 { "tool" } else { "tools" }
        ),
    ];
    if err_count > 0 {
        parts.push(format!("{err_count} err"));
    } else if !trace.files_changed.is_empty() {
        let f = trace.files_changed.len();
        parts.push(format!("{f} {}", if f == 1 { "file" } else { "files" }));
    }
    parts.push(format_elapsed_short(elapsed_ms));
    parts.join(" · ")
}
