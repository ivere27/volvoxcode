//! Tool permissions (`/permissions`), interactive permissions modal, and OS sandbox (`/sandbox`).
use super::CommandSpec;
use crate::{
    agent::sandbox::{ApprovalMode, ExecutionPolicy, NetworkMode, ReadBoundary, SandboxMode},
    core::model::{
        PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_INTERACT, PACK_KNOWLEDGE,
        PACK_SHELL,
    },
    rpc::{client::RpcRequest, pb},
    tui::{
        canvas::Canvas,
        hit_map::HitMap,
        layout::{Placement, Rect},
        reducer::{EffectSink, State},
        theme::Theme,
        ui::{
            overlay::Overlay,
            simple_menu::{
                list_nav_key, move_index, render_simple_list, simple_list_placement, PickerAction,
                SimpleMenu, SimpleMenuItem,
            },
        },
        worker::{Command, PolicyRollbackDisk, RpcTag, SessionPolicySnapshot},
    },
};
use crossterm::event::{self, KeyCode};

pub(super) const SPEC_PERMISSIONS: CommandSpec = CommandSpec {
    name: "/permissions",
    aliases: &["/permission", "/perm"],
    summary:
        "Configure tool permissions and shell rules (readonly|strict|default|auto|rules|allow|deny)",
    subcommands: &[
        "readonly", "strict", "default", "auto", "all", "rules", "allow", "deny", "rm-allow",
        "rm-deny",
    ],
    run: run_permissions,
};

pub(super) const SPEC_SANDBOX: CommandSpec = CommandSpec {
    name: "/sandbox",
    aliases: &[],
    summary: "Open sandbox picker or switch preset (status|help|default|auto|read-only|strict|net off|allowlist|public)",
    subcommands: &["status", "help", "default", "auto", "read-only", "strict", "net"],
    run: run_sandbox,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum PermissionKind {
    Read,
    Edit,
    Shell,
    Browser,
    Subagent,
}

const PERMISSION_ORDER: [(PermissionKind, &str, &str); 5] = [
    (
        PermissionKind::Read,
        PACK_FS_READ,
        "read      File search, read & AST (find_files, grep_search, read_file, code_outline)",
    ),
    (
        PermissionKind::Edit,
        PACK_FS_EDIT,
        "edit      File modify & create (edit_file, write_file)",
    ),
    (
        PermissionKind::Shell,
        PACK_SHELL,
        "shell     Shell & processes (run_shell, start_process, …)",
    ),
    (
        PermissionKind::Browser,
        PACK_BROWSER,
        "browser   Web fetch & Chrome control (web_fetch, browser_control, …)",
    ),
    (
        PermissionKind::Subagent,
        PACK_DELEGATE,
        "subagent  Worker sub-agents (spawn_agent; explore/review follow read auto; /subagent to route)",
    ),
];

pub(in crate::tui) struct PermissionsOverlay {
    pub policy: ExecutionPolicy,
    pub selected: usize,
}

impl PermissionsOverlay {
    pub(in crate::tui) fn new(policy: ExecutionPolicy, selected: usize) -> Self {
        Self {
            policy,
            selected: selected.min(PERMISSION_ORDER.len() - 1),
        }
    }

    pub(in crate::tui) fn title(&self) -> String {
        let rules_suffix = if self.policy.approval.shell_rules.is_empty() {
            String::new()
        } else {
            format!(
                " · shell rules: {} allow / {} deny",
                self.policy.approval.shell_rules.allow.len(),
                self.policy.approval.shell_rules.deny.len()
            )
        };
        format!(
            "Permissions{rules_suffix} · ↑↓/jk move · Space use · a/←→ auto · Enter save · Esc cancel"
        )
    }

    pub(in crate::tui) fn row_labels(&self) -> Vec<String> {
        let use_mark = |on: bool| if on { "[x]" } else { "[ ]" };
        PERMISSION_ORDER
            .iter()
            .map(|&(_, pack, desc)| {
                let on = self.policy.has_pack(pack);
                let state = pack_auto_state(&self.policy, pack);
                let auto_mark = match state {
                    PackAutoState::Disabled => "[-]",
                    PackAutoState::Manual => "[ ]",
                    PackAutoState::Partial => "[~]",
                    PackAutoState::Full => "[x]",
                };
                let label_desc = if on
                    && !self.policy.is_yolo()
                    && self.policy.approval.mode != ApprovalMode::BypassAll
                {
                    let tools = crate::tools::catalog::tool_names_for_pack(pack);
                    let mut auto_list = Vec::new();
                    let mut ask_list = Vec::new();
                    let mut deny_list = Vec::new();
                    for t in tools {
                        if self.policy.is_tool_denied(t) {
                            deny_list.push(t);
                        } else if self.policy.is_pack_auto_approved(pack)
                            || self.policy.is_tool_auto_approved(t)
                        {
                            auto_list.push(t);
                        } else {
                            ask_list.push(t);
                        }
                    }
                    if state == PackAutoState::Partial || !deny_list.is_empty() {
                        let base = desc.split(" (").next().unwrap_or(desc);
                        let mut sections = Vec::new();
                        if !auto_list.is_empty() {
                            sections.push(format!("auto: {}", auto_list.join(", ")));
                        }
                        if !ask_list.is_empty() {
                            sections.push(format!("ask: {}", ask_list.join(", ")));
                        }
                        if !deny_list.is_empty() {
                            sections.push(format!("deny: {}", deny_list.join(", ")));
                        }
                        format!("{base} ({})", sections.join("; "))
                    } else {
                        desc.to_owned()
                    }
                } else {
                    desc.to_owned()
                };
                format!("{} use  {auto_mark} auto   {label_desc}", use_mark(on))
            })
            .collect()
    }

    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        move_index(&mut self.selected, PERMISSION_ORDER.len(), up);
    }

    pub(in crate::tui) fn toggle_use(&mut self) {
        let pack = PERMISSION_ORDER[self.selected].1;
        let cur = self.policy.has_pack(pack);
        self.policy.set_pack(pack, !cur);
    }

    pub(in crate::tui) fn toggle_auto(&mut self) {
        let pack = PERMISSION_ORDER[self.selected].1;
        match pack_auto_state(&self.policy, pack) {
            PackAutoState::Disabled => {
                self.policy.set_pack(pack, true);
                set_pack_auto_clean(&mut self.policy, pack, true);
            }
            PackAutoState::Manual => {
                set_pack_auto_clean(&mut self.policy, pack, true);
            }
            PackAutoState::Partial => {
                // If the pack itself is already auto-approved (Partial due to `deny_tools`),
                // toggle auto off so the row does not get stuck in Partial.
                if self.policy.is_pack_auto_approved(pack) {
                    set_pack_auto_clean(&mut self.policy, pack, false);
                } else {
                    set_pack_auto_clean(&mut self.policy, pack, true);
                }
            }
            PackAutoState::Full => {
                set_pack_auto_clean(&mut self.policy, pack, false);
            }
        }
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        simple_list_placement(PERMISSION_ORDER.len())
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        let title = self.title();
        let owned = self.row_labels();
        let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
        render_simple_list(
            &title,
            false,
            &refs,
            self.selected,
            canvas,
            rect,
            hit_map,
            theme,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum PackAutoState {
    Disabled,
    Manual,
    Partial,
    Full,
}

pub(in crate::tui) fn pack_auto_state(policy: &ExecutionPolicy, pack: &str) -> PackAutoState {
    if !policy.has_pack(pack) {
        return PackAutoState::Disabled;
    }
    if policy.is_yolo() || policy.approval.mode == ApprovalMode::BypassAll {
        return PackAutoState::Full;
    }
    let tools = crate::tools::catalog::tool_names_for_pack(pack);
    if policy.is_pack_auto_approved(pack) {
        let has_denied = tools.iter().any(|&t| policy.is_tool_denied(t));
        return if has_denied {
            PackAutoState::Partial
        } else {
            PackAutoState::Full
        };
    }
    if tools.is_empty() {
        return PackAutoState::Manual;
    }
    let auto_count = tools
        .iter()
        .filter(|&&t| policy.is_tool_auto_approved(t) && !policy.is_tool_denied(t))
        .count();
    if auto_count == 0 {
        PackAutoState::Manual
    } else if auto_count == tools.len() {
        PackAutoState::Full
    } else {
        PackAutoState::Partial
    }
}

fn set_pack_auto_clean(policy: &mut ExecutionPolicy, pack: &str, enabled: bool) {
    policy.set_pack_auto_approved(pack, enabled);
    for tool in crate::tools::catalog::tool_names_for_pack(pack) {
        policy.set_tool_auto_approved(tool, false);
    }
}

fn run_sandbox(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (arg, ""),
    };
    match subcmd {
        "" => state.open_sandbox_menu(),
        "help" => {
            state.log_heading("Sandbox Help");
            state.log("/sandbox                 Open interactive sandbox & shell-network picker");
            state.log("/sandbox status          Show OS driver capabilities and active policy");
            state.log("/sandbox default         Workspace write, public net, Y/N for edit & shell");
            state.log("/sandbox auto            Workspace write, public net, auto-approve inside sandbox");
            state.log("/sandbox read-only       No file writes, safe codebase inspection");
            state.log("/sandbox strict          Workspace-only read, no web_fetch, no escalation, Y/N");
            state.log("/sandbox net off         Block shell network (web_fetch uses built-in dev/docs allowlist)");
            state.log("/sandbox net allowlist   Allow shell & web_fetch only to allowlisted domains");
            state.log("/sandbox net public      Allow public internet for shell & web_fetch (private/LAN/metadata IPs blocked)");
        }
        "status" => {
            let caps = crate::agent::sandbox::probe_host_sandbox();
            let driver = crate::rpc::pb::SandboxDriverKind::try_from(caps.active_driver)
                .map(|d| format!("{d:?}"))
                .unwrap_or_else(|_| "Unknown".into());
            let pol = state.session.options.effective_policy();
            state.log_heading("Sandbox");
            state.log(&format!(
                "Driver: {driver} (available={}, degraded={}, net_iso={}, proxy={})",
                caps.available,
                caps.degraded,
                caps.supports_network_isolation,
                caps.supports_domain_proxy
            ));
            state.log(&format!("Active policy: {}", pol.summary()));
            state.log(&format!(
                "Network modes: shell={:?}, web_fetch={:?}, private={:?}",
                pol.sandbox.network.shell_mode,
                pol.sandbox.network.web_fetch_mode,
                pol.sandbox.network.private_network
            ));
            if !pol.sandbox.filesystem.extra_write_paths.is_empty() {
                state.log(&format!(
                    "Extra write dirs: {}",
                    pol.sandbox.filesystem.extra_write_paths.join(", ")
                ));
            }
            if !pol.sandbox.network.allow_domains.is_empty() {
                state.log(&format!(
                    "Allow domains: {}",
                    pol.sandbox.network.allow_domains.join(", ")
                ));
            }
            if let Some(reason) = caps.unavailable_reason {
                state.log(&format!("Unavailable reason: {reason}"));
            }
            if let Some(hint) = caps.remediation_hint {
                state.log(&format!("Hint: {hint}"));
            }
        }
        "default" => {
            let mut pol = ExecutionPolicy::default_coding();
            pol.approval.shell_rules = state.session.options.policy.approval.shell_rules.clone();
            state.apply_policy(pol, sink);
        }
        "auto" | "auto-in-sandbox" => {
            let mut pol = ExecutionPolicy::auto_in_sandbox();
            pol.approval.shell_rules = state.session.options.policy.approval.shell_rules.clone();
            state.apply_policy(pol, sink);
        }
        "read-only" | "readonly" => {
            let mut pol = ExecutionPolicy::read_only();
            pol.approval.shell_rules = state.session.options.policy.approval.shell_rules.clone();
            state.apply_policy(pol, sink);
        }
        "strict" => {
            let mut pol = ExecutionPolicy::strict();
            pol.approval.shell_rules = state.session.options.policy.approval.shell_rules.clone();
            state.apply_policy(pol, sink);
        }
        "net" => {
            let mut pol = state.session.options.effective_policy();
            match rest {
                "off" => {
                    pol.sandbox.network.shell_mode = NetworkMode::Off;
                    if pol.sandbox.network.web_fetch_mode != NetworkMode::Off {
                        pol.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;
                    }
                    state.apply_policy(pol, sink);
                }
                "allowlist" => {
                    pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
                    pol.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;
                    state.apply_policy(pol, sink);
                }
                "public" | "allow-public" => {
                    pol.sandbox.network.shell_mode = NetworkMode::AllowPublic;
                    pol.sandbox.network.web_fetch_mode = NetworkMode::AllowPublic;
                    state.apply_policy(pol, sink);
                }
                _ => state.log("Usage: /sandbox net off|allowlist|public"),
            }
        }
        _ => state.log("Usage: /sandbox [status|help|default|auto|read-only|strict|net off|net allowlist|net public]"),
    }
    false
}

fn run_permissions(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (arg, ""),
    };
    if arg.is_empty() {
        let current = state.session.options.effective_policy();
        state.open_permissions(current, 0);
    } else if subcmd == "rules" && rest.is_empty() {
        let rules = &state.session.options.policy.approval.shell_rules;
        let allow = if rules.allow.is_empty() {
            "(none)".to_owned()
        } else {
            rules.allow.join(", ")
        };
        let deny = if rules.deny.is_empty() {
            "(none)".to_owned()
        } else {
            rules.deny.join(", ")
        };
        state.log(&format!("Shell rules — allow: {allow} | deny: {deny}"));
    } else if subcmd == "allow" {
        if rest.is_empty() {
            state.log("Usage: /permissions allow <pattern>");
        } else if !state
            .session
            .options
            .policy
            .approval
            .shell_rules
            .allow
            .iter()
            .any(|p| p == rest)
        {
            let previous = state.policy_snapshot();
            state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .allow
                .push(rest.to_owned());
            if let Some(data) = &state.session.preferences {
                if let Err(e) =
                    data.set_shell_rules(state.session.options.policy.approval.shell_rules.clone())
                {
                    state.log_error(&format!("Shell allow rule could not be saved: {e}"));
                }
            }
            state.sync_active_session_policy(previous, PolicyRollbackDisk::ShellRules, sink);
            state.log(&format!("Added shell allow rule: {rest}"));
        } else {
            state.log(&format!("Shell allow rule already exists: {rest}"));
        }
    } else if subcmd == "deny" {
        if rest.is_empty() {
            state.log("Usage: /permissions deny <pattern>");
        } else if !state
            .session
            .options
            .policy
            .approval
            .shell_rules
            .deny
            .iter()
            .any(|p| p == rest)
        {
            let previous = state.policy_snapshot();
            state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .deny
                .push(rest.to_owned());
            if let Some(data) = &state.session.preferences {
                if let Err(e) =
                    data.set_shell_rules(state.session.options.policy.approval.shell_rules.clone())
                {
                    state.log_error(&format!("Shell deny rule could not be saved: {e}"));
                }
            }
            state.sync_active_session_policy(previous, PolicyRollbackDisk::ShellRules, sink);
            state.log(&format!("Added shell deny rule: {rest}"));
        } else {
            state.log(&format!("Shell deny rule already exists: {rest}"));
        }
    } else if subcmd == "rm-allow" {
        if rest.is_empty() {
            state.log("Usage: /permissions rm-allow <pattern>");
        } else {
            let previous = state.policy_snapshot();
            let before = state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .allow
                .len();
            state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .allow
                .retain(|p| p != rest);
            if state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .allow
                .len()
                < before
            {
                if let Some(data) = &state.session.preferences {
                    if let Err(e) = data
                        .set_shell_rules(state.session.options.policy.approval.shell_rules.clone())
                    {
                        state.log_error(&format!("Shell allow rule could not be saved: {e}"));
                    }
                }
                state.sync_active_session_policy(previous, PolicyRollbackDisk::ShellRules, sink);
                state.log(&format!("Removed shell allow rule: {rest}"));
            } else {
                state.log(&format!("Shell allow rule not found: {rest}"));
            }
        }
    } else if subcmd == "rm-deny" {
        if rest.is_empty() {
            state.log("Usage: /permissions rm-deny <pattern>");
        } else {
            let previous = state.policy_snapshot();
            let before = state.session.options.policy.approval.shell_rules.deny.len();
            state
                .session
                .options
                .policy
                .approval
                .shell_rules
                .deny
                .retain(|p| p != rest);
            if state.session.options.policy.approval.shell_rules.deny.len() < before {
                if let Some(data) = &state.session.preferences {
                    if let Err(e) = data
                        .set_shell_rules(state.session.options.policy.approval.shell_rules.clone())
                    {
                        state.log_error(&format!("Shell deny rule could not be saved: {e}"));
                    }
                }
                state.sync_active_session_policy(previous, PolicyRollbackDisk::ShellRules, sink);
                state.log(&format!("Removed shell deny rule: {rest}"));
            } else {
                state.log(&format!("Shell deny rule not found: {rest}"));
            }
        }
    } else {
        let existing_rules = state.session.options.policy.approval.shell_rules.clone();
        match arg {
            "readonly" | "read-only" | "read" | "safe" => {
                let mut pol = ExecutionPolicy::read_only();
                pol.approval.shell_rules = existing_rules;
                state.apply_policy(pol, sink);
            }
            "strict" => {
                let mut pol = ExecutionPolicy::strict();
                pol.approval.shell_rules = existing_rules;
                state.apply_policy(pol, sink);
            }
            "auto" | "auto-in-sandbox" => {
                let mut pol = ExecutionPolicy::auto_in_sandbox();
                pol.approval.shell_rules = existing_rules;
                state.apply_policy(pol, sink);
            }
            "default" | "all" | "full" => {
                let mut pol = ExecutionPolicy::default_coding();
                pol.approval.shell_rules = existing_rules;
                state.apply_policy(pol, sink);
            }
            _ => {
                let mut pol = state.session.options.effective_policy();
                let mut ok = true;
                for token in arg.split_whitespace() {
                    let (enable, name) = if let Some(n) = token.strip_prefix('+') {
                        (true, n)
                    } else if let Some(n) = token.strip_prefix('-') {
                        (false, n)
                    } else {
                        (true, token)
                    };
                    if let Some(auto_name) = name.strip_prefix("auto:") {
                        match auto_name {
                            "read" | "ast" => set_pack_auto_clean(&mut pol, PACK_FS_READ, enable),
                            "edit" | "write" => set_pack_auto_clean(&mut pol, PACK_FS_EDIT, enable),
                            "shell" => set_pack_auto_clean(&mut pol, PACK_SHELL, enable),
                            "browser" | "web" => {
                                set_pack_auto_clean(&mut pol, PACK_BROWSER, enable)
                            }
                            "subagent" | "subagents" => {
                                set_pack_auto_clean(&mut pol, PACK_DELEGATE, enable)
                            }
                            "knowledge" => set_pack_auto_clean(&mut pol, PACK_KNOWLEDGE, enable),
                            "interact" => set_pack_auto_clean(&mut pol, PACK_INTERACT, enable),
                            other if other.starts_with("mcp:") => {
                                pol.set_pack_auto_approved(other, enable);
                            }
                            other
                                if crate::tools::catalog::find_spec(other).is_some()
                                    || other.starts_with("mcp__") =>
                            {
                                pol.set_tool_auto_approved(other, enable);
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    } else if let Some(deny_name) = name.strip_prefix("deny:") {
                        if !deny_name.is_empty()
                            && (crate::tools::catalog::find_spec(deny_name).is_some()
                                || deny_name.starts_with("mcp__"))
                        {
                            pol.set_tool_denied(deny_name, enable);
                        } else {
                            ok = false;
                            break;
                        }
                    } else {
                        match name {
                            "read" | "ast" => pol.set_pack(PACK_FS_READ, enable),
                            "edit" | "write" => pol.set_pack(PACK_FS_EDIT, enable),
                            "shell" => pol.set_pack(PACK_SHELL, enable),
                            "browser" | "web" => pol.set_pack(PACK_BROWSER, enable),
                            "subagent" | "subagents" => pol.set_pack(PACK_DELEGATE, enable),
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
                if ok {
                    state.apply_policy(pol, sink);
                } else {
                    state.log("Usage: /permissions [readonly|strict|default|auto|all | rules | allow <pat> | deny <pat> | rm-allow <pat> | rm-deny <pat> | +/-read +/-edit +/-shell +/-browser +/-subagent | +/-auto:<pack|tool> | +/-deny:<tool>]");
                }
            }
        }
    }
    false
}

impl State {
    pub(in crate::tui) fn open_permissions(&mut self, policy: ExecutionPolicy, selected: usize) {
        self.overlay = Some(Overlay::Permissions(Box::new(PermissionsOverlay::new(
            policy, selected,
        ))));
    }

    pub(in crate::tui) fn handle_permissions_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Permissions(p)) = self.overlay.as_mut() {
                p.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char(' ')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                if let Some(Overlay::Permissions(p)) = self.overlay.as_mut() {
                    p.toggle_use();
                }
            }
            KeyCode::Char('a' | 'h' | 'l')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                if let Some(Overlay::Permissions(p)) = self.overlay.as_mut() {
                    p.toggle_auto();
                }
            }
            KeyCode::Left | KeyCode::Right => {
                if let Some(Overlay::Permissions(p)) = self.overlay.as_mut() {
                    p.toggle_auto();
                }
            }
            KeyCode::Enter => {
                if let Some(Overlay::Permissions(p)) = self.overlay.take() {
                    self.apply_policy(p.policy, sink);
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn open_sandbox_menu(&mut self) {
        let caps = crate::agent::sandbox::probe_host_sandbox();
        let driver = crate::rpc::pb::SandboxDriverKind::try_from(caps.active_driver)
            .map(|d| format!("{d:?}"))
            .unwrap_or_else(|_| "Unknown".into());
        let driver_state = if caps.available {
            if caps.degraded {
                "degraded"
            } else {
                "ok"
            }
        } else {
            "unavailable"
        };

        let current = self.session.options.effective_policy();
        let existing_rules = self.session.options.policy.approval.shell_rules.clone();

        let mut default_pol = ExecutionPolicy::default_coding();
        default_pol.approval.shell_rules = existing_rules.clone();

        let mut auto_pol = ExecutionPolicy::auto_in_sandbox();
        auto_pol.approval.shell_rules = existing_rules.clone();

        let mut ro_pol = ExecutionPolicy::read_only();
        ro_pol.approval.shell_rules = existing_rules.clone();

        let mut strict_pol = ExecutionPolicy::strict();
        strict_pol.approval.shell_rules = existing_rules.clone();

        let mut net_off_pol = current.clone();
        net_off_pol.sandbox.network.shell_mode = NetworkMode::Off;
        if net_off_pol.sandbox.network.web_fetch_mode != NetworkMode::Off {
            net_off_pol.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;
        }

        let mut net_allowlist_pol = current.clone();
        net_allowlist_pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
        net_allowlist_pol.sandbox.network.web_fetch_mode = NetworkMode::Allowlist;

        let mut net_public_pol = current.clone();
        net_public_pol.sandbox.network.shell_mode = NetworkMode::AllowPublic;
        net_public_pol.sandbox.network.web_fetch_mode = NetworkMode::AllowPublic;

        let is_ro = current.sandbox.mode == SandboxMode::ReadOnly;
        let is_strict = !is_ro
            && current.sandbox.filesystem.read_boundary == ReadBoundary::WorkspaceOnly
            && !current.sandbox.allow_escalation;
        let is_auto = !is_ro
            && !is_strict
            && current.approval.mode == ApprovalMode::Ask
            && current.is_pack_auto_approved(PACK_FS_EDIT)
            && current.is_tool_auto_approved("run_shell");
        let is_default =
            !is_ro && !is_strict && !is_auto && current.approval.mode == ApprovalMode::Ask;

        let mark = |active: bool| if active { "●" } else { " " };
        let entries = [
            (
                is_default,
                "default          Workspace write · host read · public net · Y/N for edit & shell",
                default_pol,
            ),
            (
                is_auto,
                "auto-in-sandbox  Workspace write · host read · public net · auto-approve in sandbox",
                auto_pol,
            ),
            (
                is_ro,
                "read-only        No file writes · host read · public net · safe inspection",
                ro_pol,
            ),
            (
                is_strict,
                "strict           Workspace write · workspace-only read · no escalation · Y/N",
                strict_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::Off
                    && current.sandbox.network.web_fetch_mode != NetworkMode::Off,
                "net: off         Keep preset · block shell network (web_fetch uses built-in dev allowlist)",
                net_off_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::Allowlist
                    && current.sandbox.network.web_fetch_mode == NetworkMode::Allowlist,
                "net: allowlist   Keep preset · allow shell & web_fetch only to allowlisted domains",
                net_allowlist_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::AllowPublic
                    && current.sandbox.network.web_fetch_mode == NetworkMode::AllowPublic,
                "net: public      Keep preset · allow public internet for shell & web_fetch (LAN blocked)",
                net_public_pol,
            ),
        ];

        let selected = entries
            .iter()
            .take(4)
            .position(|(active, _, _)| *active)
            .unwrap_or(0);
        let items = entries
            .into_iter()
            .map(|(active, desc, pol)| SimpleMenuItem {
                label: format!("{} {desc}", mark(active)),
                value: PickerAction::SandboxPreset(Box::new(pol)),
            })
            .collect();

        self.overlay = Some(Overlay::Picker(SimpleMenu::new(
            format!(
                "Sandbox · {driver} ({driver_state}) · {} · ↑↓/jk move · Enter apply · Esc cancel",
                current.summary()
            ),
            items,
            selected,
        )));
    }

    pub(in crate::tui) fn policy_snapshot(&self) -> SessionPolicySnapshot {
        SessionPolicySnapshot {
            agent: self.session.options.agent,
            yolo: self.session.options.yolo,
            yolo_toggle_armed: self.session.yolo_toggle_armed,
            no_shell: self.session.options.no_shell,
            policy: self.session.options.policy.clone(),
        }
    }

    pub(in crate::tui) fn sync_active_session_policy(
        &mut self,
        previous: SessionPolicySnapshot,
        rollback_disk: PolicyRollbackDisk,
        sink: &mut dyn EffectSink,
    ) {
        // Chat mode applies from the next turn; never push a Chat policy into a running agent turn
        // even if `/sandbox` or `/permissions` is invoked after queuing `/mode chat`.
        if !self.session.options.agent && self.turn.active.is_some() {
            return;
        }
        let Some(session_id) = self
            .session
            .conversation_id
            .clone()
            .or_else(|| self.turn.active.clone())
        else {
            return;
        };
        self.session.policy_sync_seq = self.session.policy_sync_seq.wrapping_add(1);
        self.session.pending_policy_syncs = self.session.pending_policy_syncs.saturating_add(1);
        let seq = self.session.policy_sync_seq;
        let requested_summary = if !self.session.options.agent {
            "chat".to_owned()
        } else {
            self.session.options.effective_policy().summary()
        };
        let req = pb::UpdateSessionRequest {
            id: session_id.clone(),
            profile_id: Some(if self.session.options.agent {
                "coding".into()
            } else {
                "chat".into()
            }),
            policy_override: Some(if self.session.options.agent {
                self.session.options.effective_policy().to_proto()
            } else {
                ExecutionPolicy::chat().to_proto()
            }),
            clear_policy_override: false,
            ..Default::default()
        };
        self.send(
            sink,
            Command::rpc(
                RpcTag::SyncSessionPolicy {
                    session_id,
                    seq,
                    requested_summary,
                    rollback_disk,
                    previous: Box::new(previous),
                },
                RpcRequest::UpdateSession(req),
            ),
        );
    }

    pub(in crate::tui) fn apply_policy(
        &mut self,
        policy: ExecutionPolicy,
        sink: &mut dyn EffectSink,
    ) {
        let previous = self.policy_snapshot();
        self.session.options.overrides.insert("policy".into());
        self.session.options.overrides.insert("no_shell".into());
        self.session.options.no_shell = !policy.has_pack(PACK_SHELL);
        if !policy.is_yolo() {
            self.session.options.yolo = false;
            self.session.yolo_toggle_armed = false;
        }
        let summary = policy.summary();
        self.session.options.policy = policy.clone();
        if let Some(data) = &self.session.preferences {
            if let Err(e) = data.set_execution_policy(policy) {
                self.log_error(&format!("Policy setting could not be saved: {e}"));
            }
        }
        self.sync_active_session_policy(previous, PolicyRollbackDisk::ExecutionPolicy, sink);
        self.log(&format!("Execution policy saved: {summary}."));
    }
}
