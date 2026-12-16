//! Pure Rust orthogonal 5-axis `ExecutionPolicy` model, presets, proto codecs,
//! subagent attenuation, and monotonic widening checks.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::core::model::{
    PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_INTERACT, PACK_KNOWLEDGE,
    PACK_SCHEDULE, PACK_SHELL,
};
use crate::rpc::pb;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionPolicy {
    pub capabilities: CapabilityPolicy,
    pub sandbox: SandboxPolicy,
    pub approval: ApprovalPolicy,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityPolicy {
    pub enabled_packs: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    ReadOnly = 1,
    WorkspaceWrite = 2,
    Unrestricted = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadBoundary {
    WorkspaceOnly = 1,
    HostExceptDenied = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolchainMountMode {
    None = 1,
    AutoReadOnly = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemPolicy {
    pub read_boundary: ReadBoundary,
    pub toolchain_mounts: ToolchainMountMode,
    pub extra_read_paths: Vec<String>,
    pub extra_write_paths: Vec<String>,
    pub deny_read_paths: Vec<String>,
    pub deny_write_paths: Vec<String>,
    pub allow_vcs_metadata_write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    Off = 1,
    Allowlist = 2,
    AllowPublic = 3,
    Unrestricted = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrivateNetworkPolicy {
    Deny = 1,
    Ask = 2,
    Allow = 3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuiltinWebAllowlistMode {
    Disabled = 1,
    SearchAndDevDocs = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkPolicy {
    pub shell_mode: NetworkMode,
    pub web_fetch_mode: NetworkMode,
    pub private_network: PrivateNetworkPolicy,
    pub builtin_web_allowlist: BuiltinWebAllowlistMode,
    pub deny_domains: Vec<String>,
    pub deny_cidrs: Vec<String>,
    pub allow_domains: Vec<String>,
    pub allow_cidrs: Vec<String>,
    pub allowed_loopback_ports: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvIsolationMode {
    Scrubbed = 1,
    InheritMinusSecrets = 2,
    InheritAll = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvPolicy {
    pub mode: EnvIsolationMode,
    pub pass_env: Vec<String>,
    pub deny_env: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxFallbackPolicy {
    FailClosed = 1,
    AllowDegradedBackend = 2,
    PromptUnsandboxed = 3,
    AllowUnsandboxedWithWarning = 4,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub filesystem: FilesystemPolicy,
    pub network: NetworkPolicy,
    pub env: EnvPolicy,
    pub fallback: SandboxFallbackPolicy,
    pub allow_escalation: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalMode {
    Ask,
    NeverAsk,
    BypassAll,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCommandRules {
    pub deny: Vec<String>,
    pub ask: Vec<String>,
    pub allow: Vec<String>,
    pub unsandboxed_allow: Vec<String>,
}

impl ShellCommandRules {
    pub fn is_empty(&self) -> bool {
        self.deny.is_empty()
            && self.ask.is_empty()
            && self.allow.is_empty()
            && self.unsandboxed_allow.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPolicy {
    pub mode: ApprovalMode,
    #[serde(default)]
    pub auto_approve_packs: Vec<String>,
    #[serde(default)]
    pub auto_approve_tools: Vec<String>,
    #[serde(default)]
    pub deny_tools: Vec<String>,
    #[serde(default)]
    pub shell_rules: ShellCommandRules,
}

impl Default for FilesystemPolicy {
    fn default() -> Self {
        Self {
            read_boundary: ReadBoundary::HostExceptDenied,
            toolchain_mounts: ToolchainMountMode::AutoReadOnly,
            extra_read_paths: Vec::new(),
            extra_write_paths: Vec::new(),
            deny_read_paths: Vec::new(),
            deny_write_paths: Vec::new(),
            allow_vcs_metadata_write: false,
        }
    }
}

impl Default for NetworkPolicy {
    fn default() -> Self {
        Self {
            shell_mode: NetworkMode::AllowPublic,
            web_fetch_mode: NetworkMode::AllowPublic,
            private_network: PrivateNetworkPolicy::Ask,
            builtin_web_allowlist: BuiltinWebAllowlistMode::SearchAndDevDocs,
            deny_domains: Vec::new(),
            deny_cidrs: Vec::new(),
            allow_domains: Vec::new(),
            allow_cidrs: Vec::new(),
            allowed_loopback_ports: Vec::new(),
        }
    }
}

impl Default for EnvPolicy {
    fn default() -> Self {
        Self {
            mode: EnvIsolationMode::Scrubbed,
            pass_env: Vec::new(),
            deny_env: Vec::new(),
        }
    }
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            mode: SandboxMode::WorkspaceWrite,
            filesystem: FilesystemPolicy::default(),
            network: NetworkPolicy::default(),
            env: EnvPolicy::default(),
            fallback: SandboxFallbackPolicy::FailClosed,
            allow_escalation: true,
        }
    }
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            mode: ApprovalMode::Ask,
            auto_approve_packs: vec![PACK_FS_READ.into(), PACK_INTERACT.into()],
            auto_approve_tools: Vec::new(),
            deny_tools: Vec::new(),
            shell_rules: ShellCommandRules::default(),
        }
    }
}

impl Default for ExecutionPolicy {
    fn default() -> Self {
        Self::default_coding()
    }
}

impl ExecutionPolicy {
    /// Default coding preset:
    /// `WORKSPACE_WRITE` + `HOST_EXCEPT_DENIED` + `AUTO_READ_ONLY` +
    /// `shell_mode=ALLOW_PUBLIC` + `web_fetch_mode=ALLOW_PUBLIC` + `private_network=ASK` +
    /// `SEARCH_AND_DEV_DOCS` + `SCRUBBED` + `ASK` (with `fs_read`/`interact` auto-approved) +
    /// `FAIL_CLOSED` + `allow_escalation=true`.
    pub fn default_coding() -> Self {
        Self {
            capabilities: CapabilityPolicy {
                enabled_packs: vec![
                    PACK_FS_READ.into(),
                    PACK_FS_EDIT.into(),
                    PACK_SHELL.into(),
                    PACK_BROWSER.into(),
                    PACK_DELEGATE.into(),
                    PACK_INTERACT.into(),
                ],
            },
            sandbox: SandboxPolicy {
                mode: SandboxMode::WorkspaceWrite,
                filesystem: FilesystemPolicy::default(),
                network: NetworkPolicy::default(),
                env: EnvPolicy::default(),
                fallback: SandboxFallbackPolicy::FailClosed,
                allow_escalation: true,
            },
            approval: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                auto_approve_packs: vec![PACK_FS_READ.into(), PACK_INTERACT.into()],
                auto_approve_tools: Vec::new(),
                deny_tools: Vec::new(),
                shell_rules: ShellCommandRules::default(),
            },
        }
    }

    /// Auto-in-sandbox preset (`/sandbox auto`):
    /// Explicitly declares all auto-approved packs and tools with zero hidden mode rules.
    pub fn auto_in_sandbox() -> Self {
        let mut policy = Self::default_coding();
        policy.approval = ApprovalPolicy {
            mode: ApprovalMode::Ask,
            auto_approve_packs: vec![
                PACK_FS_READ.into(),
                PACK_FS_EDIT.into(),
                PACK_DELEGATE.into(),
                PACK_INTERACT.into(),
                PACK_KNOWLEDGE.into(),
            ],
            auto_approve_tools: vec![
                "run_shell".into(),
                "process_output".into(),
                "stop_process".into(),
                "web_fetch".into(),
                "browser_fetch".into(),
            ],
            deny_tools: Vec::new(),
            shell_rules: ShellCommandRules::default(),
        };
        policy
    }

    /// Read-only preset: no writes inside or outside the workspace.
    pub fn read_only() -> Self {
        let mut policy = Self::default_coding();
        policy.sandbox.mode = SandboxMode::ReadOnly;
        policy
            .capabilities
            .enabled_packs
            .retain(|p| p != PACK_FS_EDIT);
        policy
    }

    /// Strict preset for untrusted repositories:
    /// `WORKSPACE_WRITE` + `WORKSPACE_ONLY` + `NetOff` + `web_fetch_mode=Off` +
    /// `private_network=Deny` + `builtin_web_allowlist=Disabled` + `ASK` + `allow_escalation=false`.
    pub fn strict() -> Self {
        let mut policy = Self::default_coding();
        policy.sandbox.mode = SandboxMode::WorkspaceWrite;
        policy.sandbox.filesystem.read_boundary = ReadBoundary::WorkspaceOnly;
        policy.sandbox.network.shell_mode = NetworkMode::Off;
        policy.sandbox.network.web_fetch_mode = NetworkMode::Off;
        policy.sandbox.network.private_network = PrivateNetworkPolicy::Deny;
        policy.sandbox.network.builtin_web_allowlist = BuiltinWebAllowlistMode::Disabled;
        policy.sandbox.env.mode = EnvIsolationMode::Scrubbed;
        policy.sandbox.fallback = SandboxFallbackPolicy::FailClosed;
        policy.sandbox.allow_escalation = false;
        policy.approval.mode = ApprovalMode::Ask;
        policy
    }

    /// Headless CI preset: sandboxed, never prompts, denies anything outside boundary.
    pub fn ci_headless() -> Self {
        let mut policy = Self::default_coding();
        policy.sandbox.network.private_network = PrivateNetworkPolicy::Deny;
        policy.sandbox.allow_escalation = false;
        policy.approval.mode = ApprovalMode::NeverAsk;
        policy
    }

    /// `--yolo` (`--dangerously-bypass-all`): bypasses EVERYTHING. `LOCAL_OWNER` only.
    pub fn yolo() -> Self {
        Self {
            capabilities: CapabilityPolicy {
                enabled_packs: vec![
                    PACK_FS_READ.into(),
                    PACK_FS_EDIT.into(),
                    PACK_SHELL.into(),
                    PACK_BROWSER.into(),
                    PACK_DELEGATE.into(),
                    PACK_INTERACT.into(),
                ],
            },
            sandbox: SandboxPolicy {
                mode: SandboxMode::Unrestricted,
                filesystem: FilesystemPolicy {
                    read_boundary: ReadBoundary::HostExceptDenied,
                    toolchain_mounts: ToolchainMountMode::AutoReadOnly,
                    extra_read_paths: Vec::new(),
                    extra_write_paths: Vec::new(),
                    deny_read_paths: Vec::new(),
                    deny_write_paths: Vec::new(),
                    allow_vcs_metadata_write: true,
                },
                network: NetworkPolicy {
                    shell_mode: NetworkMode::Unrestricted,
                    web_fetch_mode: NetworkMode::Unrestricted,
                    private_network: PrivateNetworkPolicy::Allow,
                    builtin_web_allowlist: BuiltinWebAllowlistMode::SearchAndDevDocs,
                    deny_domains: Vec::new(),
                    deny_cidrs: Vec::new(),
                    allow_domains: Vec::new(),
                    allow_cidrs: Vec::new(),
                    allowed_loopback_ports: Vec::new(),
                },
                env: EnvPolicy {
                    mode: EnvIsolationMode::InheritAll,
                    pass_env: Vec::new(),
                    deny_env: Vec::new(),
                },
                fallback: SandboxFallbackPolicy::AllowUnsandboxedWithWarning,
                allow_escalation: true,
            },
            approval: ApprovalPolicy {
                mode: ApprovalMode::BypassAll,
                auto_approve_packs: vec![
                    PACK_FS_READ.into(),
                    PACK_FS_EDIT.into(),
                    PACK_SHELL.into(),
                    PACK_BROWSER.into(),
                    PACK_KNOWLEDGE.into(),
                    PACK_DELEGATE.into(),
                    PACK_INTERACT.into(),
                    PACK_SCHEDULE.into(),
                ],
                auto_approve_tools: Vec::new(),
                deny_tools: Vec::new(),
                shell_rules: ShellCommandRules::default(),
            },
        }
    }

    pub fn notebook() -> Self {
        Self {
            capabilities: CapabilityPolicy {
                enabled_packs: vec![
                    PACK_KNOWLEDGE.into(),
                    PACK_BROWSER.into(),
                    PACK_INTERACT.into(),
                ],
            },
            sandbox: SandboxPolicy {
                mode: SandboxMode::ReadOnly,
                ..SandboxPolicy::default()
            },
            approval: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                auto_approve_packs: vec![PACK_KNOWLEDGE.into(), PACK_INTERACT.into()],
                auto_approve_tools: vec!["web_fetch".into(), "browser_fetch".into()],
                deny_tools: Vec::new(),
                shell_rules: ShellCommandRules::default(),
            },
        }
    }

    pub fn assistant() -> Self {
        Self {
            capabilities: CapabilityPolicy {
                enabled_packs: vec![
                    PACK_KNOWLEDGE.into(),
                    PACK_BROWSER.into(),
                    PACK_SCHEDULE.into(),
                    PACK_INTERACT.into(),
                ],
            },
            sandbox: SandboxPolicy {
                mode: SandboxMode::ReadOnly,
                ..SandboxPolicy::default()
            },
            approval: ApprovalPolicy {
                mode: ApprovalMode::Ask,
                auto_approve_packs: vec![
                    PACK_KNOWLEDGE.into(),
                    PACK_INTERACT.into(),
                    PACK_SCHEDULE.into(),
                ],
                auto_approve_tools: vec!["web_fetch".into(), "browser_fetch".into()],
                deny_tools: Vec::new(),
                shell_rules: ShellCommandRules::default(),
            },
        }
    }

    pub fn chat() -> Self {
        Self {
            capabilities: CapabilityPolicy {
                enabled_packs: Vec::new(),
            },
            sandbox: SandboxPolicy {
                mode: SandboxMode::ReadOnly,
                network: NetworkPolicy {
                    shell_mode: NetworkMode::Off,
                    web_fetch_mode: NetworkMode::Off,
                    private_network: PrivateNetworkPolicy::Deny,
                    builtin_web_allowlist: BuiltinWebAllowlistMode::Disabled,
                    ..NetworkPolicy::default()
                },
                allow_escalation: false,
                ..SandboxPolicy::default()
            },
            approval: ApprovalPolicy {
                mode: ApprovalMode::NeverAsk,
                auto_approve_packs: Vec::new(),
                auto_approve_tools: Vec::new(),
                deny_tools: Vec::new(),
                shell_rules: ShellCommandRules::default(),
            },
        }
    }

    /// Returns `true` iff `--yolo` semantics are active (both `BypassAll` and `Unrestricted`).
    pub fn is_yolo(&self) -> bool {
        self.approval.mode == ApprovalMode::BypassAll
            && self.sandbox.mode == SandboxMode::Unrestricted
    }

    pub fn has_pack(&self, pack: &str) -> bool {
        self.capabilities.enabled_packs.iter().any(|p| p == pack)
    }

    pub fn set_pack(&mut self, pack: &str, enabled: bool) {
        if enabled {
            if !self.has_pack(pack) {
                self.capabilities.enabled_packs.push(pack.to_string());
            }
        } else {
            self.capabilities.enabled_packs.retain(|p| p != pack);
        }
    }

    pub fn is_pack_auto_approved(&self, pack: &str) -> bool {
        self.approval.auto_approve_packs.iter().any(|p| p == pack)
    }

    pub fn set_pack_auto_approved(&mut self, pack: &str, enabled: bool) {
        if enabled {
            if !self.is_pack_auto_approved(pack) {
                self.approval.auto_approve_packs.push(pack.to_string());
            }
        } else {
            self.approval.auto_approve_packs.retain(|p| p != pack);
        }
    }

    pub fn is_tool_auto_approved(&self, tool: &str) -> bool {
        self.approval.auto_approve_tools.iter().any(|t| t == tool)
    }

    pub fn set_tool_auto_approved(&mut self, tool: &str, enabled: bool) {
        let trimmed = tool.trim();
        if trimmed.is_empty() {
            return;
        }
        if enabled {
            if !self.is_tool_auto_approved(trimmed) {
                self.approval.auto_approve_tools.push(trimmed.to_string());
            }
        } else {
            self.approval.auto_approve_tools.retain(|t| t != trimmed);
        }
    }

    pub fn is_tool_denied(&self, tool: &str) -> bool {
        self.approval.deny_tools.iter().any(|t| t == tool)
    }

    pub fn set_tool_denied(&mut self, tool: &str, denied: bool) {
        let trimmed = tool.trim();
        if trimmed.is_empty() {
            return;
        }
        if denied {
            if !self.is_tool_denied(trimmed) {
                self.approval.deny_tools.push(trimmed.to_string());
            }
        } else {
            self.approval.deny_tools.retain(|t| t != trimmed);
        }
    }

    /// Applies a `pb::PolicyGrant` to this policy in place.
    /// Returns `true` if any field was modified.
    pub fn apply_grant(&mut self, grant: &pb::PolicyGrant) -> bool {
        let mut changed = false;
        changed |= push_unique(
            &mut self.approval.auto_approve_packs,
            &grant.auto_approve_packs,
        );
        changed |= push_unique(
            &mut self.approval.auto_approve_tools,
            &grant.auto_approve_tools,
        );
        if !grant.shell_allow.is_empty() {
            let mut compiled =
                super::shell_policy::CompiledShellRules::new(self.approval.shell_rules.clone());
            let added = compiled.add_allow_prefixes(&grant.shell_allow);
            if !added.is_empty() {
                self.approval.shell_rules = compiled.raw().clone();
                changed = true;
            }
        }
        changed |= push_unique(
            &mut self.sandbox.filesystem.extra_read_paths,
            &grant.read_paths,
        );
        changed |= push_unique(
            &mut self.sandbox.filesystem.extra_write_paths,
            &grant.write_paths,
        );
        changed |= push_unique(
            &mut self.sandbox.network.allow_domains,
            &grant.network_domains,
        );
        changed |= push_unique(&mut self.sandbox.network.allow_cidrs, &grant.network_cidrs);
        changed
    }

    pub fn summary(&self) -> String {
        if self.is_yolo() {
            return "yolo (unrestricted, bypass-all)".to_string();
        }
        let mode = match self.sandbox.mode {
            SandboxMode::ReadOnly => "read-only",
            SandboxMode::WorkspaceWrite => "workspace-write",
            SandboxMode::Unrestricted => "unrestricted",
        };
        let read = match self.sandbox.filesystem.read_boundary {
            ReadBoundary::HostExceptDenied => "host-read",
            ReadBoundary::WorkspaceOnly => "workspace-only",
        };
        let net = match self.sandbox.network.shell_mode {
            NetworkMode::Off => "net:off",
            NetworkMode::Allowlist => "net:allowlist",
            NetworkMode::AllowPublic => "net:public",
            NetworkMode::Unrestricted => "net:unrestricted",
        };
        let approval = match self.approval.mode {
            ApprovalMode::Ask => "ask",
            ApprovalMode::NeverAsk => "never-ask",
            ApprovalMode::BypassAll => "bypass-all",
        };
        format!("{mode} · {read} · {net} · {approval}")
    }

    /// Returns `true` if this policy requests any `LOCAL_OWNER`-only unrestricted/bypass setting.
    pub fn requires_local_owner(&self) -> bool {
        self.is_yolo()
            || self.sandbox.mode == SandboxMode::Unrestricted
            || self.approval.mode == ApprovalMode::BypassAll
            || self.sandbox.network.shell_mode == NetworkMode::Unrestricted
            || self.sandbox.network.web_fetch_mode == NetworkMode::Unrestricted
            || self.sandbox.env.mode == EnvIsolationMode::InheritAll
            || self.sandbox.fallback == SandboxFallbackPolicy::AllowUnsandboxedWithWarning
            || !self.approval.shell_rules.unsandboxed_allow.is_empty()
    }

    /// Monotonically attenuates this policy for a child subagent (`child <= parent`).
    pub fn attenuate_for_subagent(&self, mode: crate::tools::SubagentMode) -> Self {
        let mut child = self.clone();
        // Always prevent recursive subagent fan-out and restrict user-interaction/scheduling
        // exclusively to the main agent.
        child
            .capabilities
            .enabled_packs
            .retain(|p| p != PACK_DELEGATE && p != PACK_INTERACT && p != PACK_SCHEDULE);

        match mode {
            crate::tools::SubagentMode::Explore | crate::tools::SubagentMode::Review => {
                child.sandbox.mode = SandboxMode::ReadOnly;
                child
                    .capabilities
                    .enabled_packs
                    .retain(|p| p != PACK_FS_EDIT && p != PACK_SHELL);
                child.sandbox.filesystem.extra_write_paths.clear();
                child.sandbox.filesystem.allow_vcs_metadata_write = false;
                child.sandbox.network.shell_mode = NetworkMode::Off;
                child.sandbox.allow_escalation = false;
                if child.approval.mode == ApprovalMode::BypassAll {
                    child.approval.mode = ApprovalMode::Ask;
                }
            }
            crate::tools::SubagentMode::Verify => {
                // Keep parent sandbox and shell pack so test/build suites can write
                // build artifacts (e.g. target/, .dart_tool/), while preventing direct
                // source edits via fs_edit tools.
                child
                    .capabilities
                    .enabled_packs
                    .retain(|p| p != PACK_FS_EDIT);
            }
            crate::tools::SubagentMode::Edit => {
                // Inherits parent's remaining packs and sandbox unchanged
                // (delegate/interact/schedule already removed).
            }
        }
        child
    }

    /// Individual tools excluded for a given subagent mode even when their parent pack
    /// remains enabled (e.g., `explore`, `review`, and `verify` keep read-only web/knowledge
    /// tools while excluding stateful/mutating `browser_control` and `save_note`).
    pub fn excluded_tools_for_subagent(
        mode: crate::tools::SubagentMode,
    ) -> &'static [&'static str] {
        match mode {
            crate::tools::SubagentMode::Explore
            | crate::tools::SubagentMode::Review
            | crate::tools::SubagentMode::Verify => &["browser_control", "save_note"],
            crate::tools::SubagentMode::Edit => &[],
        }
    }

    /// Returns `true` if `self` widens ANY sandbox, filesystem, network, env, fallback, or
    /// approval security boundary compared to `baseline`.
    ///
    /// Used by `VolvoxCore` to enforce that remote non-owner principals may only TIGHTEN policies.
    pub fn widens_sandbox_compared_to(&self, baseline: &Self) -> bool {
        if self.requires_local_owner() && !baseline.requires_local_owner() {
            return true;
        }
        if self.sandbox.mode > baseline.sandbox.mode {
            return true;
        }
        if self.sandbox.filesystem.read_boundary > baseline.sandbox.filesystem.read_boundary {
            return true;
        }
        if self.sandbox.filesystem.toolchain_mounts > baseline.sandbox.filesystem.toolchain_mounts {
            return true;
        }
        if adds_entry(
            &self.sandbox.filesystem.extra_read_paths,
            &baseline.sandbox.filesystem.extra_read_paths,
        ) {
            return true;
        }
        if adds_entry(
            &self.sandbox.filesystem.extra_write_paths,
            &baseline.sandbox.filesystem.extra_write_paths,
        ) {
            return true;
        }
        if removes_entry(
            &self.sandbox.filesystem.deny_read_paths,
            &baseline.sandbox.filesystem.deny_read_paths,
        ) {
            return true;
        }
        if removes_entry(
            &self.sandbox.filesystem.deny_write_paths,
            &baseline.sandbox.filesystem.deny_write_paths,
        ) {
            return true;
        }
        if self.sandbox.filesystem.allow_vcs_metadata_write
            && !baseline.sandbox.filesystem.allow_vcs_metadata_write
        {
            return true;
        }

        // Network
        if self.sandbox.network.shell_mode > baseline.sandbox.network.shell_mode {
            return true;
        }
        if self.sandbox.network.web_fetch_mode > baseline.sandbox.network.web_fetch_mode {
            return true;
        }
        if self.sandbox.network.private_network > baseline.sandbox.network.private_network {
            return true;
        }
        if self.sandbox.network.builtin_web_allowlist
            > baseline.sandbox.network.builtin_web_allowlist
        {
            return true;
        }
        if adds_entry(
            &self.sandbox.network.allow_domains,
            &baseline.sandbox.network.allow_domains,
        ) {
            return true;
        }
        if adds_entry(
            &self.sandbox.network.allow_cidrs,
            &baseline.sandbox.network.allow_cidrs,
        ) {
            return true;
        }
        if removes_entry(
            &self.sandbox.network.deny_domains,
            &baseline.sandbox.network.deny_domains,
        ) {
            return true;
        }
        if removes_entry(
            &self.sandbox.network.deny_cidrs,
            &baseline.sandbox.network.deny_cidrs,
        ) {
            return true;
        }
        let base_ports: BTreeSet<u16> = baseline
            .sandbox
            .network
            .allowed_loopback_ports
            .iter()
            .copied()
            .collect();
        if self
            .sandbox
            .network
            .allowed_loopback_ports
            .iter()
            .any(|p| !base_ports.contains(p))
        {
            return true;
        }

        // Env & Fallback & Escalation
        if self.sandbox.env.mode > baseline.sandbox.env.mode {
            return true;
        }
        if adds_entry(&self.sandbox.env.pass_env, &baseline.sandbox.env.pass_env) {
            return true;
        }
        if removes_entry(&self.sandbox.env.deny_env, &baseline.sandbox.env.deny_env) {
            return true;
        }
        if self.sandbox.fallback > baseline.sandbox.fallback {
            return true;
        }
        if self.sandbox.allow_escalation && !baseline.sandbox.allow_escalation {
            return true;
        }

        // Approval & Shell rules
        if self.approval.mode == ApprovalMode::BypassAll
            && baseline.approval.mode != ApprovalMode::BypassAll
        {
            return true;
        }
        if adds_entry(
            &self.approval.shell_rules.unsandboxed_allow,
            &baseline.approval.shell_rules.unsandboxed_allow,
        ) {
            return true;
        }
        if removes_entry(
            &self.approval.shell_rules.deny,
            &baseline.approval.shell_rules.deny,
        ) {
            return true;
        }
        if removes_entry(&self.approval.deny_tools, &baseline.approval.deny_tools) {
            return true;
        }

        false
    }

    /// True if `self` relaxes interactive approval requirements compared to `baseline`
    /// (adding auto-approve packs/tools/shell allow rules, removing shell ask rules,
    /// or moving from `NeverAsk` to `Ask`/`BypassAll`).
    ///
    /// Used by `VolvoxCore` to enforce `CallerIdentity::require_approvals()` on remote
    /// `UpdateSession` / `UpdateWorkspace` calls so principals with `allow_approvals = false`
    /// cannot bypass approval restrictions by mutating session/workspace policy.
    pub fn widens_approvals_compared_to(&self, baseline: &Self) -> bool {
        let adds_entry = |curr: &[String], base: &[String]| {
            let base_set: BTreeSet<&str> = base.iter().map(String::as_str).collect();
            curr.iter().any(|x| !base_set.contains(x.as_str()))
        };
        let removes_entry = |curr: &[String], base: &[String]| {
            let curr_set: BTreeSet<&str> = curr.iter().map(String::as_str).collect();
            base.iter().any(|x| !curr_set.contains(x.as_str()))
        };

        if self.approval.mode == ApprovalMode::BypassAll
            && baseline.approval.mode != ApprovalMode::BypassAll
        {
            return true;
        }
        if baseline.approval.mode == ApprovalMode::NeverAsk
            && self.approval.mode != ApprovalMode::NeverAsk
        {
            return true;
        }
        if adds_entry(
            &self.approval.auto_approve_packs,
            &baseline.approval.auto_approve_packs,
        ) {
            return true;
        }
        if adds_entry(
            &self.approval.auto_approve_tools,
            &baseline.approval.auto_approve_tools,
        ) {
            return true;
        }
        if adds_entry(
            &self.approval.shell_rules.allow,
            &baseline.approval.shell_rules.allow,
        ) {
            return true;
        }
        if removes_entry(
            &self.approval.shell_rules.ask,
            &baseline.approval.shell_rules.ask,
        ) {
            return true;
        }

        false
    }

    /// Convert to Protobuf `pb::ExecutionPolicy`.
    pub fn to_proto(&self) -> pb::ExecutionPolicy {
        pb::ExecutionPolicy {
            capabilities: Some(pb::CapabilityPolicy {
                enabled_packs: self.capabilities.enabled_packs.clone(),
            }),
            sandbox: Some(pb::SandboxPolicy {
                mode: match self.sandbox.mode {
                    SandboxMode::ReadOnly => pb::SandboxMode::ReadOnly as i32,
                    SandboxMode::WorkspaceWrite => pb::SandboxMode::WorkspaceWrite as i32,
                    SandboxMode::Unrestricted => pb::SandboxMode::Unrestricted as i32,
                },
                filesystem: Some(pb::FilesystemPolicy {
                    read_boundary: match self.sandbox.filesystem.read_boundary {
                        ReadBoundary::HostExceptDenied => pb::ReadBoundary::HostExceptDenied as i32,
                        ReadBoundary::WorkspaceOnly => pb::ReadBoundary::WorkspaceOnly as i32,
                    },
                    toolchain_mounts: match self.sandbox.filesystem.toolchain_mounts {
                        ToolchainMountMode::AutoReadOnly => {
                            pb::ToolchainMountMode::AutoReadOnly as i32
                        }
                        ToolchainMountMode::None => pb::ToolchainMountMode::None as i32,
                    },
                    extra_read_paths: self.sandbox.filesystem.extra_read_paths.clone(),
                    extra_write_paths: self.sandbox.filesystem.extra_write_paths.clone(),
                    deny_read_paths: self.sandbox.filesystem.deny_read_paths.clone(),
                    deny_write_paths: self.sandbox.filesystem.deny_write_paths.clone(),
                    allow_vcs_metadata_write: self.sandbox.filesystem.allow_vcs_metadata_write,
                }),
                network: Some(pb::NetworkPolicy {
                    shell_mode: net_mode_to_proto(self.sandbox.network.shell_mode),
                    web_fetch_mode: net_mode_to_proto(self.sandbox.network.web_fetch_mode),
                    private_network: match self.sandbox.network.private_network {
                        PrivateNetworkPolicy::Ask => pb::PrivateNetworkPolicy::Ask as i32,
                        PrivateNetworkPolicy::Deny => pb::PrivateNetworkPolicy::Deny as i32,
                        PrivateNetworkPolicy::Allow => pb::PrivateNetworkPolicy::Allow as i32,
                    },
                    builtin_web_allowlist: match self.sandbox.network.builtin_web_allowlist {
                        BuiltinWebAllowlistMode::SearchAndDevDocs => {
                            pb::BuiltinWebAllowlistMode::SearchAndDevDocs as i32
                        }
                        BuiltinWebAllowlistMode::Disabled => {
                            pb::BuiltinWebAllowlistMode::Disabled as i32
                        }
                    },
                    deny_domains: self.sandbox.network.deny_domains.clone(),
                    deny_cidrs: self.sandbox.network.deny_cidrs.clone(),
                    allow_domains: self.sandbox.network.allow_domains.clone(),
                    allow_cidrs: self.sandbox.network.allow_cidrs.clone(),
                    allowed_loopback_ports: self
                        .sandbox
                        .network
                        .allowed_loopback_ports
                        .iter()
                        .map(|&p| u32::from(p))
                        .collect(),
                }),
                env: Some(pb::EnvPolicy {
                    mode: match self.sandbox.env.mode {
                        EnvIsolationMode::Scrubbed => pb::EnvIsolationMode::Scrubbed as i32,
                        EnvIsolationMode::InheritMinusSecrets => {
                            pb::EnvIsolationMode::InheritMinusSecrets as i32
                        }
                        EnvIsolationMode::InheritAll => pb::EnvIsolationMode::InheritAll as i32,
                    },
                    pass_env: self.sandbox.env.pass_env.clone(),
                    deny_env: self.sandbox.env.deny_env.clone(),
                }),
                fallback: match self.sandbox.fallback {
                    SandboxFallbackPolicy::FailClosed => {
                        pb::SandboxFallbackPolicy::FailClosed as i32
                    }
                    SandboxFallbackPolicy::AllowDegradedBackend => {
                        pb::SandboxFallbackPolicy::AllowDegradedBackend as i32
                    }
                    SandboxFallbackPolicy::PromptUnsandboxed => {
                        pb::SandboxFallbackPolicy::PromptUnsandboxed as i32
                    }
                    SandboxFallbackPolicy::AllowUnsandboxedWithWarning => {
                        pb::SandboxFallbackPolicy::AllowUnsandboxedWithWarning as i32
                    }
                },
                allow_escalation: self.sandbox.allow_escalation,
            }),
            approval: Some(pb::ApprovalPolicy {
                mode: match self.approval.mode {
                    ApprovalMode::Ask => pb::ApprovalMode::Ask as i32,
                    ApprovalMode::NeverAsk => pb::ApprovalMode::NeverAsk as i32,
                    ApprovalMode::BypassAll => pb::ApprovalMode::BypassAll as i32,
                },
                auto_approve_packs: self.approval.auto_approve_packs.clone(),
                auto_approve_tools: self.approval.auto_approve_tools.clone(),
                deny_tools: self.approval.deny_tools.clone(),
                shell_rules: Some(pb::ShellCommandRules {
                    deny: self.approval.shell_rules.deny.clone(),
                    ask: self.approval.shell_rules.ask.clone(),
                    allow: self.approval.shell_rules.allow.clone(),
                    unsandboxed_allow: self.approval.shell_rules.unsandboxed_allow.clone(),
                }),
            }),
        }
    }

    /// Decode from Protobuf `pb::ExecutionPolicy`, applying safe defaults for any omitted/unspecified fields.
    pub fn from_proto(proto: &pb::ExecutionPolicy) -> Self {
        let capabilities = proto
            .capabilities
            .as_ref()
            .map(|c| CapabilityPolicy {
                enabled_packs: c.enabled_packs.clone(),
            })
            .unwrap_or_default();

        let sandbox = proto
            .sandbox
            .as_ref()
            .map(|s| {
                let mode = match pb::SandboxMode::try_from(s.mode)
                    .unwrap_or(pb::SandboxMode::Unspecified)
                {
                    pb::SandboxMode::ReadOnly => SandboxMode::ReadOnly,
                    pb::SandboxMode::WorkspaceWrite | pb::SandboxMode::Unspecified => {
                        SandboxMode::WorkspaceWrite
                    }
                    pb::SandboxMode::Unrestricted => SandboxMode::Unrestricted,
                };
                let filesystem = s
                    .filesystem
                    .as_ref()
                    .map(|f| FilesystemPolicy {
                        read_boundary: match pb::ReadBoundary::try_from(f.read_boundary)
                            .unwrap_or(pb::ReadBoundary::Unspecified)
                        {
                            pb::ReadBoundary::WorkspaceOnly => ReadBoundary::WorkspaceOnly,
                            pb::ReadBoundary::HostExceptDenied | pb::ReadBoundary::Unspecified => {
                                ReadBoundary::HostExceptDenied
                            }
                        },
                        toolchain_mounts: match pb::ToolchainMountMode::try_from(f.toolchain_mounts)
                            .unwrap_or(pb::ToolchainMountMode::Unspecified)
                        {
                            pb::ToolchainMountMode::None => ToolchainMountMode::None,
                            pb::ToolchainMountMode::AutoReadOnly
                            | pb::ToolchainMountMode::Unspecified => {
                                ToolchainMountMode::AutoReadOnly
                            }
                        },
                        extra_read_paths: f.extra_read_paths.clone(),
                        extra_write_paths: f.extra_write_paths.clone(),
                        deny_read_paths: f.deny_read_paths.clone(),
                        deny_write_paths: f.deny_write_paths.clone(),
                        allow_vcs_metadata_write: f.allow_vcs_metadata_write,
                    })
                    .unwrap_or_default();
                let network = s
                    .network
                    .as_ref()
                    .map(|n| NetworkPolicy {
                        shell_mode: net_mode_from_proto(n.shell_mode, NetworkMode::AllowPublic),
                        web_fetch_mode: net_mode_from_proto(
                            n.web_fetch_mode,
                            NetworkMode::AllowPublic,
                        ),
                        private_network: match pb::PrivateNetworkPolicy::try_from(n.private_network)
                            .unwrap_or(pb::PrivateNetworkPolicy::Unspecified)
                        {
                            pb::PrivateNetworkPolicy::Deny => PrivateNetworkPolicy::Deny,
                            pb::PrivateNetworkPolicy::Allow => PrivateNetworkPolicy::Allow,
                            pb::PrivateNetworkPolicy::Ask
                            | pb::PrivateNetworkPolicy::Unspecified => PrivateNetworkPolicy::Ask,
                        },
                        builtin_web_allowlist: match pb::BuiltinWebAllowlistMode::try_from(
                            n.builtin_web_allowlist,
                        )
                        .unwrap_or(pb::BuiltinWebAllowlistMode::Unspecified)
                        {
                            pb::BuiltinWebAllowlistMode::Disabled => {
                                BuiltinWebAllowlistMode::Disabled
                            }
                            pb::BuiltinWebAllowlistMode::SearchAndDevDocs
                            | pb::BuiltinWebAllowlistMode::Unspecified => {
                                BuiltinWebAllowlistMode::SearchAndDevDocs
                            }
                        },
                        deny_domains: n.deny_domains.clone(),
                        deny_cidrs: n.deny_cidrs.clone(),
                        allow_domains: n.allow_domains.clone(),
                        allow_cidrs: n.allow_cidrs.clone(),
                        allowed_loopback_ports: n
                            .allowed_loopback_ports
                            .iter()
                            .filter_map(|&p| u16::try_from(p).ok())
                            .collect(),
                    })
                    .unwrap_or_default();
                let env =
                    s.env
                        .as_ref()
                        .map(|e| EnvPolicy {
                            mode: match pb::EnvIsolationMode::try_from(e.mode)
                                .unwrap_or(pb::EnvIsolationMode::Unspecified)
                            {
                                pb::EnvIsolationMode::InheritMinusSecrets => {
                                    EnvIsolationMode::InheritMinusSecrets
                                }
                                pb::EnvIsolationMode::InheritAll => EnvIsolationMode::InheritAll,
                                pb::EnvIsolationMode::Scrubbed
                                | pb::EnvIsolationMode::Unspecified => EnvIsolationMode::Scrubbed,
                            },
                            pass_env: e.pass_env.clone(),
                            deny_env: e.deny_env.clone(),
                        })
                        .unwrap_or_default();
                let fallback = match pb::SandboxFallbackPolicy::try_from(s.fallback)
                    .unwrap_or(pb::SandboxFallbackPolicy::Unspecified)
                {
                    pb::SandboxFallbackPolicy::AllowDegradedBackend => {
                        SandboxFallbackPolicy::AllowDegradedBackend
                    }
                    pb::SandboxFallbackPolicy::PromptUnsandboxed => {
                        SandboxFallbackPolicy::PromptUnsandboxed
                    }
                    pb::SandboxFallbackPolicy::AllowUnsandboxedWithWarning => {
                        SandboxFallbackPolicy::AllowUnsandboxedWithWarning
                    }
                    pb::SandboxFallbackPolicy::FailClosed
                    | pb::SandboxFallbackPolicy::Unspecified => SandboxFallbackPolicy::FailClosed,
                };
                SandboxPolicy {
                    mode,
                    filesystem,
                    network,
                    env,
                    fallback,
                    allow_escalation: s.allow_escalation,
                }
            })
            .unwrap_or_default();

        let approval = proto
            .approval
            .as_ref()
            .map(|a| {
                let mode = match pb::ApprovalMode::try_from(a.mode)
                    .unwrap_or(pb::ApprovalMode::Unspecified)
                {
                    pb::ApprovalMode::Ask | pb::ApprovalMode::Unspecified => ApprovalMode::Ask,
                    pb::ApprovalMode::NeverAsk => ApprovalMode::NeverAsk,
                    pb::ApprovalMode::BypassAll => ApprovalMode::BypassAll,
                };
                let shell_rules = a
                    .shell_rules
                    .as_ref()
                    .map(|r| ShellCommandRules {
                        deny: r.deny.clone(),
                        ask: r.ask.clone(),
                        allow: r.allow.clone(),
                        unsandboxed_allow: r.unsandboxed_allow.clone(),
                    })
                    .unwrap_or_default();
                ApprovalPolicy {
                    mode,
                    auto_approve_packs: a.auto_approve_packs.clone(),
                    auto_approve_tools: a.auto_approve_tools.clone(),
                    deny_tools: a.deny_tools.clone(),
                    shell_rules,
                }
            })
            .unwrap_or_default();

        Self {
            capabilities,
            sandbox,
            approval,
        }
    }
}

fn push_unique(target: &mut Vec<String>, items: &[String]) -> bool {
    let mut changed = false;
    for raw in items {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !target.iter().any(|existing| existing == trimmed) {
            target.push(trimmed.to_string());
            changed = true;
        }
    }
    changed
}

fn net_mode_to_proto(mode: NetworkMode) -> i32 {
    match mode {
        NetworkMode::Off => pb::NetworkMode::Off as i32,
        NetworkMode::Allowlist => pb::NetworkMode::Allowlist as i32,
        NetworkMode::AllowPublic => pb::NetworkMode::AllowPublic as i32,
        NetworkMode::Unrestricted => pb::NetworkMode::Unrestricted as i32,
    }
}

fn net_mode_from_proto(raw: i32, default: NetworkMode) -> NetworkMode {
    match pb::NetworkMode::try_from(raw).unwrap_or(pb::NetworkMode::Unspecified) {
        pb::NetworkMode::Off => NetworkMode::Off,
        pb::NetworkMode::Allowlist => NetworkMode::Allowlist,
        pb::NetworkMode::AllowPublic => NetworkMode::AllowPublic,
        pb::NetworkMode::Unrestricted => NetworkMode::Unrestricted,
        pb::NetworkMode::Unspecified => default,
    }
}

fn adds_entry(candidate: &[String], baseline: &[String]) -> bool {
    let base: BTreeSet<&str> = baseline.iter().map(|s| s.trim()).collect();
    candidate
        .iter()
        .map(|s| s.trim())
        .any(|item| !item.is_empty() && !base.contains(item))
}

fn removes_entry(candidate: &[String], baseline: &[String]) -> bool {
    let cand: BTreeSet<&str> = candidate.iter().map(|s| s.trim()).collect();
    baseline
        .iter()
        .map(|s| s.trim())
        .any(|item| !item.is_empty() && !cand.contains(item))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_coding_allows_public_internet_for_shell_and_web_fetch() {
        let def = ExecutionPolicy::default_coding();
        assert_eq!(def.sandbox.network.shell_mode, NetworkMode::AllowPublic);
        assert_eq!(def.sandbox.network.web_fetch_mode, NetworkMode::AllowPublic);
        assert_eq!(
            def.sandbox.network.private_network,
            PrivateNetworkPolicy::Ask
        );

        // Unspecified network modes in proto decode to AllowPublic as well.
        let mut pb_pol = def.to_proto();
        if let Some(net) = pb_pol.sandbox.as_mut().and_then(|s| s.network.as_mut()) {
            net.shell_mode = pb::NetworkMode::Unspecified as i32;
            net.web_fetch_mode = pb::NetworkMode::Unspecified as i32;
        }
        let decoded = ExecutionPolicy::from_proto(&pb_pol);
        assert_eq!(decoded.sandbox.network.shell_mode, NetworkMode::AllowPublic);
        assert_eq!(
            decoded.sandbox.network.web_fetch_mode,
            NetworkMode::AllowPublic
        );
    }

    #[test]
    fn proto_roundtrip_preserves_all_presets() {
        for preset in [
            ExecutionPolicy::default_coding(),
            ExecutionPolicy::auto_in_sandbox(),
            ExecutionPolicy::read_only(),
            ExecutionPolicy::strict(),
            ExecutionPolicy::ci_headless(),
            ExecutionPolicy::yolo(),
            ExecutionPolicy::notebook(),
            ExecutionPolicy::assistant(),
            ExecutionPolicy::chat(),
        ] {
            let pb_pol = preset.to_proto();
            let decoded = ExecutionPolicy::from_proto(&pb_pol);
            assert_eq!(decoded, preset);
        }
    }

    #[test]
    fn yolo_detection_requires_both_bypass_and_unrestricted() {
        let yolo = ExecutionPolicy::yolo();
        assert!(yolo.is_yolo());
        assert!(yolo.requires_local_owner());

        let mut partial = ExecutionPolicy::default_coding();
        partial.sandbox.mode = SandboxMode::Unrestricted;
        assert!(!partial.is_yolo());
        assert!(partial.requires_local_owner());

        let mut partial2 = ExecutionPolicy::default_coding();
        partial2.approval.mode = ApprovalMode::BypassAll;
        assert!(!partial2.is_yolo());
        assert!(partial2.requires_local_owner());
    }

    #[test]
    fn subagent_attenuation_never_widens() {
        use crate::tools::SubagentMode;

        let mut parent = ExecutionPolicy::default_coding();
        parent.set_pack(PACK_SCHEDULE, true);
        parent.set_pack(PACK_KNOWLEDGE, true);
        parent.sandbox.filesystem.read_boundary = ReadBoundary::WorkspaceOnly;
        parent.sandbox.filesystem.extra_write_paths = vec!["/tmp/extra".into()];
        parent.sandbox.network.shell_mode = NetworkMode::AllowPublic;

        for ro_mode in [SubagentMode::Explore, SubagentMode::Review] {
            let child = parent.attenuate_for_subagent(ro_mode);
            assert_eq!(child.sandbox.mode, SandboxMode::ReadOnly);
            assert_eq!(
                child.sandbox.filesystem.read_boundary,
                ReadBoundary::WorkspaceOnly
            );
            assert!(child.sandbox.filesystem.extra_write_paths.is_empty());
            assert_eq!(child.sandbox.network.shell_mode, NetworkMode::Off);
            assert!(!child.sandbox.allow_escalation);
            assert!(!child.has_pack(PACK_DELEGATE));
            assert!(!child.has_pack(PACK_INTERACT));
            assert!(!child.has_pack(PACK_SCHEDULE));
            assert!(!child.has_pack(PACK_FS_EDIT));
            assert!(!child.has_pack(PACK_SHELL));
            assert!(child.has_pack(PACK_FS_READ));
            assert!(child.has_pack(PACK_BROWSER));
            assert!(!child.widens_sandbox_compared_to(&parent));
            let excluded = ExecutionPolicy::excluded_tools_for_subagent(ro_mode);
            assert!(excluded.contains(&"browser_control"));
            assert!(excluded.contains(&"save_note"));
        }

        let verify_excluded = ExecutionPolicy::excluded_tools_for_subagent(SubagentMode::Verify);
        assert!(verify_excluded.contains(&"browser_control"));
        assert!(verify_excluded.contains(&"save_note"));
        assert!(ExecutionPolicy::excluded_tools_for_subagent(SubagentMode::Edit).is_empty());

        let verify_child = parent.attenuate_for_subagent(SubagentMode::Verify);
        assert_eq!(verify_child.sandbox.mode, parent.sandbox.mode);
        assert!(!verify_child.has_pack(PACK_DELEGATE));
        assert!(!verify_child.has_pack(PACK_INTERACT));
        assert!(!verify_child.has_pack(PACK_SCHEDULE));
        assert!(!verify_child.has_pack(PACK_FS_EDIT));
        assert!(verify_child.has_pack(PACK_SHELL));
        assert!(verify_child.has_pack(PACK_FS_READ));
        assert!(!verify_child.widens_sandbox_compared_to(&parent));

        let edit_child = parent.attenuate_for_subagent(SubagentMode::Edit);
        assert!(!edit_child.has_pack(PACK_DELEGATE));
        assert!(!edit_child.has_pack(PACK_INTERACT));
        assert!(!edit_child.has_pack(PACK_SCHEDULE));
        assert!(edit_child.has_pack(PACK_FS_EDIT));
        assert!(edit_child.has_pack(PACK_SHELL));
        assert!(!edit_child.widens_sandbox_compared_to(&parent));
    }

    #[test]
    fn widens_sandbox_catches_every_axis() {
        let base = ExecutionPolicy::strict();
        assert!(!base.widens_sandbox_compared_to(&base));

        // Tightening default_coding -> strict is NOT widening
        let def = ExecutionPolicy::default_coding();
        assert!(!base.widens_sandbox_compared_to(&def));
        // Widening strict -> default_coding IS widening
        assert!(def.widens_sandbox_compared_to(&base));

        // Extra write path
        let mut p = def.clone();
        p.sandbox.filesystem.extra_write_paths.push("/etc".into());
        assert!(p.widens_sandbox_compared_to(&def));

        // Removing deny_read
        let mut with_deny = def.clone();
        with_deny
            .sandbox
            .filesystem
            .deny_read_paths
            .push("**/.env".into());
        assert!(!with_deny.widens_sandbox_compared_to(&def));
        assert!(def.widens_sandbox_compared_to(&with_deny));

        // Allowing VCS write
        let mut vcs = def.clone();
        vcs.sandbox.filesystem.allow_vcs_metadata_write = true;
        assert!(vcs.widens_sandbox_compared_to(&def));

        // Adding allow_domain / allow_cidr / loopback port
        let mut net = def.clone();
        net.sandbox.network.allow_domains.push("example.com".into());
        assert!(net.widens_sandbox_compared_to(&def));

        let mut port = def.clone();
        port.sandbox.network.allowed_loopback_ports.push(3000);
        assert!(port.widens_sandbox_compared_to(&def));

        // Adding unsandboxed_allow
        let mut unsand = def.clone();
        unsand
            .approval
            .shell_rules
            .unsandboxed_allow
            .push("docker".into());
        assert!(unsand.widens_sandbox_compared_to(&def));

        // Removing shell deny
        let mut with_shell_deny = def.clone();
        with_shell_deny
            .approval
            .shell_rules
            .deny
            .push("rm -rf".into());
        assert!(def.widens_sandbox_compared_to(&with_shell_deny));
    }
}
