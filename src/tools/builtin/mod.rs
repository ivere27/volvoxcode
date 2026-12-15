//! Built-in tool implementations organized cleanly by ToolPack, plus policy-driven assembly.

#[cfg(feature = "tree-sitter")]
pub mod ast;
pub mod delegate;
pub mod fs;
pub mod interact;
pub mod knowledge;
pub mod mcp;
pub mod schedule;
pub mod shell;
pub mod web;

pub use delegate::{
    ResumeAgentArgs, ResumeAgentTool, ResumeSubagentRequest, SavedSubagentMeta, SpawnAgentArgs,
    SpawnAgentTool, SubagentMode, SubagentOutcome, SubagentRequest, SubagentRunner,
};
pub use interact::{AskUserArgs, AskUserTool, QuestionOptionArg};
pub use knowledge::{
    ListNotesArgs, ListNotesTool, SaveNoteArgs, SaveNoteTool, SearchKnowledgeArgs,
    SearchKnowledgeTool,
};
pub use mcp::{connect_workspace_servers, McpConnections};
pub use schedule::{
    CancelTriggerArgs, CancelTriggerTool, CreateTriggerArgs, CreateTriggerTool, ListTriggersArgs,
    ListTriggersTool,
};
pub use web::{
    BrowserControlTool, BrowserFetchArgs, BrowserFetchRequest, BrowserFetchTool, BrowserRuntime,
    WebFetchArgs, WebFetchTool,
};

use std::sync::Arc;

use crate::core::interaction_gate::InteractionGate;
use crate::rpc::pb;
use crate::store::Store;

use super::catalog;
use super::contract::BuiltinPack;
use super::registry::ToolRegistry;

/// Runtime services injected into policy-assembled built-in tools (`interact`, `knowledge`,
/// `schedule`, `browser`, `delegate`).
///
/// Replaces the 8-argument `build_tool_registry_for_policy(...)` function and eliminates
/// runtime callbacks from `ToolContext`.
#[derive(Clone)]
pub struct BuiltinRuntime {
    pub store: Store,
    pub gate: Arc<InteractionGate>,
    pub tokio_handle: tokio::runtime::Handle,
    pub workspace_id: String,
    pub session_id: String,
    pub run_id: String,
    pub browser: Option<Arc<dyn BrowserRuntime>>,
    pub subagent: Option<Arc<dyn SubagentRunner>>,
}

/// Register the standard coding packs (`fs_read`, `fs_edit`, `shell`, `browser`, `delegate`)
/// with optional runtime ports attached directly to the tools that use them.
pub fn register_coding_tools(
    browser: Option<Arc<dyn BrowserRuntime>>,
    subagent: Option<Arc<dyn SubagentRunner>>,
) -> ToolRegistry {
    let mut reg = ToolRegistry::new();
    register_fs_read(&mut reg);
    register_fs_edit(&mut reg);
    register_shell(&mut reg);
    register_browser(&mut reg, browser);
    reg.register_typed(SpawnAgentTool::new(subagent.clone()));
    reg.register_typed(ResumeAgentTool::new(subagent));
    reg
}

/// Assemble a [`ToolRegistry`] containing ONLY the built-in packs enabled by `policy`,
/// wired cleanly with `runtime` ports.
pub fn assemble_for_policy(policy: &pb::ExecutionPolicy, runtime: BuiltinRuntime) -> ToolRegistry {
    let enabled_packs: &[String] = policy
        .capabilities
        .as_ref()
        .map(|c| c.enabled_packs.as_slice())
        .unwrap_or(&[]);
    let has = |pack: BuiltinPack| enabled_packs.iter().any(|p| p == pack.as_str());

    let mut reg = ToolRegistry::new();
    if has(BuiltinPack::FsRead) {
        register_fs_read(&mut reg);
    }
    if has(BuiltinPack::FsEdit) {
        register_fs_edit(&mut reg);
    }
    if has(BuiltinPack::Shell) {
        register_shell(&mut reg);
    }
    if has(BuiltinPack::Browser) {
        register_browser(&mut reg, runtime.browser.clone());
    }
    if has(BuiltinPack::Delegate) {
        if let Some(runner) = runtime.subagent.clone() {
            reg.register_typed(SpawnAgentTool::new(Some(Arc::clone(&runner))));
            reg.register_typed(ResumeAgentTool::new(Some(runner)));
        }
    }
    if has(BuiltinPack::Interact) {
        reg.register_typed(AskUserTool::new(
            Arc::clone(&runtime.gate),
            runtime.tokio_handle.clone(),
            runtime.workspace_id.clone(),
            runtime.session_id.clone(),
            runtime.run_id.clone(),
        ));
    }
    if has(BuiltinPack::Knowledge) {
        reg.register_typed(SearchKnowledgeTool::new(
            runtime.store.clone(),
            runtime.workspace_id.clone(),
        ));
        reg.register_typed(SaveNoteTool::new(
            runtime.store.clone(),
            runtime.workspace_id.clone(),
        ));
        reg.register_typed(ListNotesTool::new(
            runtime.store.clone(),
            runtime.workspace_id.clone(),
        ));
    }
    if has(BuiltinPack::Schedule) {
        reg.register_typed(CreateTriggerTool::new(
            runtime.store.clone(),
            runtime.workspace_id.clone(),
            runtime.session_id.clone(),
        ));
        reg.register_typed(ListTriggersTool::new(
            runtime.store.clone(),
            runtime.workspace_id.clone(),
        ));
        reg.register_typed(CancelTriggerTool::new(runtime.store, runtime.workspace_id));
    }

    // Final safety filter against catalog-enabled tool names (supports fine-grained pruning).
    let allowed = catalog::enabled_tool_names(policy);
    reg.retain_names(&allowed);
    reg
}

pub fn register_fs_read(reg: &mut ToolRegistry) {
    reg.register_typed(fs::FindFilesTool);
    reg.register_typed(fs::GrepSearchTool);
    reg.register_typed(fs::ReadFileTool);
    #[cfg(feature = "tree-sitter")]
    {
        reg.register_typed(ast::CodeOutlineTool);
        reg.register_typed(ast::FindSymbolTool);
        reg.register_typed(ast::FindReferencesTool);
    }
}

pub fn register_fs_edit(reg: &mut ToolRegistry) {
    reg.register_typed(fs::EditFileTool);
    reg.register_typed(fs::WriteFileTool);
}

pub fn register_shell(reg: &mut ToolRegistry) {
    reg.register_typed(shell::ShellTool);
    reg.register_typed(shell::StartProcessTool);
    reg.register_typed(shell::ProcessOutputTool);
    reg.register_typed(shell::StopProcessTool);
}

pub fn register_browser(reg: &mut ToolRegistry, browser: Option<Arc<dyn BrowserRuntime>>) {
    reg.register_typed(web::WebFetchTool);
    reg.register_typed(web::BrowserFetchTool::new(browser.clone()));
    reg.register(Arc::new(web::BrowserControlTool::new(browser)));
}
