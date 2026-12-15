//! `CoreSubagentRunner`: implements [`crate::tools::SubagentRunner`] using `VolvoxCore`
//! services (attenuated `ExecutionPolicy`, one-shot child session lifecycle, live progress
//! publishing on `SessionEventBus` bound 1:1 to `parent_call_id`, Grace Synthesis Turn,
//! workspace shell-mutation detection, and `InteractionGate` approval bridging).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;

use crate::agent::{
    events::{summarize_tool_result, AgentResumeState, SubagentTrace},
    AgentConfig, AgentEvent, AgentStatus, AgentStepRecord, CancelToken, CodingAgent, EventSink,
    OutputStream, RunControl, SharedApprovalPolicy, ToolApprovalGate, ToolApprovalPolicy,
    ToolCallRequest, ToolOutput,
};
use crate::core::event_bus::SessionEventBus;
use crate::core::interaction_gate::InteractionGate;
use crate::core::model::PACK_SHELL;
use crate::core::orchestrator::{
    spawn_approval_bridge, BackendFactory, BoxedBackend, ProviderSessionLifecycle, RunBackendSpec,
    RuntimeToolBridges,
};
use crate::domain::{id, now_ms, StepThought, ThoughtBlock, TokenUsage};
use crate::rpc::{codec, pb};
use crate::store::{ResolvedSubagentLimits, Store, SubagentConfig};
use crate::tools::{
    assemble_for_policy, BuiltinRuntime, ResumeSubagentRequest, SavedSubagentMeta, SubagentMode,
    SubagentOutcome, SubagentRequest, SubagentRunner, ToolError,
};

/// Max persisted output size per child tool execution (24 KiB).
pub const SUBAGENT_CHILD_OUTPUT_MAX_BYTES: usize = 24 * 1024;
/// Max total persisted payload size for a single `SubagentTrace` (256 KiB).
pub const SUBAGENT_TRACE_MAX_BYTES: usize = 256 * 1024;
/// Max saved subagents retained in memory per parent session (LRU evicted).
pub const MAX_SAVED_SUBAGENTS_PER_SESSION: usize = 16;

// =============================================================================
// Activity Watchdog (Idle timeout + pause during approvals & local tool exec)
// =============================================================================

#[derive(Debug)]
pub(crate) struct ActivityWatchdog {
    started: Instant,
    last_activity_ms: AtomicU64,
    paused_approvals: AtomicU32,
    in_tool_exec: AtomicU32,
    last_dom_stage: Mutex<Option<String>>,
}

impl ActivityWatchdog {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
            paused_approvals: AtomicU32::new(0),
            in_tool_exec: AtomicU32::new(0),
            last_dom_stage: Mutex::new(None),
        })
    }

    pub(crate) fn touch(&self) {
        let elapsed = self.started.elapsed().as_millis() as u64;
        self.last_activity_ms.store(elapsed, Ordering::SeqCst);
    }

    pub(crate) fn pause_approval(&self) {
        self.paused_approvals.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn resume_approval(&self) {
        let _ = self
            .paused_approvals
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            });
        if !self.is_paused() {
            self.touch();
        }
    }

    pub(crate) fn enter_tool_exec(&self) {
        self.in_tool_exec.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn exit_tool_exec(&self) {
        let _ = self
            .in_tool_exec
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(v.saturating_sub(1))
            });
        if !self.is_paused() {
            self.touch();
        }
    }

    /// Resets the tracked Web DOM stage at the start of a new agent step so repeated
    /// stages across consecutive steps (e.g. `"thinking"` in step 1 and step 2) still count.
    pub(crate) fn reset_dom_stage(&self) {
        if let Ok(mut prev) = self.last_dom_stage.lock() {
            *prev = None;
        }
    }

    /// Handles `BrowserStage` events: ignores local `"prefill"` heartbeats, refreshes on
    /// active `"generating"` progress, and resets on genuine Web DOM stage transitions.
    pub(crate) fn on_browser_stage(&self, stage: &str) {
        if stage == "prefill" {
            return;
        }
        if stage == "generating" {
            if let Ok(mut prev) = self.last_dom_stage.lock() {
                *prev = Some(stage.to_owned());
            }
            self.touch();
            return;
        }
        if matches!(
            stage,
            "thinking" | "responding" | "uploading" | "submitting" | "waiting_stream"
        ) {
            if let Ok(mut prev) = self.last_dom_stage.lock() {
                if prev.as_deref() != Some(stage) {
                    *prev = Some(stage.to_owned());
                    self.touch();
                }
            }
        }
    }

    pub(crate) fn is_paused(&self) -> bool {
        self.paused_approvals.load(Ordering::SeqCst) > 0
            || self.in_tool_exec.load(Ordering::SeqCst) > 0
    }

    pub(crate) fn is_idle(&self, idle_timeout_ms: u64) -> bool {
        if self.is_paused() {
            return false;
        }
        let now_ms = self.started.elapsed().as_millis() as u64;
        let last_ms = self.last_activity_ms.load(Ordering::SeqCst);
        now_ms.saturating_sub(last_ms) >= idle_timeout_ms
    }
}

// =============================================================================
// Session-scoped SubagentRegistry (for `resume_agent`)
// =============================================================================

#[derive(Debug, Clone)]
pub struct SavedSubagent {
    pub subagent_id: String,
    pub parent_session_id: String,
    pub mode: SubagentMode,
    pub label: String,
    pub scope: Option<Vec<PathBuf>>,
    pub model_selection: pb::ModelSelection,
    pub resume_state: AgentResumeState,
    pub total_steps: u32,
    pub last_used: Instant,
    pub retention_secs: u64,
    pub in_flight: bool,
}

impl SavedSubagent {
    fn is_expired(&self) -> bool {
        !self.in_flight
            && self.retention_secs > 0
            && self.last_used.elapsed() >= Duration::from_secs(self.retention_secs)
    }
}

#[derive(Debug, Default)]
pub struct SubagentRegistry {
    sessions: Mutex<HashMap<String, HashMap<String, SavedSubagent>>>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    fn gc_locked(map: &mut HashMap<String, SavedSubagent>, retention_secs: u64) {
        if retention_secs > 0 {
            let ttl = Duration::from_secs(retention_secs);
            map.retain(|_, entry| entry.in_flight || entry.last_used.elapsed() < ttl);
        }
        while map.len() > MAX_SAVED_SUBAGENTS_PER_SESSION {
            let oldest_id = map
                .iter()
                .filter(|(_, e)| !e.in_flight)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone());
            match oldest_id {
                Some(k) => {
                    map.remove(&k);
                }
                None => break,
            }
        }
    }

    pub fn save(&self, mut entry: SavedSubagent, retention_secs: u64) {
        entry.in_flight = false;
        entry.last_used = Instant::now();
        entry.retention_secs = retention_secs;
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let map = sessions.entry(entry.parent_session_id.clone()).or_default();
        map.insert(entry.subagent_id.clone(), entry);
        Self::gc_locked(map, retention_secs);
    }

    pub fn acquire_for_resume(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
        retention_secs: u64,
    ) -> Result<SavedSubagent, ToolError> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(map) = sessions.get_mut(parent_session_id) else {
            return Err(ToolError::invalid(format!(
                "subagent '{subagent_id}' not found in this session"
            )));
        };
        Self::gc_locked(map, retention_secs);
        let Some(entry) = map.get_mut(subagent_id) else {
            return Err(ToolError::invalid(format!(
                "subagent '{subagent_id}' not found or expired in this session"
            )));
        };
        if entry.in_flight {
            return Err(ToolError::invalid(format!(
                "subagent '{subagent_id}' is already running; wait for it to finish before resuming"
            )));
        }
        entry.in_flight = true;
        Ok(entry.clone())
    }

    pub fn release_after_resume(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
        updated: Option<SavedSubagent>,
        retention_secs: u64,
    ) {
        let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let map = sessions.entry(parent_session_id.to_owned()).or_default();
        if let Some(mut upd) = updated {
            upd.in_flight = false;
            upd.last_used = Instant::now();
            upd.retention_secs = retention_secs;
            map.insert(subagent_id.to_owned(), upd);
        } else if let Some(existing) = map.get_mut(subagent_id) {
            existing.in_flight = false;
            existing.last_used = Instant::now();
            existing.retention_secs = retention_secs;
        }
        Self::gc_locked(map, retention_secs);
    }

    pub fn inspect(&self, parent_session_id: &str, subagent_id: &str) -> Option<SavedSubagentMeta> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = sessions.get(parent_session_id)?.get(subagent_id)?;
        if entry.is_expired() {
            return None;
        }
        Some(SavedSubagentMeta {
            mode: entry.mode,
            label: entry.label.clone(),
            scope: entry.scope.clone(),
        })
    }

    pub fn mode_for(&self, parent_session_id: &str, subagent_id: &str) -> Option<SubagentMode> {
        let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let entry = sessions.get(parent_session_id)?.get(subagent_id)?;
        if entry.is_expired() {
            return None;
        }
        Some(entry.mode)
    }

    pub fn remove_session(&self, parent_session_id: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(parent_session_id);
        }
    }

    #[cfg(test)]
    pub(crate) fn len_for_session(&self, parent_session_id: &str) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(parent_session_id)
            .map_or(0, HashMap::len)
    }

    #[cfg(test)]
    pub(crate) fn set_last_used_for_test(
        &self,
        parent_session_id: &str,
        subagent_id: &str,
        when: Instant,
    ) {
        if let Ok(mut sessions) = self.sessions.lock() {
            if let Some(entry) = sessions
                .get_mut(parent_session_id)
                .and_then(|m| m.get_mut(subagent_id))
            {
                entry.last_used = when;
            }
        }
    }
}

struct ResumeLeaseGuard {
    registry: Arc<SubagentRegistry>,
    parent_session_id: String,
    subagent_id: String,
    retention_secs: u64,
    completed: bool,
}

impl ResumeLeaseGuard {
    fn complete(mut self, updated: SavedSubagent) {
        self.completed = true;
        self.registry.release_after_resume(
            &self.parent_session_id,
            &self.subagent_id,
            Some(updated),
            self.retention_secs,
        );
    }
}

impl Drop for ResumeLeaseGuard {
    fn drop(&mut self) {
        if !self.completed {
            self.registry.release_after_resume(
                &self.parent_session_id,
                &self.subagent_id,
                None,
                self.retention_secs,
            );
        }
    }
}

pub struct CoreSubagentRunner {
    pub store: Store,
    pub gate: Arc<InteractionGate>,
    pub session_bus: Arc<SessionEventBus>,
    pub backend_factory: BackendFactory,
    pub bridges: Option<Arc<RuntimeToolBridges>>,
    pub runtime: tokio::runtime::Handle,
    pub workspace: pb::Workspace,
    pub session: pb::Session,
    pub profile: pb::AgentProfile,
    pub parent_model: Option<pb::ModelSelection>,
    pub parent_policy: crate::agent::sandbox::SharedExecutionPolicy,
    pub workspace_root: PathBuf,
    pub volvoxcode_home: Option<PathBuf>,
    pub session_tmp_dir: Option<PathBuf>,
    pub proxy_uds_path: Option<PathBuf>,
    pub proxy_tcp_port: Option<u16>,
    pub live_proxy: Option<crate::agent::sandbox::LiveNetworkProxy>,
    pub environment: Option<BTreeMap<String, String>>,
    pub run_id: String,
    pub subagent_registry: Arc<SubagentRegistry>,
}

/// Resolves the target [`pb::ModelSelection`] for a subagent invocation.
///
/// Pure 2-tier resolution (zero LLM argument overrides):
/// 1. User-configured per-mode route (`settings.json` -> `subagent.modes[req.mode]`)
/// 2. Parent session model (`parent_model`)
///
/// Cross-provider model isolation: when the route's `account_id` differs from the parent
/// account and `model` or `thinking` is omitted in the route, the parent's `model`/`thinking`
/// is NEVER inherited. Instead, it falls back to `store.account_model_selection(account_id)`
/// and then `None` (provider default).
pub(crate) fn resolve_subagent_model(
    store: &Store,
    parent_model: Option<&pb::ModelSelection>,
    config: &SubagentConfig,
    mode: SubagentMode,
) -> pb::ModelSelection {
    let parent = parent_model.cloned().unwrap_or(pb::ModelSelection {
        account_id: String::new(),
        model: None,
        thinking: None,
    });
    let parent_account = parent.account_id.trim().to_owned();
    let Some(route) = config.mode_config(mode).filter(|c| c.has_route()) else {
        return pb::ModelSelection {
            account_id: parent_account,
            model: parent.model,
            thinking: parent.thinking,
        };
    };

    let account_id = route.account_id.clone().unwrap_or_default();
    let switched_account = !account_id.is_empty() && account_id != parent_account;
    let (base_model, base_thinking) = if switched_account {
        store.account_model_selection(&account_id)
    } else {
        (parent.model, parent.thinking)
    };
    let model_changed = route.model.is_some() && route.model != base_model;
    let model = route.model.clone().or(base_model);
    let thinking = if route.thinking.is_some() {
        route.thinking.clone()
    } else if model_changed {
        None
    } else {
        base_thinking
    };

    pb::ModelSelection {
        account_id,
        model,
        thinking,
    }
}

fn format_resolved_model(sel: &pb::ModelSelection) -> String {
    let target = if sel.account_id.is_empty() {
        match sel.model.as_deref() {
            Some(m) if !m.is_empty() => format!("default/{m}"),
            _ => "inherit".to_owned(),
        }
    } else {
        match sel.model.as_deref() {
            Some(m) if !m.is_empty() => format!("{}/{m}", sel.account_id),
            _ => sel.account_id.clone(),
        }
    };
    match sel.thinking.as_deref() {
        Some(t) if !t.is_empty() => format!("{target} ({t})"),
        _ => target,
    }
}

/// UTF-8 safe head (60%) + tail (40%) byte-bounded truncation for child tool outputs.
/// Strictly guarantees `result.len() <= max_bytes` whenever `s.len() > max_bytes`.
pub(crate) fn cap_subagent_output(s: &str, max_bytes: usize) -> (String, bool) {
    if s.len() <= max_bytes {
        return (s.to_owned(), false);
    }
    if max_bytes < 64 {
        let mut end = max_bytes.min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return (s[..end].to_owned(), true);
    }
    const MARKER_RESERVE: usize = 44;
    let content_budget = max_bytes.saturating_sub(MARKER_RESERVE);
    let head_budget = content_budget * 6 / 10;
    let tail_budget = content_budget.saturating_sub(head_budget);
    let mut head_end = head_budget.min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(tail_budget);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start <= head_end {
        let mut end = max_bytes.min(s.len());
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return (s[..end].to_owned(), true);
    }
    let omitted = tail_start.saturating_sub(head_end);
    (
        format!(
            "{}\n... [truncated {omitted} bytes] ...\n{}",
            &s[..head_end],
            &s[tail_start..]
        ),
        true,
    )
}

fn is_readonly_shrinkable_tool(tool: &str) -> bool {
    matches!(
        tool,
        "read_file"
            | "grep_search"
            | "find_files"
            | "code_outline"
            | "find_symbol"
            | "find_references"
            | "web_fetch"
            | "browser_fetch"
            | "query_knowledge"
    )
}

/// Converts a domain [`SubagentTrace`] into a bounded [`pb::SubagentTrace`] for SQLite persistence.
/// Enforces 24 KiB per child tool output and 256 KiB total trace payload.
pub(crate) fn build_pb_subagent_trace(
    trace: &SubagentTrace,
    parent_call_id: &str,
    temp_chat: bool,
) -> pb::SubagentTrace {
    let mut children = Vec::new();
    let mut thoughts = Vec::new();

    for step in &trace.steps {
        if let Some(thought) = &step.thought {
            let mut pb_thought = codec::step_thought_to(thought.clone());
            if temp_chat {
                pb_thought.status = pb::ThoughtStatus::TempStatsOnly as i32;
                pb_thought.blocks.clear();
            }
            thoughts.push(pb::ThoughtItem {
                step: step.step as u32,
                thought: Some(pb_thought),
                timing: Some(pb::StepTiming {
                    thinking_ms: step.timing.thinking_ms,
                    answer_ms: step.timing.answer_ms,
                    tools_ms: step.timing.tools_ms,
                }),
            });
        }
        let tool_count = step.tool_calls.len().max(step.observations.len());
        for idx in 0..tool_count {
            let tc = step.tool_calls.get(idx).filter(|c| !c.tool.is_empty());
            let obs = step.observations.get(idx).filter(|o| !o.tool.is_empty());
            let canonical_id = if parent_call_id.is_empty() {
                format!("s{}_c{idx}", step.step)
            } else {
                format!("{parent_call_id}/s{}_c{idx}", step.step)
            };
            let (tool_name, args_val, ok, raw_output, elapsed_ms, cancelled) = match (tc, obs) {
                (tc, Some(obs)) => (
                    obs.tool.clone(),
                    tc.map(|c| c.args.clone())
                        .unwrap_or_else(|| Value::Object(Default::default())),
                    obs.ok,
                    obs.output.clone(),
                    obs.elapsed_ms,
                    false,
                ),
                (Some(tc), None) => (
                    tc.tool.clone(),
                    tc.args.clone(),
                    false,
                    String::new(),
                    0,
                    true,
                ),
                (None, None) => continue,
            };
            let summary = if cancelled {
                "cancelled".to_owned()
            } else {
                summarize_tool_result(&tool_name, &args_val, ok, &raw_output, elapsed_ms)
            };
            let (capped_output, _) =
                cap_subagent_output(&raw_output, SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
            children.push(pb::ToolExecutionItem {
                step: step.step as u32,
                call_id: canonical_id,
                tool_name,
                args_json: args_val.to_string(),
                ok,
                output: capped_output,
                artifacts: Vec::new(),
                elapsed_ms,
                pruned: false,
                cancelled,
                call_index: idx as u32,
                subagent: None,
                summary: Some(summary),
            });
        }
    }

    // Enforce 256 KiB total trace cap: shrink oldest read-only child outputs first,
    // preserving errors, edits, shell results, and all child metadata/summaries.
    let total_payload_bytes = |cs: &[pb::ToolExecutionItem], ts: &[pb::ThoughtItem]| -> usize {
        let c_bytes: usize = cs.iter().map(|c| c.output.len() + c.args_json.len()).sum();
        let t_bytes: usize = ts
            .iter()
            .filter_map(|t| t.thought.as_ref())
            .flat_map(|th| th.blocks.iter())
            .map(|b| match b.kind.as_ref() {
                Some(pb::thought_block::Kind::Plain(p)) => p.text.len(),
                Some(pb::thought_block::Kind::Redacted(r)) => r.data.len(),
                None => 0,
            })
            .sum();
        c_bytes + t_bytes
    };

    let mut total_bytes = total_payload_bytes(&children, &thoughts);
    if total_bytes > SUBAGENT_TRACE_MAX_BYTES {
        for child in &mut children {
            if total_bytes <= SUBAGENT_TRACE_MAX_BYTES {
                break;
            }
            if child.ok && is_readonly_shrinkable_tool(&child.tool_name) && child.output.len() > 256
            {
                total_bytes = total_bytes.saturating_sub(child.output.len());
                child.output.clear();
                child.pruned = true;
            }
        }
    }
    if total_bytes > SUBAGENT_TRACE_MAX_BYTES {
        for child in &mut children {
            if total_bytes <= SUBAGENT_TRACE_MAX_BYTES {
                break;
            }
            if child.output.len() > 2048 {
                let old_len = child.output.len();
                let (shrunk, _) = cap_subagent_output(&child.output, 2048);
                total_bytes = total_bytes.saturating_sub(old_len.saturating_sub(shrunk.len()));
                child.output = shrunk;
            }
        }
    }
    if total_bytes > SUBAGENT_TRACE_MAX_BYTES {
        for thought_item in &mut thoughts {
            if total_bytes <= SUBAGENT_TRACE_MAX_BYTES {
                break;
            }
            if let Some(th) = thought_item.thought.as_mut() {
                let th_bytes: usize = th
                    .blocks
                    .iter()
                    .map(|b| match b.kind.as_ref() {
                        Some(pb::thought_block::Kind::Plain(p)) => p.text.len(),
                        Some(pb::thought_block::Kind::Redacted(r)) => r.data.len(),
                        None => 0,
                    })
                    .sum();
                if th_bytes > 0 {
                    th.blocks.clear();
                    th.status = pb::ThoughtStatus::Pruned as i32;
                    total_bytes = total_bytes.saturating_sub(th_bytes);
                }
            }
        }
    }

    pb::SubagentTrace {
        subagent_id: trace.subagent_id.clone(),
        mode: trace.mode.clone(),
        label: trace.label.clone(),
        resolved_model: trace.resolved_model.clone(),
        fallback_reason: trace.fallback_reason.clone(),
        steps_used: trace.steps_used,
        max_steps: trace.max_steps,
        final_status: trace.final_status.clone(),
        usage: trace.usage.as_ref().map(|u| pb::TokenUsage {
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cached_tokens: u.cached_tokens,
            reasoning_tokens: u.reasoning_tokens,
        }),
        files_changed: trace.files_changed.clone(),
        children,
        thoughts,
    }
}

/// Captures incremental child activity from `AgentEvent` so partial traces are preserved
/// even when a subagent fails or is cancelled mid-run.
#[derive(Default)]
struct SubagentTraceRecorder {
    current_step: usize,
    steps: BTreeMap<usize, AgentStepRecord>,
    thought_buffers: BTreeMap<(usize, usize), String>,
    thought_redacted: BTreeMap<(usize, usize), usize>,
    started_args: HashMap<(usize, usize), Value>,
    usage: TokenUsage,
    has_usage: bool,
}

impl SubagentTraceRecorder {
    fn record_step_started(&mut self, step: usize) {
        self.current_step = step;
        self.steps.entry(step).or_insert_with(|| AgentStepRecord {
            step,
            ..AgentStepRecord::default()
        });
    }

    fn record_model_response(&mut self, step: usize, text: &str) {
        let rec = self.steps.entry(step).or_insert_with(|| AgentStepRecord {
            step,
            ..AgentStepRecord::default()
        });
        rec.model_response = text.to_owned();
    }

    fn record_thought_delta(&mut self, step: usize, block_index: usize, text: &str) {
        self.thought_buffers
            .entry((step, block_index))
            .or_default()
            .push_str(text);
    }

    fn record_thought_redacted(&mut self, step: usize, block_index: usize, bytes: usize) {
        *self
            .thought_redacted
            .entry((step, block_index))
            .or_insert(0) += bytes;
    }

    fn record_tool_started(&mut self, step: usize, index: usize, tool: &str, args: &Value) {
        self.started_args.insert((step, index), args.clone());
        let rec = self.steps.entry(step).or_insert_with(|| AgentStepRecord {
            step,
            ..AgentStepRecord::default()
        });
        while rec.tool_calls.len() <= index {
            rec.tool_calls.push(ToolCallRequest {
                call_id: None,
                tool: String::new(),
                args: Value::Null,
            });
        }
        rec.tool_calls[index] = ToolCallRequest {
            call_id: Some(format!("s{step}_c{index}")),
            tool: tool.to_owned(),
            args: args.clone(),
        };
    }

    fn record_tool_finished(
        &mut self,
        step: usize,
        index: usize,
        tool: &str,
        ok: bool,
        output: &str,
        elapsed_ms: u64,
    ) -> Value {
        let args = self
            .started_args
            .remove(&(step, index))
            .unwrap_or_else(|| Value::Object(Default::default()));
        let rec = self.steps.entry(step).or_insert_with(|| AgentStepRecord {
            step,
            ..AgentStepRecord::default()
        });
        while rec.observations.len() <= index {
            rec.observations.push(ToolOutput {
                call_id: None,
                tool: String::new(),
                ok: false,
                output: String::new(),
                artifacts: Vec::new(),
                elapsed_ms: 0,
                subagent_trace: None,
            });
        }
        rec.observations[index] = ToolOutput {
            call_id: Some(format!("s{step}_c{index}")),
            tool: tool.to_owned(),
            ok,
            output: output.to_owned(),
            artifacts: Vec::new(),
            elapsed_ms,
            subagent_trace: None,
        };
        args
    }

    fn record_usage(
        &mut self,
        input_tokens: u64,
        output_tokens: u64,
        cached_tokens: Option<u64>,
        reasoning_tokens: Option<u64>,
    ) {
        self.has_usage = true;
        self.usage.input_tokens = self.usage.input_tokens.saturating_add(input_tokens);
        self.usage.output_tokens = self.usage.output_tokens.saturating_add(output_tokens);
        if let Some(c) = cached_tokens {
            self.usage.cached_tokens =
                Some(self.usage.cached_tokens.unwrap_or(0).saturating_add(c));
        }
        if let Some(r) = reasoning_tokens {
            self.usage.reasoning_tokens =
                Some(self.usage.reasoning_tokens.unwrap_or(0).saturating_add(r));
        }
    }

    fn into_partial_steps(mut self) -> (Vec<AgentStepRecord>, Option<TokenUsage>, u32) {
        let mut step_blocks: BTreeMap<usize, Vec<(usize, ThoughtBlock)>> = BTreeMap::new();
        for ((step, idx), text) in self.thought_buffers {
            if !text.is_empty() {
                step_blocks
                    .entry(step)
                    .or_default()
                    .push((idx, ThoughtBlock::plain(text)));
            }
        }
        for ((step, idx), bytes) in self.thought_redacted {
            step_blocks.entry(step).or_default().push((
                idx,
                ThoughtBlock::Redacted {
                    data: format!("({bytes} bytes encrypted by provider)"),
                },
            ));
        }
        for (step, mut blocks) in step_blocks {
            blocks.sort_by_key(|(idx, _)| *idx);
            let ordered: Vec<ThoughtBlock> = blocks.into_iter().map(|(_, b)| b).collect();
            if let Some(thought) = StepThought::from_blocks_and_tokens(ordered, None) {
                let rec = self.steps.entry(step).or_insert_with(|| AgentStepRecord {
                    step,
                    ..AgentStepRecord::default()
                });
                rec.thought = Some(thought);
            }
        }
        let steps_used = self.current_step.max(self.steps.len()) as u32;
        let steps = self.steps.into_values().collect();
        let usage = self.has_usage.then_some(self.usage);
        (steps, usage, steps_used)
    }
}

// =============================================================================
// Workspace mutation snapshot (detects files modified via `run_shell`)
// =============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileStamp {
    status: String,
    mtime_ns: Option<u128>,
    len: Option<u64>,
}

pub(crate) enum WorkspaceSnapshot {
    Git(BTreeMap<String, FileStamp>),
    Walk(BTreeMap<String, (u128, u64)>),
}

fn stat_file(root: &Path, rel: &str) -> (Option<u128>, Option<u64>) {
    let Ok(meta) = fs::symlink_metadata(root.join(rel)) else {
        return (None, None);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos());
    (mtime, Some(meta.len()))
}

fn normalize_git_relative_path(prefix: &str, raw: &str) -> Option<String> {
    let unified = raw.replace('\\', "/");
    if prefix.is_empty() {
        (!unified.is_empty()).then_some(unified)
    } else {
        unified
            .strip_prefix(prefix)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }
}

fn git_status_snapshot(root: &Path) -> Option<BTreeMap<String, FileStamp>> {
    let prefix_out = Command::new("git")
        .args(["rev-parse", "--show-prefix"])
        .current_dir(root)
        .output()
        .ok()?;
    if !prefix_out.status.success() {
        return None;
    }
    let prefix = String::from_utf8_lossy(&prefix_out.stdout)
        .trim_end_matches(['\r', '\n'])
        .replace('\\', "/");

    let output = Command::new("git")
        .args(["status", "--porcelain", "-z", "-uall", "--", "."])
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let mut map = BTreeMap::new();
    let bytes = output.stdout;
    let mut iter = bytes.split(|&b| b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let status = String::from_utf8_lossy(&entry[..2]).into_owned();
        let path_raw = String::from_utf8_lossy(&entry[3..]);
        // For renames/copies (`R` / `C`), git emits an extra NUL-terminated old path.
        let old_path_raw = if status.starts_with('R')
            || status.starts_with('C')
            || status.as_bytes().get(1) == Some(&b'R')
            || status.as_bytes().get(1) == Some(&b'C')
        {
            iter.next().map(|b| String::from_utf8_lossy(b).into_owned())
        } else {
            None
        };
        if let Some(rel) = normalize_git_relative_path(&prefix, &path_raw) {
            let (mtime_ns, len) = stat_file(root, &rel);
            map.insert(
                rel,
                FileStamp {
                    status: status.clone(),
                    mtime_ns,
                    len,
                },
            );
        }
        if let Some(old_raw) = old_path_raw {
            if let Some(old_rel) = normalize_git_relative_path(&prefix, &old_raw) {
                let (mtime_ns, len) = stat_file(root, &old_rel);
                map.entry(old_rel).or_insert(FileStamp {
                    status: format!("{status}:old"),
                    mtime_ns,
                    len,
                });
            }
        }
    }
    Some(map)
}

fn walk_snapshot(root: &Path) -> BTreeMap<String, (u128, u64)> {
    const SKIP_DIRS: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".dart_tool",
        ".venv",
        "__pycache__",
        ".pytest_cache",
        ".mypy_cache",
        ".ruff_cache",
        "dist",
        "build",
        ".next",
    ];
    const MAX_ENTRIES: usize = 20_000;

    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if out.len() >= MAX_ENTRIES {
            break;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if let Some(name) = entry.file_name().to_str() {
                    if SKIP_DIRS.contains(&name) {
                        continue;
                    }
                }
                stack.push(path);
            } else if ft.is_file() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let mtime_ns = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                if let Ok(rel) = path.strip_prefix(root) {
                    out.insert(
                        rel.to_string_lossy().replace('\\', "/"),
                        (mtime_ns, meta.len()),
                    );
                }
            }
        }
    }
    out
}

pub(crate) fn take_workspace_snapshot(root: &Path) -> WorkspaceSnapshot {
    if let Some(git) = git_status_snapshot(root) {
        WorkspaceSnapshot::Git(git)
    } else {
        WorkspaceSnapshot::Walk(walk_snapshot(root))
    }
}

pub(crate) fn diff_workspace_snapshots(
    before: &WorkspaceSnapshot,
    after: &WorkspaceSnapshot,
) -> Vec<String> {
    let mut changed = BTreeSet::new();
    match (before, after) {
        (WorkspaceSnapshot::Git(b), WorkspaceSnapshot::Git(a)) => {
            for (path, stamp_a) in a {
                if b.get(path) != Some(stamp_a) {
                    changed.insert(path.clone());
                }
            }
            for path in b.keys() {
                if !a.contains_key(path) {
                    changed.insert(path.clone());
                }
            }
        }
        (WorkspaceSnapshot::Walk(b), WorkspaceSnapshot::Walk(a)) => {
            for (path, stamp_a) in a {
                if b.get(path) != Some(stamp_a) {
                    changed.insert(path.clone());
                }
            }
            for path in b.keys() {
                if !a.contains_key(path) {
                    changed.insert(path.clone());
                }
            }
        }
        _ => {}
    }
    changed.into_iter().collect()
}

struct AbortOnDrop(Option<tokio::task::JoinHandle<()>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn brief_tool_target(args: &Value) -> String {
    for key in [
        "path", "file", "dir", "pattern", "query", "url", "command", "symbol", "agent_id",
    ] {
        if let Some(s) = args.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                let mut chars = trimmed.chars();
                let taken: String = chars.by_ref().take(60).collect();
                return if chars.next().is_some() {
                    format!("{taken}…")
                } else {
                    taken
                };
            }
        }
    }
    String::new()
}

pub(crate) fn summarize_partial_steps(steps: &[AgentStepRecord]) -> String {
    if let Some(text) = steps
        .iter()
        .rev()
        .map(|s| crate::agent::engine::strip_raw_tool_call_blocks(&s.model_response))
        .find(|t| !t.trim().is_empty())
    {
        return text;
    }
    if steps.is_empty() {
        return String::new();
    }

    // Extract recent successful observations within a 6 KiB total budget (1.5 KiB per item).
    const TOTAL_BUDGET_BYTES: usize = 6 * 1024;
    const ITEM_BUDGET_BYTES: usize = 1536;
    let mut snippets: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    'outer: for step in steps.iter().rev() {
        for (idx, obs) in step.observations.iter().enumerate().rev() {
            if !obs.ok || obs.output.trim().is_empty() {
                continue;
            }
            let target = step
                .tool_calls
                .get(idx)
                .map(|tc| brief_tool_target(&tc.args))
                .unwrap_or_default();
            let header = if target.is_empty() {
                format!("step {} · {}:", step.step, obs.tool)
            } else {
                format!("step {} · {}({}):", step.step, obs.tool, target)
            };
            let remaining = TOTAL_BUDGET_BYTES.saturating_sub(used_bytes);
            if remaining < header.len() + 32 {
                break 'outer;
            }
            let item_budget = ITEM_BUDGET_BYTES.min(remaining.saturating_sub(header.len() + 4));
            let (excerpt, _) = cap_subagent_output(obs.output.trim(), item_budget);
            let block = format!("{header}\n{excerpt}");
            used_bytes = used_bytes.saturating_add(block.len() + 2);
            snippets.push(block);
            if used_bytes >= TOTAL_BUDGET_BYTES {
                break 'outer;
            }
        }
    }
    if !snippets.is_empty() {
        snippets.reverse();
        return snippets.join("\n\n");
    }

    let mut tools = Vec::new();
    for step in steps {
        for call in &step.tool_calls {
            if !tools.contains(&call.tool) {
                tools.push(call.tool.clone());
            }
        }
    }
    if tools.is_empty() {
        format!("Completed {} step(s) before stopping.", steps.len())
    } else {
        format!(
            "Completed {} step(s) before stopping; tools invoked: {}.",
            steps.len(),
            tools.join(", ")
        )
    }
}

impl SubagentRunner for CoreSubagentRunner {
    fn run(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
    ) -> Result<SubagentOutcome, ToolError> {
        self.run_with_change_sink(req, cancel, &|_| {})
    }

    fn run_with_change_sink(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
        on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        let config = self.store.get_subagent_config().unwrap_or_default();
        let mut limits = config.resolve_limits(req.mode);
        if config
            .mode_config(req.mode)
            .and_then(|c| c.max_steps)
            .is_none()
            && req.max_steps > 0
            && req.max_steps != req.mode.default_max_steps()
        {
            limits.max_steps = req.max_steps;
        }
        let model_selection =
            resolve_subagent_model(&self.store, self.parent_model.as_ref(), &config, req.mode);
        let subagent_id = id("sub");
        self.execute_subagent(
            SubagentExecSpec {
                subagent_id,
                mode: req.mode,
                label: req.label,
                task: req.task,
                scope: req.scope,
                parent_call_id: req.parent_call_id.unwrap_or_default(),
                model_selection,
                fallback_to_parent: config.fallback_to_parent,
                limits,
                initial_state: None,
                prior_steps: 0,
                resume_guard: None,
            },
            cancel,
            on_files_changed,
        )
    }

    fn resume_with_change_sink(
        &self,
        req: ResumeSubagentRequest,
        cancel: &CancelToken,
        on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        let config = self.store.get_subagent_config().unwrap_or_default();
        let retention_secs = config
            .defaults
            .retention_secs
            .unwrap_or(crate::store::DEFAULT_SUBAGENT_RETENTION_SECS);
        let saved = self.subagent_registry.acquire_for_resume(
            &self.session.id,
            &req.agent_id,
            retention_secs,
        )?;
        let limits = config.resolve_limits(saved.mode);
        let guard = ResumeLeaseGuard {
            registry: Arc::clone(&self.subagent_registry),
            parent_session_id: self.session.id.clone(),
            subagent_id: saved.subagent_id.clone(),
            retention_secs: limits.retention_secs,
            completed: false,
        };
        self.execute_subagent(
            SubagentExecSpec {
                subagent_id: saved.subagent_id,
                mode: saved.mode,
                label: saved.label,
                task: req.task,
                scope: saved.scope,
                parent_call_id: req.parent_call_id.unwrap_or_default(),
                model_selection: saved.model_selection,
                fallback_to_parent: config.fallback_to_parent,
                limits,
                initial_state: Some(saved.resume_state),
                prior_steps: saved.total_steps,
                resume_guard: Some(guard),
            },
            cancel,
            on_files_changed,
        )
    }

    fn inspect_saved(&self, agent_id: &str) -> Option<SavedSubagentMeta> {
        self.subagent_registry.inspect(&self.session.id, agent_id)
    }
}

struct SubagentExecSpec {
    subagent_id: String,
    mode: SubagentMode,
    label: String,
    task: String,
    scope: Option<Vec<PathBuf>>,
    parent_call_id: String,
    model_selection: pb::ModelSelection,
    fallback_to_parent: bool,
    limits: ResolvedSubagentLimits,
    initial_state: Option<AgentResumeState>,
    prior_steps: u32,
    resume_guard: Option<ResumeLeaseGuard>,
}

impl CoreSubagentRunner {
    #[cfg(test)]
    pub(crate) fn run_with_limits(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
        limits: ResolvedSubagentLimits,
        on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        let config = self.store.get_subagent_config().unwrap_or_default();
        let model_selection =
            resolve_subagent_model(&self.store, self.parent_model.as_ref(), &config, req.mode);
        let subagent_id = id("sub");
        self.execute_subagent(
            SubagentExecSpec {
                subagent_id,
                mode: req.mode,
                label: req.label,
                task: req.task,
                scope: req.scope,
                parent_call_id: req.parent_call_id.unwrap_or_default(),
                model_selection,
                fallback_to_parent: config.fallback_to_parent,
                limits,
                initial_state: None,
                prior_steps: 0,
                resume_guard: None,
            },
            cancel,
            on_files_changed,
        )
    }

    fn execute_subagent(
        &self,
        mut spec: SubagentExecSpec,
        cancel: &CancelToken,
        on_files_changed: &(dyn Fn(&[String]) + Send + Sync),
    ) -> Result<SubagentOutcome, ToolError> {
        // `ToolRegistry::execute_batch` runs tools on scoped OS worker threads that do not
        // inherit the parent's Tokio runtime context. Enter the runtime handle here so
        // `ServiceAgentBackend` (and its `Drop` cleanup) and any child hooks have an active
        // Tokio handle.
        let _rt_guard = self.runtime.enter();
        let child_cancel = CancelToken::new();
        let step_cancel = CancelToken::new();
        let idle_triggered = Arc::new(AtomicBool::new(false));
        let watchdog = ActivityWatchdog::new();
        if cancel.is_cancelled() {
            child_cancel.cancel();
            step_cancel.cancel();
        }
        let idle_timeout_secs = spec.limits.idle_timeout_secs;
        let _watchdog_task = {
            let parent_cancel = cancel.clone();
            let child_cancel = child_cancel.clone();
            let step_cancel = step_cancel.clone();
            let idle_triggered = Arc::clone(&idle_triggered);
            let wd = Arc::clone(&watchdog);
            AbortOnDrop(Some(self.runtime.spawn(async move {
                if idle_timeout_secs == 0 {
                    parent_cancel.cancelled().await;
                    child_cancel.cancel();
                    step_cancel.cancel();
                    return;
                }
                let idle_timeout_ms = idle_timeout_secs.saturating_mul(1000);
                let mut tick = tokio::time::interval(Duration::from_millis(200));
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = parent_cancel.cancelled() => {
                            child_cancel.cancel();
                            step_cancel.cancel();
                            return;
                        }
                        _ = tick.tick() => {
                            if wd.is_idle(idle_timeout_ms) && !parent_cancel.is_cancelled() {
                                idle_triggered.store(true, Ordering::SeqCst);
                                step_cancel.cancel();
                                // Keep listening for parent_cancel during grace synthesis.
                                parent_cancel.cancelled().await;
                                child_cancel.cancel();
                                return;
                            }
                        }
                    }
                }
            })))
        };

        let parent_model = self.parent_model.clone().unwrap_or(pb::ModelSelection {
            account_id: String::new(),
            model: None,
            thinking: None,
        });
        let mut model_selection = spec.model_selection.clone();
        let subagent_id = spec.subagent_id.clone();
        let parent_call_id = spec.parent_call_id.clone();
        let started = Instant::now();

        // Isolated one-shot child spec so subagents never mutate parent's `provider_session_id`.
        let mut child_session = self.session.clone();
        child_session.id = subagent_id.clone();
        child_session.temporary = true;

        let mut child_spec = RunBackendSpec {
            workspace: self.workspace.clone(),
            session: child_session,
            profile: self.profile.clone(),
            model_selection: Some(model_selection.clone()),
            temporary: true,
            lifecycle: ProviderSessionLifecycle::OneShotSubagent,
        };
        let mut fallback_reason: Option<String> = None;
        let mut did_fallback = false;
        let mut published_started = false;

        // Monotonically attenuate live parent ExecutionPolicy for child subagents (`child <= parent`).
        let child_exec_policy = self
            .parent_policy
            .snapshot()
            .attenuate_for_subagent(spec.mode);
        let child_policy = child_exec_policy.to_proto();
        let allow_shell = matches!(spec.mode, SubagentMode::Verify | SubagentMode::Edit)
            && child_exec_policy
                .capabilities
                .enabled_packs
                .iter()
                .any(|p| p == PACK_SHELL);

        let prompts_dir = self.volvoxcode_home.as_ref().map(|h| h.join("prompts"));
        let custom_subagent =
            crate::agent::prompts::load_custom_subagent_instructions(prompts_dir.as_deref());
        let mut extra_instructions = Vec::new();
        if let Some(custom) = custom_subagent {
            extra_instructions.push(("subagent:instructions".to_owned(), custom));
        }
        let (mode_source, mode_text) = crate::agent::prompts::mode_subagent_instructions(spec.mode);
        extra_instructions.push((mode_source.to_owned(), mode_text.to_owned()));
        if let Some(scope) = spec.scope.as_deref().filter(|s| !s.is_empty()) {
            let scope_list = scope
                .iter()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .collect::<Vec<_>>()
                .join(", ");
            extra_instructions.push((
                "subagent:scope".to_owned(),
                format!(
                    "Assigned write scope: [{scope_list}]. File edits/writes outside these prefixes are blocked."
                ),
            ));
        }
        let allow_net_proxy = !spec.mode.is_read_only();

        let track_shell_mutations = matches!(spec.mode, SubagentMode::Verify | SubagentMode::Edit);
        let pre_snapshot =
            track_shell_mutations.then(|| take_workspace_snapshot(&self.workspace_root));

        let max_steps_u32 = spec.limits.max_steps as u32;
        let mode_str = spec.mode.as_str().to_owned();
        let mut last_recorder: Option<Arc<Mutex<SubagentTraceRecorder>>>;

        let result = loop {
            let backend = match (self.backend_factory)(&child_spec) {
                Ok(b) => b,
                Err(err)
                    if !did_fallback
                        && spec.fallback_to_parent
                        && model_selection != parent_model =>
                {
                    did_fallback = true;
                    fallback_reason = Some(err.message.clone());
                    model_selection = parent_model.clone();
                    child_spec.model_selection = Some(model_selection.clone());
                    continue;
                }
                Err(err) => {
                    let resolved_model = format_resolved_model(&model_selection);
                    let elapsed_ms = started.elapsed().as_millis() as u64;
                    self.session_bus.publish(pb::SessionEvent {
                        session_id: self.session.id.clone(),
                        seq: 0,
                        at_ms: now_ms(),
                        ephemeral: true,
                        payload: Some(pb::session_event::Payload::SubagentStatus(
                            pb::SubagentStatus {
                                run_id: self.run_id.clone(),
                                parent_call_id: parent_call_id.clone(),
                                subagent_id: subagent_id.clone(),
                                mode: mode_str.clone(),
                                label: spec.label.clone(),
                                phase: pb::SubagentPhase::Failed as i32,
                                resolved_model: resolved_model.clone(),
                                current_step: 0,
                                max_steps: max_steps_u32,
                                detail: Some(err.message.clone()),
                                usage: None,
                                elapsed_ms,
                            },
                        )),
                    });
                    return Err(ToolError::SubagentFailed {
                        message: err.message,
                        trace: Box::new(SubagentTrace {
                            subagent_id,
                            mode: mode_str,
                            label: spec.label,
                            resolved_model,
                            fallback_reason,
                            steps_used: 0,
                            max_steps: max_steps_u32,
                            final_status: "failed".into(),
                            usage: None,
                            files_changed: Vec::new(),
                            steps: Vec::new(),
                        }),
                    });
                }
            };

            let resolved_model = format_resolved_model(&model_selection);
            let phase = if published_started || did_fallback {
                published_started = true;
                pb::SubagentPhase::Fallback
            } else {
                published_started = true;
                pb::SubagentPhase::Started
            };
            self.session_bus.publish(pb::SessionEvent {
                session_id: self.session.id.clone(),
                seq: 0,
                at_ms: now_ms(),
                ephemeral: true,
                payload: Some(pb::session_event::Payload::SubagentStatus(
                    pb::SubagentStatus {
                        run_id: self.run_id.clone(),
                        parent_call_id: parent_call_id.clone(),
                        subagent_id: subagent_id.clone(),
                        mode: mode_str.clone(),
                        label: spec.label.clone(),
                        phase: phase as i32,
                        resolved_model: resolved_model.clone(),
                        current_step: 0,
                        max_steps: max_steps_u32,
                        detail: fallback_reason.clone(),
                        usage: None,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    },
                )),
            });

            let child_account_id = model_selection.account_id.clone();
            let child_shared_exec_policy =
                crate::agent::sandbox::SharedExecutionPolicy::new(child_exec_policy.clone());
            let child_browser = self
                .bridges
                .as_ref()
                .map(|b| b.browser_runtime(child_account_id, format!("sub:{subagent_id}")));
            let mut child_registry = assemble_for_policy(
                &child_policy,
                BuiltinRuntime {
                    store: self.store.clone(),
                    gate: Arc::clone(&self.gate),
                    tokio_handle: self.runtime.clone(),
                    workspace_id: self.workspace.id.clone(),
                    session_id: self.session.id.clone(),
                    run_id: self.run_id.clone(),
                    browser: child_browser,
                    // Subagents never receive a SubagentRunner, preventing unbounded recursion.
                    subagent: None,
                },
            );
            child_registry.remove_names(
                crate::agent::sandbox::ExecutionPolicy::excluded_tools_for_subagent(spec.mode),
            );

            let child_approval_policy = SharedApprovalPolicy::new(
                ToolApprovalPolicy::from_execution_policy(&child_exec_policy),
            );
            let child_gate = ToolApprovalGate::default();
            let saw_tool_call = Arc::new(AtomicBool::new(false));
            let recorder = Arc::new(Mutex::new(SubagentTraceRecorder::default()));
            last_recorder = Some(Arc::clone(&recorder));
            watchdog.touch();

            let child_events = {
                let rt = self.runtime.clone();
                let ix_gate = Arc::clone(&self.gate);
                let store = self.store.clone();
                let bus = Arc::clone(&self.session_bus);
                let gate_c = child_gate.clone();
                let policy_c = child_approval_policy.clone();
                let exec_policy_c = child_shared_exec_policy.clone();
                let ws_id = self.workspace.id.clone();
                let ses_id = self.session.id.clone();
                let run_id = self.run_id.clone();
                let sub_id = subagent_id.clone();
                let sub_mode = mode_str.clone();
                let sub_label = spec.label.clone();
                let sub_model = resolved_model.clone();
                let parent_cid = parent_call_id.clone();
                let cancel_c = child_cancel.clone();
                let saw_tool_c = Arc::clone(&saw_tool_call);
                let recorder_c = Arc::clone(&recorder);
                let wd_c = Arc::clone(&watchdog);
                let started_at = started;
                EventSink::new(move |ev| {
                    let parent_opt = (!parent_cid.is_empty()).then(|| parent_cid.clone());
                    let make_child_cid = |step: usize, index: usize| -> String {
                        if parent_cid.is_empty() {
                            format!("s{step}_c{index}")
                        } else {
                            format!("{parent_cid}/s{step}_c{index}")
                        }
                    };
                    match ev {
                        AgentEvent::StepStarted { step } => {
                            wd_c.reset_dom_stage();
                            wd_c.touch();
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_step_started(step);
                            }
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::SubagentStatus(
                                    pb::SubagentStatus {
                                        run_id: run_id.clone(),
                                        parent_call_id: parent_cid.clone(),
                                        subagent_id: sub_id.clone(),
                                        mode: sub_mode.clone(),
                                        label: sub_label.clone(),
                                        phase: pb::SubagentPhase::Step as i32,
                                        resolved_model: sub_model.clone(),
                                        current_step: step as u32,
                                        max_steps: max_steps_u32,
                                        detail: None,
                                        usage: None,
                                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                                    },
                                )),
                            });
                        }
                        AgentEvent::Synthesizing { step } => {
                            wd_c.touch();
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::SubagentStatus(
                                    pb::SubagentStatus {
                                        run_id: run_id.clone(),
                                        parent_call_id: parent_cid.clone(),
                                        subagent_id: sub_id.clone(),
                                        mode: sub_mode.clone(),
                                        label: sub_label.clone(),
                                        phase: pb::SubagentPhase::Synthesizing as i32,
                                        resolved_model: sub_model.clone(),
                                        current_step: step as u32,
                                        max_steps: max_steps_u32,
                                        detail: None,
                                        usage: None,
                                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ModelChunk { .. } | AgentEvent::StreamAlive => {
                            wd_c.touch();
                        }
                        AgentEvent::BrowserStage { stage, detail } => {
                            wd_c.on_browser_stage(&stage);
                            let cur_step = recorder_c
                                .lock()
                                .map(|r| r.current_step as u32)
                                .unwrap_or(0);
                            let combined = if detail.is_empty() {
                                stage
                            } else {
                                format!("{stage}: {detail}")
                            };
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::SubagentStatus(
                                    pb::SubagentStatus {
                                        run_id: run_id.clone(),
                                        parent_call_id: parent_cid.clone(),
                                        subagent_id: sub_id.clone(),
                                        mode: sub_mode.clone(),
                                        label: sub_label.clone(),
                                        phase: pb::SubagentPhase::Step as i32,
                                        resolved_model: sub_model.clone(),
                                        current_step: cur_step,
                                        max_steps: max_steps_u32,
                                        detail: Some(combined),
                                        usage: None,
                                        elapsed_ms: started_at.elapsed().as_millis() as u64,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ThoughtDelta {
                            step,
                            block_index,
                            text,
                        } => {
                            wd_c.touch();
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_thought_delta(step, block_index, &text);
                            }
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::ThoughtDelta(
                                    pb::ThoughtDelta {
                                        run_id: run_id.clone(),
                                        step: step as u32,
                                        block_index: block_index as u32,
                                        text,
                                        parent_call_id: parent_opt,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ThoughtRedacted {
                            step,
                            block_index,
                            bytes,
                        } => {
                            wd_c.touch();
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_thought_redacted(step, block_index, bytes);
                            }
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::ThoughtRedacted(
                                    pb::ThoughtRedacted {
                                        run_id: run_id.clone(),
                                        step: step as u32,
                                        block_index: block_index as u32,
                                        bytes: bytes as u64,
                                        parent_call_id: parent_opt,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ToolStarted {
                            step,
                            index,
                            tool,
                            args,
                        } => {
                            wd_c.enter_tool_exec();
                            saw_tool_c.store(true, Ordering::Relaxed);
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_tool_started(step, index, &tool, &args);
                            }
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::ToolStarted(
                                    pb::ToolStarted {
                                        run_id: run_id.clone(),
                                        step: step as u32,
                                        call_id: make_child_cid(step, index),
                                        tool_name: tool,
                                        args_json: args.to_string(),
                                        parent_call_id: parent_opt,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ToolOutputChunk {
                            step,
                            index,
                            stream,
                            text,
                            ..
                        } => {
                            wd_c.touch();
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::ToolOutputDelta(
                                    pb::ToolOutputDelta {
                                        run_id: run_id.clone(),
                                        call_id: make_child_cid(step, index),
                                        stream: match stream {
                                            OutputStream::Stdout => "stdout".into(),
                                            OutputStream::Stderr => "stderr".into(),
                                        },
                                        text,
                                        parent_call_id: parent_opt,
                                    },
                                )),
                            });
                        }
                        AgentEvent::ToolFinished {
                            step,
                            index,
                            tool,
                            ok,
                            output,
                            elapsed_ms,
                        } => {
                            wd_c.exit_tool_exec();
                            let args = recorder_c
                                .lock()
                                .map(|mut r| {
                                    r.record_tool_finished(
                                        step, index, &tool, ok, &output, elapsed_ms,
                                    )
                                })
                                .unwrap_or_else(|_| Value::Object(Default::default()));
                            let summary =
                                summarize_tool_result(&tool, &args, ok, &output, elapsed_ms);
                            let (capped, output_truncated) =
                                cap_subagent_output(&output, SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
                            bus.publish(pb::SessionEvent {
                                session_id: ses_id.clone(),
                                seq: 0,
                                at_ms: now_ms(),
                                ephemeral: true,
                                payload: Some(pb::session_event::Payload::ToolFinished(
                                    pb::ToolFinished {
                                        run_id: run_id.clone(),
                                        call_id: make_child_cid(step, index),
                                        ok,
                                        output: capped,
                                        elapsed_ms,
                                        output_truncated,
                                        parent_call_id: parent_opt,
                                        summary: Some(summary),
                                    },
                                )),
                            });
                        }
                        AgentEvent::StepUsage {
                            input_tokens,
                            output_tokens,
                            cached_tokens,
                            reasoning_tokens,
                        } => {
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_usage(
                                    input_tokens,
                                    output_tokens,
                                    cached_tokens,
                                    reasoning_tokens,
                                );
                            }
                        }
                        AgentEvent::ToolApprovalRequested {
                            id: approval_id,
                            step,
                            calls,
                            call_indices,
                            ..
                        } => {
                            wd_c.pause_approval();
                            spawn_approval_bridge(
                                &rt,
                                &ix_gate,
                                &store,
                                &gate_c,
                                &policy_c,
                                &exec_policy_c,
                                &ws_id,
                                &ses_id,
                                &run_id,
                                approval_id,
                                step,
                                &call_indices,
                                calls,
                                Some(format!("subagent: {sub_label}")),
                                parent_opt,
                                Some(sub_id.clone()),
                                &cancel_c,
                            );
                        }
                        AgentEvent::ToolApprovalResolved { .. } => {
                            wd_c.resume_approval();
                        }
                        AgentEvent::ModelResponse { step, text } => {
                            wd_c.touch();
                            if let Ok(mut r) = recorder_c.lock() {
                                r.record_model_response(step, &text);
                            }
                        }
                        AgentEvent::BrowserTurn { .. }
                        | AgentEvent::BrowserSession { .. }
                        | AgentEvent::RequestPayload { .. }
                        | AgentEvent::ModelInput { .. }
                        | AgentEvent::ModelInfo { .. }
                        | AgentEvent::Started { .. }
                        | AgentEvent::Steered { .. }
                        | AgentEvent::Retrying { .. }
                        | AgentEvent::Warning { .. }
                        | AgentEvent::Finished { .. }
                        | AgentEvent::Failed { .. } => {}
                    }
                })
            };

            let child_config = AgentConfig {
                environment: self.environment.clone(),
                workspace_root: self.workspace_root.clone(),
                max_steps: spec.limits.max_steps,
                allow_shell,
                temp_chat: false,
                prompts_dir: prompts_dir.clone(),
                extra_instructions: extra_instructions.clone(),
                execution_policy: child_shared_exec_policy,
                approval_policy: child_approval_policy.clone(),
                volvoxcode_home: self.volvoxcode_home.clone(),
                session_tmp_dir: self.session_tmp_dir.clone(),
                // Read-only subagents attenuate `shell_mode` to `NetworkMode::Off`, so only
                // verify/edit subagents inherit the parent's host network proxy endpoints.
                proxy_uds_path: allow_net_proxy
                    .then(|| self.proxy_uds_path.clone())
                    .flatten(),
                proxy_tcp_port: allow_net_proxy.then_some(self.proxy_tcp_port).flatten(),
                live_proxy: allow_net_proxy.then(|| self.live_proxy.clone()).flatten(),
                write_scope: spec.scope.clone(),
                synthesize_on_stop: spec.limits.grace_timeout_secs > 0,
                grace_timeout: Duration::from_secs(spec.limits.grace_timeout_secs),
                stuck_repeat_limit: (spec.limits.stuck_repeat_limit > 0)
                    .then_some(spec.limits.stuck_repeat_limit),
                stuck_error_limit: (spec.limits.stuck_error_limit > 0)
                    .then_some(spec.limits.stuck_error_limit),
                initial_state: spec.initial_state.clone(),
                turn_idle_timeout_secs: Some(spec.limits.idle_timeout_secs),
                ..AgentConfig::default()
            };
            let control = RunControl {
                cancel: child_cancel.clone(),
                step_cancel: Some(step_cancel.clone()),
                idle_triggered: Some(Arc::clone(&idle_triggered)),
                approvals: child_gate,
                approval_policy: child_approval_policy,
                events: child_events,
                ..RunControl::default()
            };
            let mut agent =
                CodingAgent::with_registry(BoxedBackend(backend), child_registry, child_config);
            match agent.run(&spec.task, &control) {
                Ok(res) => break Ok(res),
                Err(err)
                    if !did_fallback
                        && !saw_tool_call.load(Ordering::Relaxed)
                        && !child_cancel.is_cancelled()
                        && !idle_triggered.load(Ordering::SeqCst)
                        && spec.fallback_to_parent
                        && model_selection != parent_model =>
                {
                    did_fallback = true;
                    fallback_reason = Some(err);
                    model_selection = parent_model.clone();
                    child_spec.model_selection = Some(model_selection.clone());
                    continue;
                }
                Err(err) => break Err(err),
            }
        };
        drop(_watchdog_task);
        let elapsed_ms = started.elapsed().as_millis() as u64;

        let shell_changed = pre_snapshot
            .as_ref()
            .map(|before| {
                let after = take_workspace_snapshot(&self.workspace_root);
                diff_workspace_snapshots(before, &after)
            })
            .unwrap_or_default();

        let resolved_model = format_resolved_model(&model_selection);
        match result {
            Ok(res) => {
                let pb_usage = res.usage.as_ref().map(|u| pb::TokenUsage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    cached_tokens: u.cached_tokens,
                    reasoning_tokens: u.reasoning_tokens,
                });
                let steps_used = res.steps.len() as u32;
                let status_detail = match res.status {
                    AgentStatus::IdleTimeout => Some(format!(
                        "idle timeout after {}s",
                        spec.limits.idle_timeout_secs
                    )),
                    AgentStatus::Stuck => res.stop_detail.clone(),
                    _ => None,
                };
                self.session_bus.publish(pb::SessionEvent {
                    session_id: self.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentStatus(
                        pb::SubagentStatus {
                            run_id: self.run_id.clone(),
                            parent_call_id: parent_call_id.clone(),
                            subagent_id: subagent_id.clone(),
                            mode: mode_str.clone(),
                            label: spec.label.clone(),
                            phase: pb::SubagentPhase::Completed as i32,
                            resolved_model: resolved_model.clone(),
                            current_step: steps_used,
                            max_steps: max_steps_u32,
                            detail: status_detail,
                            usage: pb_usage,
                            elapsed_ms,
                        },
                    )),
                });

                let mut files_changed_set: BTreeSet<String> =
                    res.files_changed.into_iter().collect();
                for rel in &shell_changed {
                    files_changed_set.insert(rel.clone());
                }
                let files_changed: Vec<String> = files_changed_set.into_iter().collect();
                if !files_changed.is_empty() {
                    on_files_changed(&files_changed);
                }

                // Persist resumable state in session-scoped SubagentRegistry on non-cancelled exit.
                let cumulative_steps = spec.prior_steps.saturating_add(steps_used);
                let saved_for_resume = if res.status != AgentStatus::Cancelled {
                    if let Some(final_state) = res.final_state {
                        let entry = SavedSubagent {
                            subagent_id: subagent_id.clone(),
                            parent_session_id: self.session.id.clone(),
                            mode: spec.mode,
                            label: spec.label.clone(),
                            scope: spec.scope.clone(),
                            model_selection: model_selection.clone(),
                            resume_state: final_state,
                            total_steps: cumulative_steps,
                            last_used: Instant::now(),
                            retention_secs: spec.limits.retention_secs,
                            in_flight: false,
                        };
                        if let Some(guard) = spec.resume_guard.take() {
                            guard.complete(entry);
                        } else {
                            self.subagent_registry
                                .save(entry, spec.limits.retention_secs);
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };

                let final_status = res.status.as_str().to_owned();
                let header = if spec.prior_steps > 0 {
                    format!(
                        "[subagent_id: {subagent_id} | mode: {mode_str} | status: {final_status} | steps: {steps_used}/{max_steps_u32} | total_steps: {cumulative_steps}]"
                    )
                } else {
                    format!(
                        "[subagent_id: {subagent_id} | mode: {mode_str} | status: {final_status} | steps: {steps_used}/{max_steps_u32}]"
                    )
                };
                let mut headers = vec![header];
                if spec.mode == SubagentMode::Verify && !shell_changed.is_empty() {
                    headers.push(format!(
                        "[WARNING: verify subagent modified workspace files via shell: {}]",
                        shell_changed.join(", ")
                    ));
                }
                if let Some(detail) = res.stop_detail.as_deref() {
                    if matches!(res.status, AgentStatus::Stuck | AgentStatus::IdleTimeout) {
                        headers.push(format!("[stop_reason: {detail}]"));
                    }
                }
                let cleaned = crate::agent::engine::strip_raw_tool_call_blocks(&res.final_response);
                let body = if cleaned.trim().is_empty()
                    && matches!(
                        res.status,
                        AgentStatus::MaxSteps | AgentStatus::Stuck | AgentStatus::IdleTimeout
                    ) {
                    summarize_partial_steps(&res.steps)
                } else if matches!(
                    res.status,
                    AgentStatus::MaxSteps | AgentStatus::Stuck | AgentStatus::IdleTimeout
                ) {
                    cleaned
                } else {
                    res.final_response
                };

                let mut summary = if body.trim().is_empty() {
                    headers.join("\n")
                } else {
                    format!("{}\n\n{}", headers.join("\n"), body)
                };
                if saved_for_resume
                    && matches!(
                        res.status,
                        AgentStatus::MaxSteps | AgentStatus::Stuck | AgentStatus::IdleTimeout
                    )
                {
                    summary.push_str(&format!(
                        "\n\n[You can continue this worker with resume_agent(agent_id=\"{subagent_id}\", task=\"...\")]"
                    ));
                }

                let trace = SubagentTrace {
                    subagent_id,
                    mode: mode_str,
                    label: spec.label,
                    resolved_model,
                    fallback_reason,
                    steps_used,
                    max_steps: max_steps_u32,
                    final_status,
                    usage: res.usage,
                    files_changed: files_changed.clone(),
                    steps: res.steps,
                };

                Ok(SubagentOutcome {
                    summary,
                    files_changed,
                    trace: Some(Box::new(trace)),
                })
            }
            Err(err) => {
                if !shell_changed.is_empty() {
                    on_files_changed(&shell_changed);
                }
                let (partial_steps, partial_usage, steps_used) = last_recorder
                    .and_then(|arc| {
                        arc.lock()
                            .ok()
                            .map(|mut guard| std::mem::take(&mut *guard).into_partial_steps())
                    })
                    .unwrap_or_else(|| (Vec::new(), None, 0));
                let pb_usage = partial_usage.as_ref().map(|u| pb::TokenUsage {
                    input_tokens: u.input_tokens,
                    output_tokens: u.output_tokens,
                    cached_tokens: u.cached_tokens,
                    reasoning_tokens: u.reasoning_tokens,
                });
                self.session_bus.publish(pb::SessionEvent {
                    session_id: self.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentStatus(
                        pb::SubagentStatus {
                            run_id: self.run_id.clone(),
                            parent_call_id,
                            subagent_id: subagent_id.clone(),
                            mode: mode_str.clone(),
                            label: spec.label.clone(),
                            phase: pb::SubagentPhase::Failed as i32,
                            resolved_model: resolved_model.clone(),
                            current_step: steps_used,
                            max_steps: max_steps_u32,
                            detail: Some(err.clone()),
                            usage: pb_usage,
                            elapsed_ms,
                        },
                    )),
                });
                let trace = SubagentTrace {
                    subagent_id,
                    mode: mode_str,
                    label: spec.label,
                    resolved_model,
                    fallback_reason,
                    steps_used,
                    max_steps: max_steps_u32,
                    final_status: if cancel.is_cancelled() {
                        "cancelled".into()
                    } else {
                        "failed".into()
                    },
                    usage: partial_usage,
                    files_changed: shell_changed,
                    steps: partial_steps,
                };
                Err(ToolError::SubagentFailed {
                    message: err,
                    trace: Box::new(trace),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cap_subagent_output_enforces_24kib_utf8_safe_head_tail() {
        let small = "hello world";
        let (out, trunc) = cap_subagent_output(small, SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
        assert_eq!(out, small);
        assert!(!trunc);

        let big = format!("HEAD-한글-{}", "가".repeat(12_000));
        assert!(big.len() > SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
        let (capped, trunc) = cap_subagent_output(&big, SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
        assert!(trunc);
        assert!(capped.starts_with("HEAD-한글-"));
        assert!(capped.contains("... [truncated "));
        assert!(capped.len() <= SUBAGENT_CHILD_OUTPUT_MAX_BYTES);
    }

    #[test]
    fn partial_recorder_marks_unfinished_parallel_slot_cancelled_not_empty_tool() {
        let mut rec = SubagentTraceRecorder::default();
        rec.record_step_started(1);
        rec.record_tool_started(1, 0, "read_file", &serde_json::json!({"path": "a.rs"}));
        rec.record_tool_started(1, 1, "read_file", &serde_json::json!({"path": "b.rs"}));
        // Only index 1 finishes before cancellation; index 0 remains unfinished.
        rec.record_tool_finished(
            1,
            1,
            "read_file",
            true,
            "File: b.rs (lines 1..=2 of 2)\n1 | a\n2 | b",
            5,
        );
        let (steps, _, _) = rec.into_partial_steps();
        let trace = SubagentTrace {
            subagent_id: "sub_cancel".into(),
            mode: "explore".into(),
            label: "Cancel".into(),
            resolved_model: "gemini/flash".into(),
            fallback_reason: None,
            steps_used: 1,
            max_steps: 8,
            final_status: "cancelled".into(),
            usage: None,
            files_changed: vec![],
            steps,
        };
        let pb_trace = build_pb_subagent_trace(&trace, "s1_c0", false);
        assert_eq!(pb_trace.children.len(), 2);
        assert_eq!(pb_trace.children[0].tool_name, "read_file");
        assert!(pb_trace.children[0].cancelled);
        assert_eq!(pb_trace.children[0].summary.as_deref(), Some("cancelled"));
        assert_eq!(pb_trace.children[1].tool_name, "read_file");
        assert!(!pb_trace.children[1].cancelled);
        assert_eq!(
            pb_trace.children[1].summary.as_deref(),
            Some("2 lines (of 2)")
        );
    }

    #[test]
    fn build_pb_subagent_trace_caps_oversized_thoughts_within_256kib() {
        let trace = SubagentTrace {
            subagent_id: "sub_th".into(),
            mode: "explore".into(),
            label: "Big thoughts".into(),
            resolved_model: "gemini/flash".into(),
            fallback_reason: None,
            steps_used: 2,
            max_steps: 8,
            final_status: "completed".into(),
            usage: None,
            files_changed: vec![],
            steps: vec![
                AgentStepRecord {
                    step: 1,
                    thought: StepThought::from_blocks_and_tokens(
                        vec![ThoughtBlock::plain("a".repeat(200 * 1024))],
                        Some(500),
                    ),
                    ..AgentStepRecord::default()
                },
                AgentStepRecord {
                    step: 2,
                    thought: StepThought::from_blocks_and_tokens(
                        vec![ThoughtBlock::plain("b".repeat(100 * 1024))],
                        Some(300),
                    ),
                    ..AgentStepRecord::default()
                },
            ],
        };
        let pb_trace = build_pb_subagent_trace(&trace, "s1_c0", false);
        let th0 = pb_trace.thoughts[0].thought.as_ref().unwrap();
        assert_eq!(th0.status, pb::ThoughtStatus::Pruned as i32);
        assert!(th0.blocks.is_empty());
        let th1 = pb_trace.thoughts[1].thought.as_ref().unwrap();
        assert_eq!(th1.status, pb::ThoughtStatus::Available as i32);
        assert!(!th1.blocks.is_empty());
    }

    #[test]
    fn build_pb_subagent_trace_enforces_256kib_cap_and_preserves_errors_and_summaries() {
        let mut steps = Vec::new();
        for s in 1..=14 {
            steps.push(AgentStepRecord {
                step: s,
                model_response: String::new(),
                thought: Some(
                    StepThought::from_blocks_and_tokens(
                        vec![ThoughtBlock::plain("secret reasoning")],
                        Some(50),
                    )
                    .unwrap(),
                ),
                timing: Default::default(),
                usage: None,
                tool_calls: vec![ToolCallRequest {
                    call_id: Some(format!("s{s}_c0")),
                    tool: if s == 14 { "run_shell" } else { "read_file" }.into(),
                    args: serde_json::json!({"path": format!("src/f{s}.rs")}),
                }],
                observations: vec![ToolOutput {
                    call_id: Some(format!("s{s}_c0")),
                    tool: if s == 14 { "run_shell" } else { "read_file" }.into(),
                    ok: s != 14,
                    output: if s == 14 {
                        "exit_code: 101\ntest failed".into()
                    } else {
                        "x".repeat(23 * 1024)
                    },
                    artifacts: vec![],
                    elapsed_ms: 10,
                    subagent_trace: None,
                }],
                notes: vec![],
            });
        }
        let trace = SubagentTrace {
            subagent_id: "sub_cap".into(),
            mode: "verify".into(),
            label: "Cap test".into(),
            resolved_model: "gemini/flash".into(),
            fallback_reason: None,
            steps_used: 14,
            max_steps: 16,
            final_status: "completed".into(),
            usage: None,
            files_changed: vec![],
            steps,
        };
        let pb_trace = build_pb_subagent_trace(&trace, "s1_c0", true);
        assert_eq!(pb_trace.children.len(), 14);
        // Oldest read_file outputs were pruned to stay within 256 KiB
        assert!(pb_trace.children[0].pruned);
        assert!(pb_trace.children[0].output.is_empty());
        assert!(pb_trace.children[0].summary.is_some());
        // Error run_shell output is preserved
        let last = pb_trace.children.last().unwrap();
        assert!(!last.ok);
        assert!(last.output.contains("test failed"));
        // temp_chat == true strips thought blocks to TempStatsOnly
        assert_eq!(
            pb_trace.thoughts[0].thought.as_ref().unwrap().status,
            pb::ThoughtStatus::TempStatsOnly as i32
        );
        assert!(pb_trace.thoughts[0]
            .thought
            .as_ref()
            .unwrap()
            .blocks
            .is_empty());
    }

    #[test]
    fn default_max_steps_and_partial_step_summary() {
        assert_eq!(SubagentMode::Explore.default_max_steps(), 24);
        assert_eq!(SubagentMode::Review.default_max_steps(), 20);
        assert_eq!(SubagentMode::Verify.default_max_steps(), 20);
        assert_eq!(SubagentMode::Edit.default_max_steps(), 40);

        let steps = vec![AgentStepRecord {
            step: 1,
            model_response: "Investigated src/lib.rs\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/lib.rs\"}}]}\n```".into(),
            ..AgentStepRecord::default()
        }];
        assert_eq!(summarize_partial_steps(&steps), "Investigated src/lib.rs");

        // When model_response is empty/JSON-only, extract successful observations instead of discarding them.
        let with_obs = vec![AgentStepRecord {
            step: 1,
            model_response: "```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/auth.rs\"}}]}\n```".into(),
            tool_calls: vec![ToolCallRequest {
                call_id: Some("s1_c0".into()),
                tool: "read_file".into(),
                args: serde_json::json!({"path": "src/auth.rs"}),
            }],
            observations: vec![ToolOutput {
                call_id: Some("s1_c0".into()),
                tool: "read_file".into(),
                ok: true,
                output: "fn verify_token() { /* line 42 */ }".into(),
                artifacts: vec![],
                elapsed_ms: 5,
                subagent_trace: None,
            }],
            ..AgentStepRecord::default()
        }];
        let summary = summarize_partial_steps(&with_obs);
        assert!(summary.contains("step 1 · read_file(src/auth.rs):"));
        assert!(summary.contains("fn verify_token()"));
        assert!(!summary.contains("tool_calls"));

        let tool_only = vec![AgentStepRecord {
            step: 1,
            tool_calls: vec![ToolCallRequest {
                call_id: Some("s1_c0".into()),
                tool: "read_file".into(),
                args: serde_json::json!({"path": "a.rs"}),
            }],
            ..AgentStepRecord::default()
        }];
        assert!(summarize_partial_steps(&tool_only).contains("read_file"));
    }
}
