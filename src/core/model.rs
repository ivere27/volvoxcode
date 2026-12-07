//! Core domain helpers: ToolPacks, built-in AgentProfiles, policy merging, and enum codecs.
use crate::rpc::pb;
use std::collections::BTreeSet;

pub const PERSONAL_WORKSPACE_ID: &str = "ws_personal";

pub const PACK_FS_READ: &str = crate::tools::BuiltinPack::FsRead.as_str();
pub const PACK_FS_EDIT: &str = crate::tools::BuiltinPack::FsEdit.as_str();
pub const PACK_SHELL: &str = crate::tools::BuiltinPack::Shell.as_str();
pub const PACK_BROWSER: &str = crate::tools::BuiltinPack::Browser.as_str();
pub const PACK_KNOWLEDGE: &str = crate::tools::BuiltinPack::Knowledge.as_str();
pub const PACK_DELEGATE: &str = crate::tools::BuiltinPack::Delegate.as_str();
pub const PACK_INTERACT: &str = crate::tools::BuiltinPack::Interact.as_str();
pub const PACK_SCHEDULE: &str = crate::tools::BuiltinPack::Schedule.as_str();

/// Maps a named ToolPack to its constituent built-in tool names (SSOT: `tools::catalog`).
pub fn tool_names_for_pack(pack: &str) -> Vec<&'static str> {
    crate::tools::catalog::tool_names_for_pack(pack)
}

/// Returns the ToolPack name a built-in tool belongs to (or `mcp:<server>` for MCP tools).
pub fn pack_for_tool(tool_name: &str) -> String {
    crate::tools::catalog::pack_id_for_tool(tool_name)
}

/// Collects all enabled built-in tool names for an ExecutionPolicy.
pub fn enabled_tool_names(policy: &pb::ExecutionPolicy) -> BTreeSet<String> {
    crate::tools::catalog::enabled_tool_names(policy)
}

/// Returns true if the given tool is auto-approved under `policy`.
pub fn is_tool_auto_approved(policy: &pb::ExecutionPolicy, tool_name: &str) -> bool {
    let parsed = crate::agent::sandbox::ExecutionPolicy::from_proto(policy);
    if parsed.is_yolo() || parsed.approval.mode == crate::agent::sandbox::ApprovalMode::BypassAll {
        return true;
    }
    if parsed.approval.mode == crate::agent::sandbox::ApprovalMode::AutoInSandbox
        && crate::tools::catalog::is_auto_approved_in_sandbox(tool_name)
    {
        return true;
    }
    let pack = pack_for_tool(tool_name);
    parsed
        .approval
        .auto_approve_packs
        .iter()
        .any(|p| p == &pack)
}

/// Resolves the effective ExecutionPolicy by layering Profile -> Workspace override -> Session override.
pub fn effective_policy(
    profile: &pb::AgentProfile,
    workspace_override: Option<&pb::ExecutionPolicy>,
    session_override: Option<&pb::ExecutionPolicy>,
) -> pb::ExecutionPolicy {
    if let Some(s) = session_override {
        return s.clone();
    }
    if let Some(w) = workspace_override {
        return w.clone();
    }
    profile
        .default_policy
        .clone()
        .unwrap_or_else(|| crate::agent::sandbox::ExecutionPolicy::default_coding().to_proto())
}

/// The 4 built-in AgentProfiles (`coding`, `notebook`, `assistant`, `chat`).
pub fn builtin_profiles() -> Vec<pb::AgentProfile> {
    use crate::agent::sandbox::ExecutionPolicy;
    vec![
        pb::AgentProfile {
            id: "coding".into(),
            name: "Coding Agent".into(),
            description: "Full-featured software engineering agent with filesystem, AST, shell, browser, and subagent tools.".into(),
            system_instructions: "You are an expert software engineering agent. Inspect files before editing, run targeted tests after changes, and keep edits minimal and precise.".into(),
            default_policy: Some(ExecutionPolicy::default_coding().to_proto()),
            default_max_steps: 40,
            builtin: true,
        },
        pb::AgentProfile {
            id: "notebook".into(),
            name: "Research Notebook".into(),
            description: "Knowledge and web research agent backed by workspace notes and FTS5 search; no local root_path required.".into(),
            system_instructions: "You are a research and synthesis assistant. Search workspace knowledge and notes, cite sources clearly, and save structured markdown notes when asked.".into(),
            default_policy: Some(ExecutionPolicy::notebook().to_proto()),
            default_max_steps: 24,
            builtin: true,
        },
        pb::AgentProfile {
            id: "assistant".into(),
            name: "Personal Assistant".into(),
            description: "General personal agent with memory/notes, web research, reminders/schedules, and interactive questions.".into(),
            system_instructions: "You are a helpful personal assistant. Keep responses concise, proactively remember key facts in notes when useful, and create scheduled triggers when asked for reminders or recurring briefings.".into(),
            default_policy: Some(ExecutionPolicy::assistant().to_proto()),
            default_max_steps: 24,
            builtin: true,
        },
        pb::AgentProfile {
            id: "chat".into(),
            name: "Pure Chat".into(),
            description: "Direct conversational LLM mode with all tools disabled.".into(),
            system_instructions: String::new(),
            default_policy: Some(ExecutionPolicy::chat().to_proto()),
            default_max_steps: 1,
            builtin: true,
        },
    ]
}

pub fn default_profile_for_kind(kind: pb::WorkspaceKind) -> &'static str {
    match kind {
        pb::WorkspaceKind::Coding => "coding",
        pb::WorkspaceKind::Notebook => "notebook",
        pb::WorkspaceKind::Personal => "assistant",
        pb::WorkspaceKind::Custom | pb::WorkspaceKind::Unspecified => "assistant",
    }
}

pub fn workspace_kind_str(kind: i32) -> &'static str {
    match pb::WorkspaceKind::try_from(kind).unwrap_or(pb::WorkspaceKind::Custom) {
        pb::WorkspaceKind::Coding => "coding",
        pb::WorkspaceKind::Notebook => "notebook",
        pb::WorkspaceKind::Personal => "personal",
        pb::WorkspaceKind::Custom | pb::WorkspaceKind::Unspecified => "custom",
    }
}

pub fn parse_workspace_kind(raw: &str) -> i32 {
    match raw {
        "coding" => pb::WorkspaceKind::Coding as i32,
        "notebook" => pb::WorkspaceKind::Notebook as i32,
        "personal" => pb::WorkspaceKind::Personal as i32,
        _ => pb::WorkspaceKind::Custom as i32,
    }
}

pub fn session_status_str(status: i32) -> &'static str {
    match pb::SessionStatus::try_from(status).unwrap_or(pb::SessionStatus::Idle) {
        pb::SessionStatus::Idle | pb::SessionStatus::Unspecified => "idle",
        pb::SessionStatus::Running => "running",
        pb::SessionStatus::WaitingInteraction => "waiting_interaction",
        pb::SessionStatus::Error => "error",
        pb::SessionStatus::Archived => "archived",
    }
}

pub fn parse_session_status(raw: &str) -> i32 {
    match raw {
        "running" => pb::SessionStatus::Running as i32,
        "waiting_interaction" => pb::SessionStatus::WaitingInteraction as i32,
        "error" => pb::SessionStatus::Error as i32,
        "archived" => pb::SessionStatus::Archived as i32,
        _ => pb::SessionStatus::Idle as i32,
    }
}

pub fn session_isolation_str(iso: i32) -> &'static str {
    match pb::SessionIsolation::try_from(iso).unwrap_or(pb::SessionIsolation::SharedDir) {
        pb::SessionIsolation::SharedDir | pb::SessionIsolation::Unspecified => "shared_dir",
        pb::SessionIsolation::GitWorktree => "git_worktree",
    }
}

pub fn parse_session_isolation(raw: &str) -> i32 {
    match raw {
        "git_worktree" => pb::SessionIsolation::GitWorktree as i32,
        _ => pb::SessionIsolation::SharedDir as i32,
    }
}

pub fn interaction_state_str(state: i32) -> &'static str {
    match pb::InteractionState::try_from(state).unwrap_or(pb::InteractionState::Pending) {
        pb::InteractionState::Pending | pb::InteractionState::Unspecified => "pending",
        pb::InteractionState::Resolved => "resolved",
        pb::InteractionState::Cancelled => "cancelled",
        pb::InteractionState::Expired => "expired",
    }
}

pub fn parse_interaction_state(raw: &str) -> i32 {
    match raw {
        "resolved" => pb::InteractionState::Resolved as i32,
        "cancelled" => pb::InteractionState::Cancelled as i32,
        "expired" => pb::InteractionState::Expired as i32,
        _ => pb::InteractionState::Pending as i32,
    }
}

pub fn channel_kind_str(kind: i32) -> &'static str {
    match pb::ChannelKind::try_from(kind).unwrap_or(pb::ChannelKind::Unspecified) {
        pb::ChannelKind::Tui => "tui",
        pb::ChannelKind::App => "app",
        pb::ChannelKind::Telegram => "telegram",
        pb::ChannelKind::Slack => "slack",
        pb::ChannelKind::Discord => "discord",
        pb::ChannelKind::Webhook => "webhook",
        pb::ChannelKind::Cli => "cli",
        pb::ChannelKind::Unspecified => "unspecified",
    }
}

pub fn parse_channel_kind(raw: &str) -> i32 {
    match raw {
        "tui" => pb::ChannelKind::Tui as i32,
        "app" => pb::ChannelKind::App as i32,
        "telegram" => pb::ChannelKind::Telegram as i32,
        "slack" => pb::ChannelKind::Slack as i32,
        "discord" => pb::ChannelKind::Discord as i32,
        "webhook" => pb::ChannelKind::Webhook as i32,
        "cli" => pb::ChannelKind::Cli as i32,
        _ => pb::ChannelKind::Unspecified as i32,
    }
}

pub fn routing_policy_str(policy: i32) -> &'static str {
    match pb::RoutingPolicy::try_from(policy).unwrap_or(pb::RoutingPolicy::FixedSession) {
        pb::RoutingPolicy::FixedSession | pb::RoutingPolicy::Unspecified => "fixed_session",
        pb::RoutingPolicy::WorkspaceThreadPerSession => "workspace_thread_per_session",
        pb::RoutingPolicy::SwitchableInbox => "switchable_inbox",
    }
}

pub fn parse_routing_policy(raw: &str) -> i32 {
    match raw {
        "workspace_thread_per_session" => pb::RoutingPolicy::WorkspaceThreadPerSession as i32,
        "switchable_inbox" => pb::RoutingPolicy::SwitchableInbox as i32,
        _ => pb::RoutingPolicy::FixedSession as i32,
    }
}

pub fn principal_kind_str(kind: i32) -> &'static str {
    match pb::PrincipalKind::try_from(kind).unwrap_or(pb::PrincipalKind::ApiClient) {
        pb::PrincipalKind::PairedDevice => "paired_device",
        pb::PrincipalKind::ChannelAdapter => "channel_adapter",
        pb::PrincipalKind::ApiClient | pb::PrincipalKind::Unspecified => "api_client",
    }
}

pub fn parse_principal_kind(raw: &str) -> i32 {
    match raw {
        "paired_device" => pb::PrincipalKind::PairedDevice as i32,
        "channel_adapter" => pb::PrincipalKind::ChannelAdapter as i32,
        _ => pb::PrincipalKind::ApiClient as i32,
    }
}

pub fn run_state_str(state: i32) -> &'static str {
    match pb::RunState::try_from(state).unwrap_or(pb::RunState::Unspecified) {
        pb::RunState::Queued => "queued",
        pb::RunState::Running => "running",
        pb::RunState::Completed => "completed",
        pb::RunState::MaxSteps => "max_steps",
        pb::RunState::Cancelled => "cancelled",
        pb::RunState::Failed => "failed",
        pb::RunState::Interrupted => "interrupted",
        pb::RunState::Unspecified => "unspecified",
    }
}

pub fn run_state_from_str(raw: &str) -> i32 {
    match raw {
        "queued" => pb::RunState::Queued as i32,
        "running" => pb::RunState::Running as i32,
        "completed" => pb::RunState::Completed as i32,
        "max_steps" => pb::RunState::MaxSteps as i32,
        "cancelled" => pb::RunState::Cancelled as i32,
        "failed" => pb::RunState::Failed as i32,
        "interrupted" => pb::RunState::Interrupted as i32,
        _ => pb::RunState::Unspecified as i32,
    }
}

pub fn retry_hint_from_str(raw: &str) -> i32 {
    match raw {
        "never" => pb::RetryHint::Never as i32,
        "after_human" => pb::RetryHint::AfterHuman as i32,
        "after_delay" => pb::RetryHint::AfterDelay as i32,
        "after_adapter_update" => pb::RetryHint::AfterAdapterUpdate as i32,
        "after_reconcile" => pb::RetryHint::AfterReconcile as i32,
        _ => pb::RetryHint::Unspecified as i32,
    }
}
