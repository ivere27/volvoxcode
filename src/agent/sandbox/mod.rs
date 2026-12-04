//! Sandboxing and command-policy boundary for coding agents.
//!
//! This module isolates shell parsing, command rule matching, and prefix extraction
//! from the agent execution loop (`engine.rs`), core orchestrator (`core/orchestrator.rs`),
//! and UI (`tui/`). Future sandboxing upgrades (POSIX/PowerShell AST parsers,
//! path/network rule evaluators, or OS-level process confinement wrapping
//! `CapturedProcess::spawn_with_env`) plug into this boundary without changing callers.

pub mod driver;
pub mod env;
pub mod fs_jail;
pub mod net_policy;
pub mod policy;
pub mod proxy;
pub mod shell_parse;
pub mod shell_policy;

pub use driver::{
    prepare_sandboxed_command, probe_host_sandbox, probe_host_sandbox_fresh, PreparedCommand,
    SandboxLaunchSpec,
};
pub use env::{
    build_scrubbed_env, ensure_session_run_dir, ensure_session_tmp_dir, is_secret_env_name,
};
pub use fs_jail::{JailError, PathAccessMode, PathAccessVerdict, WorkspaceJail};
pub use net_policy::{
    authorize_with_resolved_ips, domain_matches, is_builtin_web_allowed, is_cloud_metadata_host,
    is_cloud_metadata_ip, resolve_and_authorize, IpCidr, NetworkChannel, NetworkVerdict,
};
pub use policy::{
    ApprovalMode, ApprovalPolicy, BuiltinWebAllowlistMode, CapabilityPolicy, EnvIsolationMode,
    EnvPolicy, ExecutionPolicy, FilesystemPolicy, NetworkMode, NetworkPolicy, PrivateNetworkPolicy,
    ReadBoundary, SandboxFallbackPolicy, SandboxMode, SandboxPolicy, SharedExecutionPolicy,
    ShellCommandRules, ToolchainMountMode,
};
pub use proxy::SandboxNetworkProxy;
pub use shell_parse::{
    extract_rememberable_shell_prefixes, extract_shell_allow_prefixes, parse_shell_command,
    ParsedShellCommand, ShellSegment,
};
pub use shell_policy::{evaluate_shell_command, CompiledShellRules};

/// Tool names whose `command` argument is subject to `shell_rules` (`deny` and `allow`).
pub const SHELL_COMMAND_TOOLS: [&str; 2] = ["run_shell", "start_process"];

/// Tool names eligible for `[A] Always` automatic prefix extraction.
/// `start_process` launches background daemons and intentionally requires one-time `Y` approval.
pub const REMEMBERABLE_SHELL_TOOLS: [&str; 1] = ["run_shell"];

pub fn is_shell_command_tool(tool: &str) -> bool {
    SHELL_COMMAND_TOOLS.contains(&tool)
}

pub fn is_rememberable_shell_tool(tool: &str) -> bool {
    REMEMBERABLE_SHELL_TOOLS.contains(&tool)
}
