use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::sandbox::{
    self,
    policy::{ApprovalMode, ExecutionPolicy, ShellCommandRules},
    shell_parse::strip_leading_env_assignments,
    shell_policy::{command_prefix_matches, CompiledShellRules},
};

use super::cancel::CancelToken;
use super::events::ToolCallRequest;

/// Per-call authorization decision used by [`ToolApprovalPolicy`].
///
/// Designed so saved/user-defined permission rules can selectively auto-allow or deny
/// specific tools and argument patterns while still falling back to interactive batch `Y/N`
/// confirmation for unapproved calls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PermissionDecision {
    Allow,
    #[default]
    Ask,
    Deny {
        #[serde(default)]
        reason: String,
    },
}

/// Argument predicate attached to a [`ToolPermissionRule`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolArgMatcher {
    #[default]
    Any,
    PathPrefix {
        prefix: String,
    },
    CommandPrefix {
        prefix: String,
    },
    UrlHost {
        host: String,
    },
    FieldEquals {
        field: String,
        value: Value,
    },
    /// Matches `spawn_agent` calls whose `mode` is strictly read-only (`explore` or `review`),
    /// or `resume_agent` calls whose saved `agent_id` resolves to a read-only mode.
    SubagentReadOnly,
}

pub type SubagentModeLookup = dyn Fn(&str) -> Option<crate::tools::SubagentMode> + Send + Sync;

impl ToolArgMatcher {
    pub fn matches(&self, args: &Value) -> bool {
        self.matches_with_lookup(args, None)
    }

    pub fn matches_with_lookup(
        &self,
        args: &Value,
        subagent_lookup: Option<&SubagentModeLookup>,
    ) -> bool {
        match self {
            Self::Any => true,
            Self::PathPrefix { prefix } => {
                let Some(normalized) = normalize_match_path(prefix) else {
                    return false;
                };
                args.get("path")
                    .or_else(|| args.get("dir"))
                    .and_then(Value::as_str)
                    .and_then(normalize_match_path)
                    .is_some_and(|candidate| {
                        has_root_or_prefix(&candidate) == has_root_or_prefix(&normalized)
                            && candidate.starts_with(&normalized)
                    })
            }
            Self::CommandPrefix { prefix } => args
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|cmd| {
                    !contains_shell_metachar(cmd) && command_prefix_matches(cmd, prefix)
                }),
            Self::UrlHost { host } => args
                .get("url")
                .and_then(Value::as_str)
                .and_then(|raw| crate::url_lite::Url::parse(raw).ok())
                .and_then(|url| url.host_str().map(str::to_owned))
                .is_some_and(|actual| actual.eq_ignore_ascii_case(host.trim())),
            Self::FieldEquals { field, value } => args.get(field) == Some(value),
            Self::SubagentReadOnly => {
                if let Some(mode) = crate::tools::SubagentMode::parse_from_json(args) {
                    return mode.is_read_only();
                }
                if let (Some(lookup), Some(agent_id)) = (
                    subagent_lookup,
                    args.get("agent_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                ) {
                    return lookup(agent_id).is_some_and(crate::tools::SubagentMode::is_read_only);
                }
                false
            }
        }
    }
}

/// Declarative rule matching a tool name (or `"*"`) and argument predicate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPermissionRule {
    pub tool: String,
    #[serde(default)]
    pub matcher: ToolArgMatcher,
    pub decision: PermissionDecision,
}

impl ToolPermissionRule {
    pub fn matches(&self, call: &ToolCallRequest) -> bool {
        self.matches_with_lookup(call, None)
    }

    pub fn matches_with_lookup(
        &self,
        call: &ToolCallRequest,
        subagent_lookup: Option<&SubagentModeLookup>,
    ) -> bool {
        if self.tool != "*" && self.tool != call.tool {
            return false;
        }
        if matches!(self.decision, PermissionDecision::Deny { .. }) {
            if let ToolArgMatcher::CommandPrefix { prefix } = &self.matcher {
                return call
                    .args
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|cmd| command_any_segment_matches_prefix(cmd, prefix));
            }
        }
        self.matcher
            .matches_with_lookup(&call.args, subagent_lookup)
    }
}

/// Policy governing whether tool batches auto-execute, prompt for `Y/N`, or deny.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolApprovalPolicy {
    pub default_decision: PermissionDecision,
    #[serde(default)]
    pub bypass_all: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ToolPermissionRule>,
    #[serde(default)]
    pub shell_rules: ShellCommandRules,
}

impl Default for ToolApprovalPolicy {
    fn default() -> Self {
        Self::auto()
    }
}

impl ToolApprovalPolicy {
    /// Auto-approve all tool calls (`--yolo` or internal non-interactive harness defaults).
    pub fn auto() -> Self {
        Self {
            default_decision: PermissionDecision::Allow,
            bypass_all: true,
            rules: Vec::new(),
            shell_rules: ShellCommandRules::default(),
        }
    }

    /// Require explicit batch `Y/N` confirmation before executing tool calls.
    pub fn ask_all() -> Self {
        Self {
            default_decision: PermissionDecision::Ask,
            bypass_all: false,
            rules: Vec::new(),
            shell_rules: ShellCommandRules::default(),
        }
    }

    /// Build a [`ToolApprovalPolicy`] from an [`ExecutionPolicy`].
    pub fn from_execution_policy(policy: &ExecutionPolicy) -> Self {
        if policy.is_yolo() || policy.approval.mode == ApprovalMode::BypassAll {
            return Self {
                default_decision: PermissionDecision::Allow,
                bypass_all: true,
                rules: Vec::new(),
                shell_rules: policy.approval.shell_rules.clone(),
            };
        }

        let mut rules = Vec::new();
        // Explicitly deny any built-in tool whose pack is disabled so live policy
        // updates (e.g. `/permissions -shell` or `ExecutionPolicy::chat()`) block
        // tools immediately even when the turn's ToolRegistry was built earlier.
        for spec in crate::tools::catalog::BUILTIN_SPECS {
            if !policy.has_pack(spec.pack.as_str()) {
                rules.push(ToolPermissionRule {
                    tool: spec.name.to_owned(),
                    matcher: ToolArgMatcher::Any,
                    decision: PermissionDecision::Deny {
                        reason: format!(
                            "tool '{}' is disabled by current policy (pack '{}' disabled)",
                            spec.name,
                            spec.pack.as_str()
                        ),
                    },
                });
            }
        }

        let mut allow_tool = |tool: &str| {
            if !rules.iter().any(|r: &ToolPermissionRule| r.tool == tool) {
                rules.push(ToolPermissionRule {
                    tool: tool.to_owned(),
                    matcher: ToolArgMatcher::Any,
                    decision: PermissionDecision::Allow,
                });
            }
        };

        for pack in &policy.approval.auto_approve_packs {
            if !policy.has_pack(pack) {
                continue;
            }
            for tool in crate::tools::catalog::tool_names_for_pack(pack) {
                allow_tool(tool);
            }
        }

        if policy.approval.mode == ApprovalMode::AutoInSandbox {
            for tool in crate::tools::catalog::auto_in_sandbox_tools() {
                if crate::tools::catalog::find_spec(tool)
                    .is_some_and(|spec| policy.has_pack(spec.pack.as_str()))
                {
                    allow_tool(tool);
                }
            }
        }

        // Read-only `spawn_agent` / `resume_agent` (`explore` / `review`) is strictly non-mutating
        // (`SandboxMode::ReadOnly`, no fs_edit/shell, no browser_control/save_note).
        // Auto-approve it whenever `delegate` is enabled and `fs_read` is auto-approved so parallel
        // read-only workers do not trigger redundant double-approval prompts under AskAll.
        if policy.has_pack(crate::core::model::PACK_DELEGATE)
            && policy.is_pack_auto_approved(crate::core::model::PACK_FS_READ)
        {
            for delegate_tool in [
                crate::tools::catalog::SPAWN_AGENT.name,
                crate::tools::catalog::RESUME_AGENT.name,
            ] {
                if !rules.iter().any(|r| r.tool == delegate_tool) {
                    rules.push(ToolPermissionRule {
                        tool: delegate_tool.to_owned(),
                        matcher: ToolArgMatcher::SubagentReadOnly,
                        decision: PermissionDecision::Allow,
                    });
                }
            }
        }

        let default_decision = match policy.approval.mode {
            ApprovalMode::NeverAsk => PermissionDecision::Deny {
                reason: "denied by ApprovalMode::NeverAsk (interactive approval disabled)".into(),
            },
            ApprovalMode::AskAll | ApprovalMode::AutoInSandbox => PermissionDecision::Ask,
            ApprovalMode::BypassAll => PermissionDecision::Allow,
        };

        Self {
            default_decision,
            bypass_all: false,
            rules,
            shell_rules: policy.approval.shell_rules.clone(),
        }
    }

    pub fn evaluate_call(&self, call: &ToolCallRequest) -> PermissionDecision {
        let compiled = CompiledShellRules::new(self.shell_rules.clone());
        self.evaluate_call_with_compiled(call, &compiled, None)
    }

    fn evaluate_call_with_compiled(
        &self,
        call: &ToolCallRequest,
        compiled: &CompiledShellRules,
        subagent_lookup: Option<&SubagentModeLookup>,
    ) -> PermissionDecision {
        if self.bypass_all {
            return PermissionDecision::Allow;
        }
        let matched_rule = self
            .rules
            .iter()
            .find(|rule| rule.matches_with_lookup(call, subagent_lookup))
            .map(|rule| rule.decision.clone());

        if sandbox::is_shell_command_tool(&call.tool) {
            if let Some(cmd) = call.args.get("command").and_then(Value::as_str) {
                let rule_allows = matches!(matched_rule, Some(PermissionDecision::Allow));
                if let Some(deny @ PermissionDecision::Deny { .. }) = matched_rule {
                    let shell_decision =
                        sandbox::evaluate_shell_command(cmd, compiled, false, false);
                    return match shell_decision {
                        PermissionDecision::Deny { .. } => shell_decision,
                        _ => deny,
                    };
                }
                let decision =
                    sandbox::evaluate_shell_command(cmd, compiled, self.bypass_all, rule_allows);
                return match decision {
                    PermissionDecision::Ask
                        if matches!(self.default_decision, PermissionDecision::Deny { .. }) =>
                    {
                        self.default_decision.clone()
                    }
                    other => other,
                };
            }
        }
        if let Some(decision) = matched_rule {
            return decision;
        }
        self.default_decision.clone()
    }

    /// Evaluate every call in a step batch. All `Ask` calls are collected into one batch so the
    /// user reviews and approves or rejects them together in a single `Y/N` decision.
    pub fn evaluate_batch(&self, calls: &[ToolCallRequest]) -> BatchApprovalPlan {
        let compiled = CompiledShellRules::new(self.shell_rules.clone());
        self.evaluate_batch_with_compiled(calls, &compiled, None)
    }

    fn evaluate_batch_with_compiled(
        &self,
        calls: &[ToolCallRequest],
        compiled: &CompiledShellRules,
        subagent_lookup: Option<&SubagentModeLookup>,
    ) -> BatchApprovalPlan {
        let decisions: Vec<PermissionDecision> = calls
            .iter()
            .map(|call| self.evaluate_call_with_compiled(call, compiled, subagent_lookup))
            .collect();
        let prompt_indices: Vec<usize> = decisions
            .iter()
            .enumerate()
            .filter_map(|(idx, d)| matches!(d, PermissionDecision::Ask).then_some(idx))
            .collect();
        BatchApprovalPlan {
            decisions,
            prompt_indices,
        }
    }
}

struct RuntimePolicyState {
    policy: ToolApprovalPolicy,
    compiled_shell_rules: CompiledShellRules,
    subagent_lookup: Option<Arc<SubagentModeLookup>>,
}

impl std::fmt::Debug for RuntimePolicyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimePolicyState")
            .field("policy", &self.policy)
            .field("compiled_shell_rules", &self.compiled_shell_rules)
            .field("has_subagent_lookup", &self.subagent_lookup.is_some())
            .finish()
    }
}

/// Thread-safe runtime handle to [`ToolApprovalPolicy`] shared across an agent run,
/// its supervisor (`RunControl`), and spawned worker sub-agents.
///
/// Pre-compiles `shell_rules` regexes once and allows atomic runtime updates when the
/// user approves a shell command with `[A] Always`.
#[derive(Debug, Clone)]
pub struct SharedApprovalPolicy {
    inner: Arc<RwLock<RuntimePolicyState>>,
}

impl Default for SharedApprovalPolicy {
    fn default() -> Self {
        Self::new(ToolApprovalPolicy::auto())
    }
}

impl From<ToolApprovalPolicy> for SharedApprovalPolicy {
    fn from(policy: ToolApprovalPolicy) -> Self {
        Self::new(policy)
    }
}

impl SharedApprovalPolicy {
    pub fn new(policy: ToolApprovalPolicy) -> Self {
        let compiled_shell_rules = CompiledShellRules::new(policy.shell_rules.clone());
        Self {
            inner: Arc::new(RwLock::new(RuntimePolicyState {
                policy,
                compiled_shell_rules,
                subagent_lookup: None,
            })),
        }
    }

    pub fn set_subagent_lookup(&self, lookup: Option<Arc<SubagentModeLookup>>) {
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        state.subagent_lookup = lookup;
    }

    pub fn evaluate_batch(&self, calls: &[ToolCallRequest]) -> BatchApprovalPlan {
        let state = self.inner.read().unwrap_or_else(|e| e.into_inner());
        state.policy.evaluate_batch_with_compiled(
            calls,
            &state.compiled_shell_rules,
            state.subagent_lookup.as_deref(),
        )
    }

    /// Replace the active approval policy atomically (e.g. live `/mode yolo` or `/sandbox` change).
    pub fn replace(&self, policy: ToolApprovalPolicy) {
        let compiled_shell_rules = CompiledShellRules::new(policy.shell_rules.clone());
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        state.policy = policy;
        state.compiled_shell_rules = compiled_shell_rules;
    }

    /// Add `remember_shell_allow` prefixes at runtime, ignoring empty entries, duplicates,
    /// and any entry conflicting with `shell_rules.deny`.
    pub fn remember_shell_allow(&self, prefixes: &[String]) -> Vec<String> {
        if prefixes.is_empty() {
            return Vec::new();
        }
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let added = state.compiled_shell_rules.add_allow_prefixes(prefixes);
        if !added.is_empty() {
            state.policy.shell_rules = state.compiled_shell_rules.raw().clone();
        }
        added
    }

    pub fn snapshot(&self) -> ToolApprovalPolicy {
        self.inner
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .clone()
    }

    /// Auto-allow the specified tool names for the remainder of this run/session.
    pub fn allow_tools(&self, tools: &[String]) {
        if tools.is_empty() {
            return;
        }
        let mut state = self.inner.write().unwrap_or_else(|e| e.into_inner());
        for tool in tools {
            if tool.trim().is_empty() {
                continue;
            }
            let already = state.policy.rules.iter().any(|r| {
                r.tool == *tool
                    && matches!(r.matcher, ToolArgMatcher::Any)
                    && matches!(r.decision, PermissionDecision::Allow)
            });
            if !already {
                state.policy.rules.push(ToolPermissionRule {
                    tool: tool.clone(),
                    matcher: ToolArgMatcher::Any,
                    decision: PermissionDecision::Allow,
                });
            }
        }
    }
}

/// Resolution outcome for a pending tool approval batch, supporting both uniform
/// batch approval and per-position selective approval in `BatchApprovalPlan::prompt_indices` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalOutcome {
    pub default_approved: bool,
    /// Per-call decisions in exact `BatchApprovalPlan::prompt_indices` order.
    pub per_position: Vec<bool>,
}

impl ApprovalOutcome {
    pub fn uniform(approved: bool) -> Self {
        Self {
            default_approved: approved,
            per_position: Vec::new(),
        }
    }

    pub fn is_position_approved(&self, prompt_position: usize) -> bool {
        self.per_position
            .get(prompt_position)
            .copied()
            .unwrap_or(self.default_approved)
    }

    pub fn any_approved(&self) -> bool {
        if self.per_position.is_empty() {
            self.default_approved
        } else {
            self.per_position.iter().any(|&v| v)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchApprovalPlan {
    pub decisions: Vec<PermissionDecision>,
    pub prompt_indices: Vec<usize>,
}

impl BatchApprovalPlan {
    pub fn needs_user_approval(&self) -> bool {
        !self.prompt_indices.is_empty()
    }

    pub fn prompt_calls(&self, calls: &[ToolCallRequest]) -> Vec<ToolCallRequest> {
        self.prompt_indices
            .iter()
            .filter_map(|&idx| calls.get(idx).cloned())
            .collect()
    }
}

#[derive(Debug, Default)]
struct GateState {
    /// `None` = pending user decision, `Some(outcome)` = resolved.
    entries: HashMap<String, Option<ApprovalOutcome>>,
}

/// RAII guard returned by [`ToolApprovalGate::register_guard`].
/// Removes an unresolved `approval_id` on drop (e.g. panic or early return).
#[derive(Debug)]
pub struct ApprovalGuard {
    gate: ToolApprovalGate,
    approval_id: String,
}

impl Drop for ApprovalGuard {
    fn drop(&mut self) {
        self.gate.unregister(&self.approval_id);
    }
}

/// Thread-safe coordinator between blocking agent workers waiting for batch tool approval
/// and UI/RPC callers submitting `Y/N` decisions or cancellation.
///
/// Keyed by unique `approval_id` so concurrent sub-agents never overwrite one another.
#[derive(Debug, Clone, Default)]
pub struct ToolApprovalGate {
    inner: Arc<(Mutex<GateState>, Condvar)>,
}

impl ToolApprovalGate {
    /// Register an approval request BEFORE emitting the `ToolApprovalRequested` event
    /// so a fast responder cannot observe the event before `approval_id` is registered.
    pub fn register(&self, approval_id: &str) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.insert(approval_id.to_owned(), None);
        cvar.notify_all();
    }

    /// Register an approval request and return an RAII guard that removes it on drop.
    #[must_use]
    pub fn register_guard(&self, approval_id: &str) -> ApprovalGuard {
        self.register(approval_id);
        ApprovalGuard {
            gate: self.clone(),
            approval_id: approval_id.to_owned(),
        }
    }

    pub fn unregister(&self, approval_id: &str) {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        if state.entries.remove(approval_id).is_some() {
            cvar.notify_all();
        }
    }

    pub fn pending_count(&self) -> usize {
        let (lock, _) = &*self.inner;
        let state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.entries.values().filter(|v| v.is_none()).count()
    }

    /// Block until `approval_id` is resolved with `Some(true|false)` or `None` if cancelled
    /// or unregistered.
    pub fn wait(&self, approval_id: &str, cancel: &CancelToken) -> Option<bool> {
        self.wait_outcome(approval_id, cancel)
            .map(|o| o.any_approved())
    }

    /// Block until `approval_id` is resolved with a full [`ApprovalOutcome`] or `None` if cancelled.
    pub fn wait_outcome(&self, approval_id: &str, cancel: &CancelToken) -> Option<ApprovalOutcome> {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match state.entries.get(approval_id).cloned() {
                Some(Some(outcome)) => {
                    state.entries.remove(approval_id);
                    return Some(outcome);
                }
                None => return None,
                Some(None) => {}
            }
            if cancel.is_cancelled() {
                state.entries.remove(approval_id);
                return None;
            }
            let (guard, _) = cvar
                .wait_timeout(state, Duration::from_millis(25))
                .unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
    }

    /// Deliver a user decision (`approved = true/false`) for a pending `approval_id`.
    /// Returns `true` if the `approval_id` was currently pending.
    pub fn resolve(&self, approval_id: &str, approved: bool) -> bool {
        self.resolve_with(approval_id, approved, || {})
    }

    /// Atomically validate that `approval_id` is pending, run `on_valid_resolve` BEFORE waking
    /// waiting workers (e.g. updating shared runtime policy), and record the decision.
    pub fn resolve_with(
        &self,
        approval_id: &str,
        approved: bool,
        on_valid_resolve: impl FnOnce(),
    ) -> bool {
        self.resolve_outcome_with(
            approval_id,
            ApprovalOutcome::uniform(approved),
            on_valid_resolve,
        )
    }

    /// Atomically resolve `approval_id` with per-call approval granularity.
    pub fn resolve_outcome_with(
        &self,
        approval_id: &str,
        outcome: ApprovalOutcome,
        on_valid_resolve: impl FnOnce(),
    ) -> bool {
        let (lock, cvar) = &*self.inner;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = state.entries.get_mut(approval_id) else {
            return false;
        };
        if slot.is_some() {
            return false;
        }
        on_valid_resolve();
        *slot = Some(outcome);
        cvar.notify_all();
        true
    }

    /// Wake all threads waiting on tool approval (e.g. immediately upon cancellation).
    pub fn wake_all(&self) {
        let (lock, cvar) = &*self.inner;
        let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        cvar.notify_all();
    }
}

fn has_root_or_prefix(path: &Path) -> bool {
    matches!(
        path.components().next(),
        Some(Component::Prefix(_) | Component::RootDir)
    )
}

fn normalize_match_path(raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut components: Vec<Component<'_>> = Vec::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                components.push(comp);
            }
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                _ => return None,
            },
        }
    }
    let mut out = PathBuf::new();
    for comp in components {
        out.push(comp.as_os_str());
    }
    Some(out)
}

fn contains_shell_metachar(cmd: &str) -> bool {
    cmd.bytes()
        .any(|b| matches!(b, b';' | b'&' | b'|' | b'`' | b'\n' | b'\r' | b'<' | b'>'))
        || cmd.contains("$(")
        || cmd.contains("${")
}

fn command_any_segment_matches_prefix(cmd: &str, prefix: &str) -> bool {
    cmd.split(|ch| {
        matches!(
            ch,
            ';' | '&' | '|' | '\n' | '\r' | '(' | ')' | '`' | '{' | '}'
        )
    })
    .any(|segment| {
        command_prefix_matches(segment, prefix)
            || command_prefix_matches(strip_leading_env_assignments(segment), prefix)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(tool: &str) -> ToolCallRequest {
        ToolCallRequest {
            call_id: None,
            tool: tool.to_owned(),
            args: json!({}),
        }
    }

    #[test]
    fn from_execution_policy_auto_in_sandbox_and_ask_all_work() {
        let ask_policy = ToolApprovalPolicy::from_execution_policy(&ExecutionPolicy::strict());

        // Read tools auto-approve via auto_approve_packs
        let read_batch = vec![call("read_file"), call("grep_search"), call("code_outline")];
        let plan = ask_policy.evaluate_batch(&read_batch);
        assert!(!plan.needs_user_approval());

        // Edit & shell prompt under strict (AskAll)
        let mixed_batch = vec![call("read_file"), call("edit_file"), call("run_shell")];
        let mixed_plan = ask_policy.evaluate_batch(&mixed_batch);
        assert!(mixed_plan.needs_user_approval());
        assert_eq!(mixed_plan.prompt_indices, vec![1, 2]);
        assert_eq!(mixed_plan.decisions[0], PermissionDecision::Allow);
        assert_eq!(mixed_plan.decisions[1], PermissionDecision::Ask);
        assert_eq!(mixed_plan.decisions[2], PermissionDecision::Ask);

        // Under default_coding (AskAll), only packs in `auto_approve_packs`
        // (`fs_read`, `interact`) auto-approve; `edit_file`, `run_shell`, `start_process`,
        // and `browser_control` prompt for Y/N until explicitly auto-approved.
        let mut default_exec = ExecutionPolicy::default_coding();
        assert_eq!(default_exec.approval.mode, ApprovalMode::AskAll);
        let default_pol = ToolApprovalPolicy::from_execution_policy(&default_exec);
        let def_plan = default_pol.evaluate_batch(&[
            call("read_file"),
            call("edit_file"),
            call("start_process"),
            call("browser_control"),
        ]);
        assert_eq!(def_plan.prompt_indices, vec![1, 2, 3]);
        assert_eq!(def_plan.decisions[0], PermissionDecision::Allow);
        assert_eq!(def_plan.decisions[1], PermissionDecision::Ask);

        // Enabling `auto` for `fs_edit` auto-approves `edit_file`/`write_file` while keeping
        // unapproved packs prompting; disabling it restores Y/N prompts.
        default_exec.set_pack_auto_approved(crate::core::model::PACK_FS_EDIT, true);
        let edit_auto_pol = ToolApprovalPolicy::from_execution_policy(&default_exec);
        let edit_auto_plan = edit_auto_pol.evaluate_batch(&[
            call("read_file"),
            call("edit_file"),
            call("start_process"),
            call("browser_control"),
        ]);
        assert_eq!(edit_auto_plan.prompt_indices, vec![2, 3]);
        assert_eq!(edit_auto_plan.decisions[1], PermissionDecision::Allow);

        default_exec.set_pack_auto_approved(crate::core::model::PACK_FS_EDIT, false);
        let edit_ask_pol = ToolApprovalPolicy::from_execution_policy(&default_exec);
        assert_eq!(
            edit_ask_pol.evaluate_call(&call("edit_file")),
            PermissionDecision::Ask
        );

        // Under explicit AutoInSandbox, in-boundary edit_file & run_shell auto-approve while
        // start_process and browser_control still prompt.
        let mut auto_sandbox_exec = ExecutionPolicy::default_coding();
        auto_sandbox_exec.approval.mode = ApprovalMode::AutoInSandbox;
        let auto_sandbox_pol = ToolApprovalPolicy::from_execution_policy(&auto_sandbox_exec);
        let auto_plan = auto_sandbox_pol.evaluate_batch(&[
            call("read_file"),
            call("edit_file"),
            call("start_process"),
            call("browser_control"),
        ]);
        assert_eq!(auto_plan.prompt_indices, vec![2, 3]);

        // NeverAsk denies unmatched shell commands
        let ci_pol = ToolApprovalPolicy::from_execution_policy(&ExecutionPolicy::ci_headless());
        let shell_call = ToolCallRequest {
            call_id: None,
            tool: "start_process".into(),
            args: json!({"command": "echo hi"}),
        };
        assert!(matches!(
            ci_pol.evaluate_call(&shell_call),
            PermissionDecision::Deny { .. }
        ));
    }

    #[test]
    fn disabled_packs_and_chat_policy_deny_builtin_tools_even_under_auto_in_sandbox() {
        let chat_pol = ToolApprovalPolicy::from_execution_policy(&ExecutionPolicy::chat());
        for tool in [
            "run_shell",
            "edit_file",
            "write_file",
            "web_fetch",
            "spawn_agent",
        ] {
            let req = ToolCallRequest {
                call_id: None,
                tool: tool.into(),
                args: json!({"command": "echo hi"}),
            };
            assert!(
                matches!(
                    chat_pol.evaluate_call(&req),
                    PermissionDecision::Deny { .. }
                ),
                "ExecutionPolicy::chat() must deny {tool}, never auto-approve"
            );
        }

        let mut no_shell_auto = ExecutionPolicy::default_coding();
        no_shell_auto.approval.mode = ApprovalMode::AutoInSandbox;
        no_shell_auto.set_pack(crate::core::model::PACK_SHELL, false);
        no_shell_auto.set_pack(crate::core::model::PACK_FS_EDIT, false);
        let pol = ToolApprovalPolicy::from_execution_policy(&no_shell_auto);
        assert!(matches!(
            pol.evaluate_call(&ToolCallRequest {
                call_id: None,
                tool: "run_shell".into(),
                args: json!({"command": "ls"}),
            }),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            pol.evaluate_call(&ToolCallRequest {
                call_id: None,
                tool: "edit_file".into(),
                args: json!({}),
            }),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            pol.evaluate_call(&ToolCallRequest {
                call_id: None,
                tool: "read_file".into(),
                args: json!({}),
            }),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn readonly_subagent_auto_approves_under_ask_all_while_verify_edit_prompt_and_disabled_denies()
    {
        let spawn = |args: Value| ToolCallRequest {
            call_id: None,
            tool: "spawn_agent".into(),
            args,
        };

        // Under default_coding (AskAll, fs_read auto-approved), explore and review spawn_agent
        // auto-approve without double prompting, while verify/edit still ask.
        let def_pol = ToolApprovalPolicy::from_execution_policy(&ExecutionPolicy::default_coding());
        assert_eq!(
            def_pol.evaluate_call(&spawn(
                json!({"mode": "explore", "label": "Inspect", "task": "Inspect"})
            )),
            PermissionDecision::Allow
        );
        assert_eq!(
            def_pol.evaluate_call(&spawn(
                json!({"mode": "review", "label": "Audit", "task": "Review"})
            )),
            PermissionDecision::Allow
        );
        assert_eq!(
            def_pol.evaluate_call(&spawn(
                json!({"mode": "verify", "label": "Test", "task": "Test"})
            )),
            PermissionDecision::Ask
        );
        assert_eq!(
            def_pol.evaluate_call(&spawn(
                json!({"mode": "edit", "label": "Edit", "task": "Edit"})
            )),
            PermissionDecision::Ask
        );
        // Missing, invalid, or unknown `mode` must fail-closed (never auto-approve).
        assert_eq!(
            def_pol.evaluate_call(&spawn(json!({"task": "Inspect"}))),
            PermissionDecision::Ask
        );
        assert_eq!(
            def_pol.evaluate_call(&spawn(json!({"task": "Inspect", "mode": "VERIFY"}))),
            PermissionDecision::Ask
        );
        assert_eq!(
            def_pol.evaluate_call(&spawn(json!({"task": "Inspect", "mode": 42}))),
            PermissionDecision::Ask
        );

        // Removing fs_read from auto_approve_packs restores Ask even for explore/review subagents.
        let mut manual_read = ExecutionPolicy::default_coding();
        manual_read.set_pack_auto_approved(crate::core::model::PACK_FS_READ, false);
        let manual_pol = ToolApprovalPolicy::from_execution_policy(&manual_read);
        assert_eq!(
            manual_pol.evaluate_call(&spawn(
                json!({"mode": "explore", "label": "Inspect", "task": "Inspect"})
            )),
            PermissionDecision::Ask
        );
        assert_eq!(
            manual_pol.evaluate_call(&spawn(
                json!({"mode": "review", "label": "Review", "task": "Review"})
            )),
            PermissionDecision::Ask
        );

        // Disabling delegate pack strictly denies all spawn_agent modes.
        let mut no_delegate = ExecutionPolicy::default_coding();
        no_delegate.set_pack(crate::core::model::PACK_DELEGATE, false);
        let no_del_pol = ToolApprovalPolicy::from_execution_policy(&no_delegate);
        assert!(matches!(
            no_del_pol.evaluate_call(&spawn(
                json!({"mode": "explore", "label": "Inspect", "task": "Inspect"})
            )),
            PermissionDecision::Deny { .. }
        ));

        // Under ci_headless (NeverAsk), explore/review auto-approve while verify/edit are denied.
        let ci_pol = ToolApprovalPolicy::from_execution_policy(&ExecutionPolicy::ci_headless());
        assert_eq!(
            ci_pol.evaluate_call(&spawn(
                json!({"mode": "explore", "label": "Inspect", "task": "Inspect"})
            )),
            PermissionDecision::Allow
        );
        assert_eq!(
            ci_pol.evaluate_call(&spawn(
                json!({"mode": "review", "label": "Review", "task": "Review"})
            )),
            PermissionDecision::Allow
        );
        assert!(matches!(
            ci_pol.evaluate_call(&spawn(
                json!({"mode": "verify", "label": "Test", "task": "Test"})
            )),
            PermissionDecision::Deny { .. }
        ));
    }

    #[test]
    fn approval_outcome_resolves_by_prompt_position_and_fallback() {
        let selective = ApprovalOutcome {
            default_approved: false,
            per_position: vec![true, false, true],
        };
        assert!(selective.any_approved());
        assert!(selective.is_position_approved(0));
        assert!(!selective.is_position_approved(1));
        assert!(selective.is_position_approved(2));
        assert!(!selective.is_position_approved(3));

        let uniform_allow = ApprovalOutcome::uniform(true);
        assert!(uniform_allow.any_approved());
        assert!(uniform_allow.is_position_approved(0));
        assert!(uniform_allow.is_position_approved(99));

        let uniform_deny = ApprovalOutcome::uniform(false);
        assert!(!uniform_deny.any_approved());
        assert!(!uniform_deny.is_position_approved(0));

        let all_denied_despite_default = ApprovalOutcome {
            default_approved: true,
            per_position: vec![false, false],
        };
        assert!(!all_denied_despite_default.any_approved());
        assert!(!all_denied_despite_default.is_position_approved(0));
        assert!(!all_denied_despite_default.is_position_approved(1));
    }
}
