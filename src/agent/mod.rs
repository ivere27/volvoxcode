pub mod approval;
pub mod backend;
pub mod cancel;
pub mod engine;
pub mod events;
pub mod process;
pub mod prompts;
pub mod sandbox;
pub mod transcript;
pub(crate) mod web_tool_hint;

pub use crate::tools::{
    parse_response, parse_tool_calls, ParsedResponse, Tool, ToolContext, ToolError, ToolMeta,
    ToolOutputFn, ToolPack, ToolRegistry, ToolRegistryBuilder, ToolResponse, ToolResult, TypedTool,
};
pub use approval::{
    compute_always_allow_hint, evaluate_batch, evaluate_tool_call, grant_from_always_allow_hint,
    ApprovalGuard, ApprovalOutcome, BatchApprovalPlan, LivePolicy, PermissionDecision, PolicyScope,
    SubagentModeLookup, ToolApprovalGate,
};
pub use backend::{AgentBackend, AgentStepRequest, AgentStepResponse};
pub use cancel::CancelToken;
pub use engine::CodingAgent;
pub use events::{
    AgentConfig, AgentEvent, AgentRunResult, AgentStatus, AgentStepRecord, EventSink, OutputStream,
    RunControl, SteerInbox, ToolCallRequest, ToolOutput, DEFAULT_MAX_AGENT_STEPS,
    DEFAULT_SHELL_TIMEOUT_SECS,
};
pub use prompts::{
    init_prompt_files, inspect_status as inspect_prompt_status, load_subagent_instructions,
    DetachedSections, InitialPrompt, LoadedPrompts, PromptContext, PromptStatus,
};

#[cfg(test)]
mod tests;
