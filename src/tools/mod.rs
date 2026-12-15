//! First-class Tool subsystem for VolvoxCode.
//!
//! # Architecture Map
//! - [`contract`]: Core traits ([`Tool`], [`TypedTool`]), metadata ([`ToolMeta`], [`ToolPack`],
//!   [`ToolSpec`], [`Concurrency`], [`SandboxApproval`], [`ShellPolicyClass`]), [`ToolResponse`],
//!   and structured [`ToolError`].
//! - [`catalog`]: Single Source of Truth (SSOT) for all built-in tool specs, pack membership,
//!   `AutoInSandbox` rules, and shell policy classification.
//! - [`schema`]: Automatic `schemars` -> normalized LLM JSON Schema conversion, field-level
//!   validation diagnostics, and compact signature formatting.
//! - [`context`]: Tool-agnostic [`ToolContext`] (workspace jail, cancellation, output streaming,
//!   read dedup cache, changed-file tracking, and per-run [`RunState`]).
//! - [`registry`]: [`ToolRegistry`], [`ToolRegistryBuilder`], parallel-batch scheduler,
//!   panic/cancel/schema/truncation pipeline, and post-step lifecycle hooks.
//! - [`codec`]: Markdown ```` ```json {"tool_calls": [...]} ```` parser & streaming prose filter.
//! - [`builtin`]: Clean per-pack implementations (`fs`, `ast`, `shell`, `web`, `interact`,
//!   `knowledge`, `schedule`, `delegate`, `mcp`) and policy-driven assembly.
//! - [`testing`]: Reusable [`testing::ToolHarness`], mock runtime ports, and universal contract
//!   assertions.
//!
//! # Adding a New Built-in Tool (3 Steps)
//! 1. Declare its static [`ToolSpec`] once in [`catalog`] (`BUILTIN_SPECS`).
//! 2. Create a small module under `builtin/<pack>/` with `#[derive(Deserialize, JsonSchema)]` args
//!    and `impl TypedTool`.
//! 3. Register it in `builtin/mod.rs` and add a focused test using [`testing::ToolHarness`].

pub mod builtin;
pub mod catalog;
pub mod codec;
pub mod context;
pub mod contract;
pub mod registry;
pub mod schema;
pub mod testing;

pub use builtin::{
    assemble_for_policy, connect_workspace_servers, BrowserFetchRequest, BrowserRuntime,
    BuiltinRuntime, McpConnections, ResumeSubagentRequest, SavedSubagentMeta, SubagentMode,
    SubagentOutcome, SubagentRequest, SubagentRunner,
};
pub use codec::{
    parse, parse_response, parse_response_with_tools, parse_tool_calls, parse_with_tools,
    visible_prose, ParsedResponse, ToolParseError,
};
pub use context::{RunState, ToolContext, ToolOutputFn};
pub use contract::{
    into_tool, BuiltinPack, Concurrency, SandboxApproval, ShellPolicyClass, Tool, ToolError,
    ToolMeta, ToolPack, ToolResponse, ToolResult, ToolSpec, TypedTool, TypedToolAdapter,
    DEFAULT_MAX_OUTPUT_CHARS, WEB_MAX_OUTPUT_CHARS,
};
pub use registry::{truncate_tool_output, ToolRegistry, ToolRegistryBuilder};
pub use schema::{
    format_tool_signature, normalize_schema, schema_for_args, validate_args_detailed,
};

#[cfg(test)]
mod tests;
