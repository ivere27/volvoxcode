use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::sandbox::{
    self,
    policy::{ApprovalMode, ExecutionPolicy},
    shell_policy::CompiledShellRules,
};
use crate::core::model::PACK_FS_READ;
use crate::rpc::pb;
use crate::tools::{catalog, BuiltinPack, SubagentMode, ToolPack};

use super::cancel::CancelToken;
use super::events::ToolCallRequest;

/// Per-call authorization decision produced by [`evaluate_tool_call`].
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

pub type SubagentModeLookup = dyn Fn(&str) -> Option<SubagentMode> + Send + Sync;

/// Execution scope for a [`LivePolicy`] view.
///
/// Main agent views evaluate the root policy directly; subagent views share the
/// exact same root lock and dynamically apply `attenuate_for_subagent(mode)`
/// on every evaluation and sandbox check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PolicyScope {
    Main,
    Subagent(SubagentMode),
}

impl PolicyScope {
    pub fn excluded_tools(self) -> &'static [&'static str] {
        match self {
            Self::Main => &[],
            Self::Subagent(mode) => ExecutionPolicy::excluded_tools_for_subagent(mode),
        }
    }

    pub const fn subagent_mode(self) -> Option<SubagentMode> {
        match self {
            Self::Main => None,
            Self::Subagent(mode) => Some(mode),
        }
    }
}

struct RootPolicyState {
    policy: ExecutionPolicy,
    compiled_shell: CompiledShellRules,
    version: u64,
    subagent_lookup: Option<Arc<SubagentModeLookup>>,
}

impl std::fmt::Debug for RootPolicyState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RootPolicyState")
            .field("policy", &self.policy)
            .field("version", &self.version)
            .field("has_subagent_lookup", &self.subagent_lookup.is_some())
            .finish()
    }
}

/// Single live policy handle shared across the main agent, all running subagents,
/// `WorkspaceJail`, `LiveNetworkProxy`, and `InteractionGate`.
///
/// Subagents obtain an O(1) attenuated view via [`LivePolicy::scoped`]. Any update
/// to the root policy via [`LivePolicy::replace_root`] or [`LivePolicy::mutate_root`]
/// is immediately visible to every view and bumps [`LivePolicy::version`].
#[derive(Debug, Clone)]
pub struct LivePolicy {
    root: Arc<RwLock<RootPolicyState>>,
    scope: PolicyScope,
}

impl Default for LivePolicy {
    fn default() -> Self {
        Self::new(ExecutionPolicy::default_coding())
    }
}

impl From<ExecutionPolicy> for LivePolicy {
    fn from(policy: ExecutionPolicy) -> Self {
        Self::new(policy)
    }
}

impl LivePolicy {
    pub fn new(policy: ExecutionPolicy) -> Self {
        let compiled_shell = CompiledShellRules::new(policy.approval.shell_rules.clone());
        Self {
            root: Arc::new(RwLock::new(RootPolicyState {
                policy,
                compiled_shell,
                version: 1,
                subagent_lookup: None,
            })),
            scope: PolicyScope::Main,
        }
    }

    /// O(1) attenuated live view sharing the exact same root lock.
    pub fn scoped(&self, scope: PolicyScope) -> Self {
        Self {
            root: Arc::clone(&self.root),
            scope,
        }
    }

    pub fn scope(&self) -> PolicyScope {
        self.scope
    }

    pub fn version(&self) -> u64 {
        self.root.read().unwrap_or_else(|e| e.into_inner()).version
    }

    /// Returns the effective policy for this scope (attenuated if `Subagent`).
    pub fn effective(&self) -> ExecutionPolicy {
        let guard = self.root.read().unwrap_or_else(|e| e.into_inner());
        match self.scope {
            PolicyScope::Main => guard.policy.clone(),
            PolicyScope::Subagent(mode) => guard.policy.attenuate_for_subagent(mode),
        }
    }

    /// Unattenuated session root snapshot (for persistence / auth guards).
    pub fn root_snapshot(&self) -> ExecutionPolicy {
        self.root
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .policy
            .clone()
    }

    pub fn has_pack(&self, pack: &str) -> bool {
        self.effective().has_pack(pack)
    }

    pub fn set_subagent_lookup(&self, lookup: Option<Arc<SubagentModeLookup>>) {
        let mut guard = self.root.write().unwrap_or_else(|e| e.into_inner());
        guard.subagent_lookup = lookup;
    }

    /// Atomically replaces the root policy, recompiles shell rules, and increments `version`.
    /// Immediately visible to main agent AND all running subagent views.
    pub fn replace_root(&self, next: ExecutionPolicy) -> u64 {
        let compiled_shell = CompiledShellRules::new(next.approval.shell_rules.clone());
        let mut guard = self.root.write().unwrap_or_else(|e| e.into_inner());
        guard.policy = next;
        guard.compiled_shell = compiled_shell;
        guard.version = guard.version.wrapping_add(1);
        guard.version
    }

    /// Mutates the root policy in place, recompiles shell rules, and increments `version`.
    pub fn mutate_root<R>(&self, f: impl FnOnce(&mut ExecutionPolicy) -> R) -> R {
        let mut guard = self.root.write().unwrap_or_else(|e| e.into_inner());
        let out = f(&mut guard.policy);
        guard.compiled_shell = CompiledShellRules::new(guard.policy.approval.shell_rules.clone());
        guard.version = guard.version.wrapping_add(1);
        out
    }

    pub fn evaluate_call(&self, call: &ToolCallRequest) -> PermissionDecision {
        let guard = self.root.read().unwrap_or_else(|e| e.into_inner());
        let effective = match self.scope {
            PolicyScope::Main => std::borrow::Cow::Borrowed(&guard.policy),
            PolicyScope::Subagent(mode) => {
                std::borrow::Cow::Owned(guard.policy.attenuate_for_subagent(mode))
            }
        };
        evaluate_tool_call(
            effective.as_ref(),
            &guard.compiled_shell,
            self.scope,
            call,
            guard.subagent_lookup.as_deref(),
        )
    }

    pub fn evaluate_batch(&self, calls: &[ToolCallRequest]) -> BatchApprovalPlan {
        let guard = self.root.read().unwrap_or_else(|e| e.into_inner());
        let effective = match self.scope {
            PolicyScope::Main => std::borrow::Cow::Borrowed(&guard.policy),
            PolicyScope::Subagent(mode) => {
                std::borrow::Cow::Owned(guard.policy.attenuate_for_subagent(mode))
            }
        };
        evaluate_batch(
            effective.as_ref(),
            &guard.compiled_shell,
            self.scope,
            calls,
            guard.subagent_lookup.as_deref(),
        )
    }
}

/// Pure 7-step tool authorization evaluator (first match wins):
/// 1. Subagent scope exclusions (`explore`/`review`/`verify` exclude `browser_control`, `save_note`) -> Deny (even in BypassAll)
/// 2. Enabled pack gate (`enabled_packs`, built-in & `mcp:<server>`) -> Deny (even in BypassAll)
/// 3. Explicit tool deny (`deny_tools`, when `mode != BypassAll`) -> Deny
/// 4. BypassAll (`--yolo`, downgraded to `Ask` for `explore`/`review`) -> Allow
/// 5. Shell command rules (`run_shell`, `start_process`): deny > unsandboxed > ask > allow > fallthrough
/// 6. Explicit auto-approval (`auto_approve_packs`, `auto_approve_tools`, read-only delegate rule) -> Allow
/// 7. Mode default fallback (`Ask` -> Ask, `NeverAsk` -> Deny)
pub fn evaluate_tool_call(
    effective: &ExecutionPolicy,
    compiled_shell: &CompiledShellRules,
    scope: PolicyScope,
    call: &ToolCallRequest,
    subagent_lookup: Option<&SubagentModeLookup>,
) -> PermissionDecision {
    // 1. Subagent scope exclusion (immutable even under BypassAll)
    if scope.excluded_tools().contains(&call.tool.as_str()) {
        return PermissionDecision::Deny {
            reason: format!("tool '{}' is excluded in subagent mode", call.tool),
        };
    }

    // 2. Pack activation gate (immutable even under BypassAll)
    let pack = catalog::pack_for_tool(&call.tool);
    let pack_id = pack.id();
    let pack_enabled = match &pack {
        ToolPack::Builtin(_) => effective.has_pack(pack_id.as_ref()),
        ToolPack::Mcp(_) => effective.has_pack(pack_id.as_ref()) || effective.has_pack("mcp:*"),
        ToolPack::Custom => !effective.capabilities.enabled_packs.is_empty(),
    };
    if !pack_enabled {
        return PermissionDecision::Deny {
            reason: format!(
                "tool '{}' is disabled by current policy (pack '{}' disabled)",
                call.tool, pack_id
            ),
        };
    }

    // 3. Explicit tool deny (`deny_tools`, ignored under BypassAll)
    if effective.approval.mode != ApprovalMode::BypassAll && effective.is_tool_denied(&call.tool) {
        return PermissionDecision::Deny {
            reason: format!("tool '{}' is denied by current policy", call.tool),
        };
    }

    // 4. Full bypass (`--yolo`)
    if effective.approval.mode == ApprovalMode::BypassAll {
        return PermissionDecision::Allow;
    }

    let ask_or_never = || match effective.approval.mode {
        ApprovalMode::NeverAsk => PermissionDecision::Deny {
            reason: "denied by ApprovalMode::NeverAsk (interactive approval disabled)".into(),
        },
        ApprovalMode::Ask => PermissionDecision::Ask,
        ApprovalMode::BypassAll => PermissionDecision::Allow,
    };

    // 5. Shell command rules (`run_shell`, `start_process`)
    if sandbox::is_shell_command_tool(&call.tool) {
        if let Some(cmd) = call.args.get("command").and_then(Value::as_str) {
            let parsed = sandbox::parse_shell_command(cmd);
            if let Some(rule) = compiled_shell.matches_deny(&parsed, cmd) {
                return PermissionDecision::Deny {
                    reason: format!("matched shell deny rule: {rule}"),
                };
            }
            if call.args.get("unsandboxed").and_then(Value::as_bool) == Some(true) {
                if !effective.sandbox.allow_escalation {
                    return PermissionDecision::Deny {
                        reason: "unsandboxed execution is disabled (allow_escalation=false)".into(),
                    };
                }
                if compiled_shell.matches_unsandboxed_allow(&parsed, cmd) {
                    return PermissionDecision::Allow;
                }
                return ask_or_never();
            }
            if compiled_shell.matches_ask(&parsed, cmd).is_some() {
                return ask_or_never();
            }
            if compiled_shell.matches_allow(&parsed, cmd) {
                return PermissionDecision::Allow;
            }
            // Fall through to step 6
        }
    }

    // 6. Explicit auto-approval
    let pack_auto_approved = match &pack {
        ToolPack::Mcp(_) => {
            effective.is_pack_auto_approved(pack_id.as_ref())
                || effective.is_pack_auto_approved("mcp:*")
        }
        _ => effective.is_pack_auto_approved(pack_id.as_ref()),
    };
    if pack_auto_approved {
        return PermissionDecision::Allow;
    }
    if effective.is_tool_auto_approved(&call.tool) {
        return PermissionDecision::Allow;
    }
    if matches!(call.tool.as_str(), "spawn_agent" | "resume_agent")
        && effective.is_pack_auto_approved(PACK_FS_READ)
        && is_read_only_delegate_call(&call.args, subagent_lookup)
    {
        return PermissionDecision::Allow;
    }

    // 7. Mode default fallback
    ask_or_never()
}

pub fn evaluate_batch(
    effective: &ExecutionPolicy,
    compiled_shell: &CompiledShellRules,
    scope: PolicyScope,
    calls: &[ToolCallRequest],
    subagent_lookup: Option<&SubagentModeLookup>,
) -> BatchApprovalPlan {
    let decisions: Vec<PermissionDecision> = calls
        .iter()
        .map(|call| evaluate_tool_call(effective, compiled_shell, scope, call, subagent_lookup))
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

fn is_read_only_delegate_call(args: &Value, subagent_lookup: Option<&SubagentModeLookup>) -> bool {
    if let Some(mode) = SubagentMode::parse_from_json(args) {
        return mode.is_read_only();
    }
    if let (Some(lookup), Some(agent_id)) = (
        subagent_lookup,
        args.get("subagent_id")
            .or_else(|| args.get("agent_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        return lookup(agent_id).is_some_and(SubagentMode::is_read_only);
    }
    false
}

/// Server-driven single source of truth for `[A]` (`Always` / `Session`) prompt hints.
///
/// Rules:
/// - Empty batch or any `UnsandboxedCommand` escalation -> `None`.
/// - All calls are rememberable shell (`run_shell`) with rememberable prefixes -> `ShellPrefix`.
/// - Heterogeneous mix of categories -> `None`.
/// - Homogeneous safe packs (`fs_read`, `fs_edit`, `delegate`, `knowledge`) -> `PackSession`.
/// - Only read-only browser fetch tools (`web_fetch`, `browser_fetch`) -> `ToolSession` (`["web_fetch", "browser_fetch"]`, `"web fetch"`).
/// - Single high-risk / MCP / custom tool -> `ToolSession` (`[tool]`, `tool`).
pub fn compute_always_allow_hint(
    calls: &[pb::ProposedToolCall],
    shell_rules: &sandbox::ShellCommandRules,
) -> Option<pb::AlwaysAllowHint> {
    if calls.is_empty() {
        return None;
    }
    if calls
        .iter()
        .any(|c| c.escalation_kind == pb::EscalationKind::UnsandboxedCommand as i32)
    {
        return None;
    }

    let all_shell = calls
        .iter()
        .all(|c| sandbox::is_rememberable_shell_tool(&c.tool_name));
    if all_shell {
        let mut targets = Vec::new();
        for call in calls {
            let parsed: Value = serde_json::from_str(&call.args_json).ok()?;
            let cmd = parsed.get("command").and_then(Value::as_str)?;
            let prefixes = sandbox::extract_shell_allow_prefixes(cmd, shell_rules);
            if prefixes.is_empty() {
                return None;
            }
            for p in prefixes {
                if !targets.iter().any(|existing| existing == &p) {
                    targets.push(p);
                }
            }
        }
        if targets.is_empty() {
            return None;
        }
        let label = targets.join(", ");
        return Some(pb::AlwaysAllowHint {
            kind: pb::AlwaysAllowKind::ShellPrefix as i32,
            label,
            targets,
        });
    }

    if calls
        .iter()
        .any(|c| sandbox::is_rememberable_shell_tool(&c.tool_name))
    {
        return None;
    }

    let mut unified: Option<(pb::AlwaysAllowKind, Vec<String>, String)> = None;
    for call in calls {
        let candidate = classify_non_shell_hint(&call.tool_name);
        match &unified {
            None => unified = Some(candidate),
            Some(prev) if prev == &candidate => {}
            Some(_) => return None,
        }
    }

    unified.map(|(kind, targets, label)| pb::AlwaysAllowHint {
        kind: kind as i32,
        label,
        targets,
    })
}

fn classify_non_shell_hint(tool_name: &str) -> (pb::AlwaysAllowKind, Vec<String>, String) {
    match tool_name {
        "web_fetch" | "browser_fetch" => (
            pb::AlwaysAllowKind::ToolSession,
            vec!["web_fetch".into(), "browser_fetch".into()],
            "web fetch".into(),
        ),
        _ => match catalog::pack_for_tool(tool_name) {
            ToolPack::Builtin(BuiltinPack::FsRead) => (
                pb::AlwaysAllowKind::PackSession,
                vec![BuiltinPack::FsRead.as_str().into()],
                "read".into(),
            ),
            ToolPack::Builtin(BuiltinPack::FsEdit) => (
                pb::AlwaysAllowKind::PackSession,
                vec![BuiltinPack::FsEdit.as_str().into()],
                "edit".into(),
            ),
            ToolPack::Builtin(BuiltinPack::Delegate) => (
                pb::AlwaysAllowKind::PackSession,
                vec![BuiltinPack::Delegate.as_str().into()],
                "subagent".into(),
            ),
            ToolPack::Builtin(BuiltinPack::Knowledge) => (
                pb::AlwaysAllowKind::PackSession,
                vec![BuiltinPack::Knowledge.as_str().into()],
                "knowledge".into(),
            ),
            _ => (
                pb::AlwaysAllowKind::ToolSession,
                vec![tool_name.to_owned()],
                tool_name.to_owned(),
            ),
        },
    }
}

/// Converts a server-computed [`pb::AlwaysAllowHint`] into a concrete [`pb::PolicyGrant`].
pub fn grant_from_always_allow_hint(hint: &pb::AlwaysAllowHint) -> Option<pb::PolicyGrant> {
    if hint.targets.is_empty() {
        return None;
    }
    match pb::AlwaysAllowKind::try_from(hint.kind).ok()? {
        pb::AlwaysAllowKind::ShellPrefix => Some(pb::PolicyGrant {
            shell_allow: hint.targets.clone(),
            ..Default::default()
        }),
        pb::AlwaysAllowKind::PackSession => Some(pb::PolicyGrant {
            auto_approve_packs: hint.targets.clone(),
            ..Default::default()
        }),
        pb::AlwaysAllowKind::ToolSession => Some(pb::PolicyGrant {
            auto_approve_tools: hint.targets.clone(),
            ..Default::default()
        }),
        pb::AlwaysAllowKind::Unspecified => None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::model::{PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_SHELL};
    use serde_json::json;

    fn call(tool: &str) -> ToolCallRequest {
        ToolCallRequest {
            call_id: None,
            tool: tool.to_owned(),
            args: json!({}),
        }
    }

    fn call_args(tool: &str, args: Value) -> ToolCallRequest {
        ToolCallRequest {
            call_id: None,
            tool: tool.to_owned(),
            args,
        }
    }

    #[test]
    fn seven_step_evaluator_covers_presets_packs_tools_deny_and_mcp() {
        // 1. default_coding (Ask): fs_read & interact auto-approved; edit, shell, browser ask
        let default_live = LivePolicy::new(ExecutionPolicy::default_coding());
        let plan = default_live.evaluate_batch(&[
            call("read_file"),
            call("edit_file"),
            call("run_shell"),
            call("web_fetch"),
            call("browser_control"),
        ]);
        assert_eq!(plan.decisions[0], PermissionDecision::Allow);
        assert_eq!(plan.decisions[1], PermissionDecision::Ask);
        assert_eq!(plan.decisions[2], PermissionDecision::Ask);
        assert_eq!(plan.decisions[3], PermissionDecision::Ask);
        assert_eq!(plan.decisions[4], PermissionDecision::Ask);
        assert_eq!(plan.prompt_indices, vec![1, 2, 3, 4]);

        // 2. auto_in_sandbox preset: explicit auto_approve_packs + auto_approve_tools
        let auto_live = LivePolicy::new(ExecutionPolicy::auto_in_sandbox());
        let auto_plan = auto_live.evaluate_batch(&[
            call("read_file"),
            call("edit_file"),
            call_args("run_shell", json!({"command": "cargo test"})),
            call("web_fetch"),
            call("browser_fetch"),
            call_args("start_process", json!({"command": "npm run dev"})),
            call("browser_control"),
        ]);
        assert_eq!(auto_plan.decisions[0], PermissionDecision::Allow);
        assert_eq!(auto_plan.decisions[1], PermissionDecision::Allow);
        assert_eq!(auto_plan.decisions[2], PermissionDecision::Allow);
        assert_eq!(auto_plan.decisions[3], PermissionDecision::Allow);
        assert_eq!(auto_plan.decisions[4], PermissionDecision::Allow);
        assert_eq!(auto_plan.decisions[5], PermissionDecision::Ask);
        assert_eq!(auto_plan.decisions[6], PermissionDecision::Ask);

        // 3. Explicit deny_tools overrides auto_approve_packs and auto_approve_tools
        let mut with_deny = ExecutionPolicy::auto_in_sandbox();
        with_deny.set_tool_denied("edit_file", true);
        with_deny.set_tool_denied("web_fetch", true);
        let deny_live = LivePolicy::new(with_deny);
        assert!(matches!(
            deny_live.evaluate_call(&call("edit_file")),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            deny_live.evaluate_call(&call("web_fetch")),
            PermissionDecision::Deny { .. }
        ));

        // 4. MCP tool pack gate + auto_approve_packs ("mcp:github") + auto_approve_tools
        let mut mcp_pol = ExecutionPolicy::default_coding();
        assert!(matches!(
            LivePolicy::new(mcp_pol.clone()).evaluate_call(&call("mcp__github__list_issues")),
            PermissionDecision::Deny { .. }
        ));
        mcp_pol.set_pack("mcp:github", true);
        assert_eq!(
            LivePolicy::new(mcp_pol.clone()).evaluate_call(&call("mcp__github__list_issues")),
            PermissionDecision::Ask
        );
        mcp_pol.set_tool_auto_approved("mcp__github__list_issues", true);
        assert_eq!(
            LivePolicy::new(mcp_pol.clone()).evaluate_call(&call("mcp__github__list_issues")),
            PermissionDecision::Allow
        );
        assert_eq!(
            LivePolicy::new(mcp_pol.clone()).evaluate_call(&call("mcp__github__create_issue")),
            PermissionDecision::Ask
        );
        mcp_pol.set_pack_auto_approved("mcp:github", true);
        assert_eq!(
            LivePolicy::new(mcp_pol).evaluate_call(&call("mcp__github__create_issue")),
            PermissionDecision::Allow
        );

        // 5. ci_headless (NeverAsk) denies unapproved calls
        let ci_live = LivePolicy::new(ExecutionPolicy::ci_headless());
        assert_eq!(
            ci_live.evaluate_call(&call("read_file")),
            PermissionDecision::Allow
        );
        assert!(matches!(
            ci_live.evaluate_call(&call("edit_file")),
            PermissionDecision::Deny { .. }
        ));
    }

    #[test]
    fn live_scoped_subagent_view_tracks_parent_relaxation_and_tightening() {
        let parent = LivePolicy::new(ExecutionPolicy::default_coding());
        let explore = parent.scoped(PolicyScope::Subagent(SubagentMode::Explore));
        let verify = parent.scoped(PolicyScope::Subagent(SubagentMode::Verify));

        // Initially browser_fetch asks, browser_control is excluded (denied), run_shell asks in verify
        assert_eq!(
            explore.evaluate_call(&call("browser_fetch")),
            PermissionDecision::Ask
        );
        assert!(matches!(
            explore.evaluate_call(&call("browser_control")),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            verify.evaluate_call(&call_args("run_shell", json!({"command": "cargo test"}))),
            PermissionDecision::Ask
        );

        // Live relaxation: enable auto:browser on parent -> immediately visible in explore
        let mut relaxed = parent.root_snapshot();
        relaxed.set_pack_auto_approved(PACK_BROWSER, true);
        let v2 = parent.replace_root(relaxed);
        assert_eq!(v2, 2);
        assert_eq!(explore.version(), 2);
        assert_eq!(
            explore.evaluate_call(&call("browser_fetch")),
            PermissionDecision::Allow
        );
        // browser_control remains excluded in explore even when browser pack is auto-approved!
        assert!(matches!(
            explore.evaluate_call(&call("browser_control")),
            PermissionDecision::Deny { .. }
        ));

        // Live tightening: disable shell on parent -> immediately denies run_shell in verify
        let mut tightened = parent.root_snapshot();
        tightened.set_pack(PACK_SHELL, false);
        parent.replace_root(tightened);
        assert!(matches!(
            verify.evaluate_call(&call_args("run_shell", json!({"command": "cargo test"}))),
            PermissionDecision::Deny { .. }
        ));

        // Switching parent to yolo NEVER widens explore's excluded tools or disabled packs
        parent.replace_root(ExecutionPolicy::yolo());
        assert!(matches!(
            explore.evaluate_call(&call("edit_file")),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            explore.evaluate_call(&call("run_shell")),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            explore.evaluate_call(&call("browser_control")),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            explore.effective().sandbox.mode,
            sandbox::SandboxMode::ReadOnly
        );
        assert_eq!(explore.effective().approval.mode, ApprovalMode::Ask);
    }

    #[test]
    fn readonly_delegate_rule_follows_fs_read_auto_approve() {
        let live = LivePolicy::new(ExecutionPolicy::default_coding());
        assert_eq!(
            live.evaluate_call(&call_args("spawn_agent", json!({"mode": "explore"}))),
            PermissionDecision::Allow
        );
        assert_eq!(
            live.evaluate_call(&call_args("spawn_agent", json!({"mode": "review"}))),
            PermissionDecision::Allow
        );
        assert_eq!(
            live.evaluate_call(&call_args("spawn_agent", json!({"mode": "edit"}))),
            PermissionDecision::Ask
        );

        // Disable delegate pack -> denied even for explore
        let mut no_del = ExecutionPolicy::default_coding();
        no_del.set_pack(PACK_DELEGATE, false);
        live.replace_root(no_del);
        assert!(matches!(
            live.evaluate_call(&call_args("spawn_agent", json!({"mode": "explore"}))),
            PermissionDecision::Deny { .. }
        ));
    }

    #[test]
    fn always_allow_hint_computes_homogeneous_categories() {
        let mk = |tool: &str, args: Value, esc: pb::EscalationKind| pb::ProposedToolCall {
            call_id: "c1".into(),
            tool_name: tool.into(),
            args_json: args.to_string(),
            summary: String::new(),
            escalation_kind: esc as i32,
            target_resource: None,
            risk_warning: None,
        };

        let empty_rules = sandbox::ShellCommandRules::default();

        // Unsandboxed -> None
        assert!(compute_always_allow_hint(
            &[mk(
                "run_shell",
                json!({"command": "cargo test", "unsandboxed": true}),
                pb::EscalationKind::UnsandboxedCommand,
            )],
            &empty_rules,
        )
        .is_none());

        // Homogeneous run_shell -> ShellPrefix
        let sh = compute_always_allow_hint(
            &[mk(
                "run_shell",
                json!({"command": "cargo test --lib"}),
                pb::EscalationKind::ToolExecution,
            )],
            &empty_rules,
        )
        .unwrap();
        assert_eq!(sh.kind, pb::AlwaysAllowKind::ShellPrefix as i32);
        assert_eq!(sh.targets, vec!["cargo test"]);
        assert_eq!(sh.label, "cargo test");

        // Homogeneous edit_file + write_file -> PackSession(fs_edit)
        let edit = compute_always_allow_hint(
            &[
                mk("edit_file", json!({}), pb::EscalationKind::ToolExecution),
                mk("write_file", json!({}), pb::EscalationKind::ToolExecution),
            ],
            &empty_rules,
        )
        .unwrap();
        assert_eq!(edit.kind, pb::AlwaysAllowKind::PackSession as i32);
        assert_eq!(edit.targets, vec![PACK_FS_EDIT]);
        assert_eq!(edit.label, "edit");

        // web_fetch + browser_fetch -> ToolSession(["web_fetch", "browser_fetch"], "web fetch")
        let web = compute_always_allow_hint(
            &[
                mk("web_fetch", json!({}), pb::EscalationKind::ToolExecution),
                mk(
                    "browser_fetch",
                    json!({}),
                    pb::EscalationKind::ToolExecution,
                ),
            ],
            &empty_rules,
        )
        .unwrap();
        assert_eq!(web.kind, pb::AlwaysAllowKind::ToolSession as i32);
        assert_eq!(web.targets, vec!["web_fetch", "browser_fetch"]);
        assert_eq!(web.label, "web fetch");

        // browser_control -> ToolSession(["browser_control"])
        let ctrl = compute_always_allow_hint(
            &[mk(
                "browser_control",
                json!({}),
                pb::EscalationKind::ToolExecution,
            )],
            &empty_rules,
        )
        .unwrap();
        assert_eq!(ctrl.kind, pb::AlwaysAllowKind::ToolSession as i32);
        assert_eq!(ctrl.targets, vec!["browser_control"]);

        // Heterogeneous mix -> None
        assert!(compute_always_allow_hint(
            &[
                mk("web_fetch", json!({}), pb::EscalationKind::ToolExecution),
                mk(
                    "browser_control",
                    json!({}),
                    pb::EscalationKind::ToolExecution
                ),
            ],
            &empty_rules,
        )
        .is_none());
        assert!(compute_always_allow_hint(
            &[
                mk(
                    "run_shell",
                    json!({"command": "cargo test"}),
                    pb::EscalationKind::ToolExecution
                ),
                mk("edit_file", json!({}), pb::EscalationKind::ToolExecution),
            ],
            &empty_rules,
        )
        .is_none());
    }

    #[test]
    fn mcp_wildcard_pack_enables_and_auto_approves_mcp_tools() {
        let mut pol = ExecutionPolicy::default_coding();
        pol.capabilities.enabled_packs.push("mcp:*".into());
        let live = LivePolicy::new(pol);

        let mcp_call = ToolCallRequest {
            call_id: None,
            tool: "mcp__github__list_issues".into(),
            args: json!({}),
        };
        // Enabled via mcp:* -> Step 2 passes, falls through to Step 7 (Ask).
        assert_eq!(live.evaluate_call(&mcp_call), PermissionDecision::Ask);

        // Auto-approved via mcp:* -> Step 6 allows.
        live.mutate_root(|p| p.set_pack_auto_approved("mcp:*", true));
        assert_eq!(live.evaluate_call(&mcp_call), PermissionDecision::Allow);

        // Explicit deny_tools still overrides mcp:* auto-approval in Step 3.
        live.mutate_root(|p| p.set_tool_denied("mcp__github__list_issues", true));
        assert!(matches!(
            live.evaluate_call(&mcp_call),
            PermissionDecision::Deny { .. }
        ));
    }
}
