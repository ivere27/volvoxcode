//! Single Source of Truth (SSOT) catalog for all built-in tools.
//!
//! Pack membership, `AutoInSandbox` eligibility, shell policy classification,
//! concurrency defaults, and output truncation budgets live HERE and nowhere else.
//! `core/model.rs`, `agent/approval.rs`, `agent/sandbox/`, and `agent/engine.rs`
//! all derive their behavior from this table.

use std::collections::BTreeSet;

use crate::rpc::pb;

use super::contract::{
    BuiltinPack, Concurrency, SandboxApproval, ShellPolicyClass, ToolPack, ToolSpec,
    DEFAULT_MAX_OUTPUT_CHARS, WEB_MAX_OUTPUT_CHARS,
};

// ----------------------------------------------------------------------------
// Built-in Tool Specifications
// ----------------------------------------------------------------------------

// fs_read
pub const FIND_FILES: ToolSpec = ToolSpec {
    name: "find_files",
    pack: BuiltinPack::FsRead,
    description: "Find files by glob or substring.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const GREP_SEARCH: ToolSpec = ToolSpec {
    name: "grep_search",
    pack: BuiltinPack::FsRead,
    description: "Regex search across workspace files (ripgrep syntax; smart case, force with (?i)/(?-i); invalid regex falls back to literal). Output is grouped by file as `N:line`.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const READ_FILE: ToolSpec = ToolSpec {
    name: "read_file",
    pack: BuiltinPack::FsRead,
    description: "Read file lines (1-based start_line..end_line, default: first 500 lines).",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const CODE_OUTLINE: ToolSpec = ToolSpec {
    name: "code_outline",
    pack: BuiltinPack::FsRead,
    description: "List definitions (tree-sitter) as `start-end  <signature>  // <doc>`: nested for a file, top-level per file for a directory. Normalized signatures only; call read_file or find_symbol(include_body=true) before edit_file.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const FIND_SYMBOL: ToolSpec = ToolSpec {
    name: "find_symbol",
    pack: BuiltinPack::FsRead,
    description: "Find definitions by name or Parent/child name path (tree-sitter; exact match, else case-insensitive substring). include_body returns numbered source like read_file.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const FIND_REFERENCES: ToolSpec = ToolSpec {
    name: "find_references",
    pack: BuiltinPack::FsRead,
    description: "Find AST-verified references to a symbol or Parent/member (skips comments, strings, imports, definitions, and tests by default). Shows enclosing function and call line.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// fs_edit
pub const EDIT_FILE: ToolSpec = ToolSpec {
    name: "edit_file",
    pack: BuiltinPack::FsEdit,
    description: "Replace exact old_text with new_text in a file.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const WRITE_FILE: ToolSpec = ToolSpec {
    name: "write_file",
    pack: BuiltinPack::FsEdit,
    description: "Create or overwrite a file.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// shell
pub const RUN_SHELL: ToolSpec = ToolSpec {
    name: "run_shell",
    pack: BuiltinPack::Shell,
    description: "Run a shell command and wait for exit (default timeout 60s, max 600s).",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::RememberableCommand,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const START_PROCESS: ToolSpec = ToolSpec {
    name: "start_process",
    pack: BuiltinPack::Shell,
    description: "Start a background shell command and return its id.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::RequireApproval,
    shell_policy: ShellPolicyClass::Command,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const PROCESS_OUTPUT: ToolSpec = ToolSpec {
    name: "process_output",
    pack: BuiltinPack::Shell,
    description: "Read new output/status from a background process.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const STOP_PROCESS: ToolSpec = ToolSpec {
    name: "stop_process",
    pack: BuiltinPack::Shell,
    description: "Kill a background process by id.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// browser
pub const WEB_FETCH: ToolSpec = ToolSpec {
    name: "web_fetch",
    pack: BuiltinPack::Browser,
    description: "Fast local HTTP/HTTPS fetch (clean Markdown/text or raw, max_chars <= 16000).",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: WEB_MAX_OUTPUT_CHARS,
};

pub const BROWSER_FETCH: ToolSpec = ToolSpec {
    name: "browser_fetch",
    pack: BuiltinPack::Browser,
    description:
        "Stateless Chrome JS-rendered page text read (max_chars <= 16000, wait_ms <= 10000).",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: WEB_MAX_OUTPUT_CHARS,
};

pub const BROWSER_CONTROL: ToolSpec = ToolSpec {
    name: "browser_control",
    pack: BuiltinPack::Browser,
    description: "Interactive browser session. Call with {\"action\":\"help\"} alone first.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::RequireApproval,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: WEB_MAX_OUTPUT_CHARS,
};

// knowledge
pub const SEARCH_KNOWLEDGE: ToolSpec = ToolSpec {
    name: "search_knowledge",
    pack: BuiltinPack::Knowledge,
    description: "Full-text search across workspace notes and indexed knowledge sources.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const SAVE_NOTE: ToolSpec = ToolSpec {
    name: "save_note",
    pack: BuiltinPack::Knowledge,
    description: "Save or update a persistent Markdown note in this workspace (indexed for search and synced to spaces/<ws_id>/notes/*.md).",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const LIST_NOTES: ToolSpec = ToolSpec {
    name: "list_notes",
    pack: BuiltinPack::Knowledge,
    description: "List all saved Markdown notes in the current workspace.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// delegate
pub const SPAWN_AGENT: ToolSpec = ToolSpec {
    name: "spawn_agent",
    pack: BuiltinPack::Delegate,
    description: "Delegate a self-contained sub-task to an isolated subagent so verbose search results, web docs, or test/build logs stay out of main context. Modes: \"explore\" (read-only & parallel: multi-file codebase/web research), \"review\" (read-only & parallel: independent code review, security/concurrency audit, architecture consultation), \"verify\" (shell enabled, no source edits, sequential: noisy test/build/lint triage), \"edit\" (full implementation + self-verification; pass disjoint workspace-relative `scope` prefixes like [\"frontend/\"] and [\"backend/\"] to run independent sub-projects in parallel, or omit `scope` for workspace-wide sequential edit).",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const RESUME_AGENT: ToolSpec = ToolSpec {
    name: "resume_agent",
    pack: BuiltinPack::Delegate,
    description: "Continue an existing subagent from its saved conversation state using the `subagent_id` returned by a prior `spawn_agent` or `resume_agent` call. Inherits the original worker's mode, write scope, and model route.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// interact
pub const ASK_USER: ToolSpec = ToolSpec {
    name: "ask_user",
    pack: BuiltinPack::Interact,
    description: "Ask the human user a structured question (with optional multiple-choice options) across all connected channels (TUI, App, Telegram, Slack) and wait for their reply.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::AutoInSandbox,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

// schedule
pub const CREATE_TRIGGER: ToolSpec = ToolSpec {
    name: "create_trigger",
    pack: BuiltinPack::Schedule,
    description: "Create a recurring Cron or Webhook autonomous trigger in this workspace.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::RequireApproval,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const LIST_TRIGGERS: ToolSpec = ToolSpec {
    name: "list_triggers",
    pack: BuiltinPack::Schedule,
    description: "List autonomous triggers configured for this workspace.",
    concurrency: Concurrency::Parallel,
    sandbox_approval: SandboxApproval::RequireApproval,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

pub const CANCEL_TRIGGER: ToolSpec = ToolSpec {
    name: "cancel_trigger",
    pack: BuiltinPack::Schedule,
    description: "Delete an autonomous trigger by ID.",
    concurrency: Concurrency::Sequential,
    sandbox_approval: SandboxApproval::RequireApproval,
    shell_policy: ShellPolicyClass::None,
    max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
};

/// Complete authoritative catalog of all built-in tools.
pub const BUILTIN_SPECS: &[ToolSpec] = &[
    FIND_FILES,
    GREP_SEARCH,
    READ_FILE,
    CODE_OUTLINE,
    FIND_SYMBOL,
    FIND_REFERENCES,
    EDIT_FILE,
    WRITE_FILE,
    RUN_SHELL,
    START_PROCESS,
    PROCESS_OUTPUT,
    STOP_PROCESS,
    WEB_FETCH,
    BROWSER_FETCH,
    BROWSER_CONTROL,
    SEARCH_KNOWLEDGE,
    SAVE_NOTE,
    LIST_NOTES,
    SPAWN_AGENT,
    RESUME_AGENT,
    ASK_USER,
    CREATE_TRIGGER,
    LIST_TRIGGERS,
    CANCEL_TRIGGER,
];

// ----------------------------------------------------------------------------
// Derived Policy & Pack Queries (zero duplicated lists anywhere else)
// ----------------------------------------------------------------------------

pub fn find_spec(tool_name: &str) -> Option<&'static ToolSpec> {
    BUILTIN_SPECS.iter().find(|s| s.name == tool_name)
}

/// Return all built-in tool names belonging to `pack` (empty for unknown/dynamic packs).
pub fn tool_names_for_pack(pack: &str) -> Vec<&'static str> {
    let Some(builtin) = BuiltinPack::parse(pack) else {
        return Vec::new();
    };
    BUILTIN_SPECS
        .iter()
        .filter(|s| s.pack == builtin)
        .map(|s| s.name)
        .collect()
}

/// Resolve the [`ToolPack`] a tool belongs to (built-in catalog, `mcp:<server>`, or `custom`).
pub fn pack_for_tool(tool_name: &str) -> ToolPack {
    if let Some(spec) = find_spec(tool_name) {
        return ToolPack::Builtin(spec.pack);
    }
    if let Some(rest) = tool_name.strip_prefix("mcp__") {
        if let Some((server, _)) = rest.split_once("__") {
            if !server.is_empty() {
                return ToolPack::Mcp(server.to_owned());
            }
        }
    }
    ToolPack::Custom
}

/// Resolve the pack ID string for a tool (convenience wrapper over [`pack_for_tool`]).
pub fn pack_id_for_tool(tool_name: &str) -> String {
    pack_for_tool(tool_name).id().into_owned()
}

/// Collect all built-in tool names enabled by `policy.capabilities.enabled_packs`.
pub fn enabled_tool_names(policy: &pb::ExecutionPolicy) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    if let Some(caps) = &policy.capabilities {
        for pack in &caps.enabled_packs {
            for tool in tool_names_for_pack(pack) {
                set.insert(tool.to_owned());
            }
        }
    }
    set
}

/// All built-in tools auto-approved under `ApprovalMode::AutoInSandbox`.
pub fn auto_in_sandbox_tools() -> impl Iterator<Item = &'static str> {
    BUILTIN_SPECS
        .iter()
        .filter(|s| s.sandbox_approval == SandboxApproval::AutoInSandbox)
        .map(|s| s.name)
}

pub fn is_auto_approved_in_sandbox(tool_name: &str) -> bool {
    find_spec(tool_name).is_some_and(|s| s.sandbox_approval == SandboxApproval::AutoInSandbox)
}

/// True for tools whose `command` argument is evaluated against `ShellCommandRules`.
pub fn is_shell_command_tool(tool_name: &str) -> bool {
    find_spec(tool_name).is_some_and(|s| {
        matches!(
            s.shell_policy,
            ShellPolicyClass::Command | ShellPolicyClass::RememberableCommand
        )
    })
}

/// True for shell tools eligible for `[A] Always` prefix memory.
pub fn is_rememberable_shell_tool(tool_name: &str) -> bool {
    find_spec(tool_name).is_some_and(|s| s.shell_policy == ShellPolicyClass::RememberableCommand)
}
