//! Core tool contracts: traits, metadata, typed errors, responses, and lifecycle hooks.
//!
//! # Choosing between [`TypedTool`] and [`Tool`]
//! - Implement [`TypedTool`] for almost all tools: define an `Args` struct with
//!   `#[derive(Deserialize, JsonSchema)]` and doc comments, declare [`ToolMeta`], and
//!   implement [`TypedTool::run`]. JSON Schema generation, normalization, validation,
//!   and deserialization are handled automatically.
//! - Implement [`Tool`] directly only when the JSON Schema is dynamically discovered
//!   at runtime (e.g. external MCP tools) or uses a custom hand-crafted combinator schema.

use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::agent::events::{ToolCallRequest, ToolOutput};
use crate::agent::sandbox::JailError;

use super::context::ToolContext;
use super::schema::schema_for_args;

/// Default character budget for tool output before head+tail truncation.
pub const DEFAULT_MAX_OUTPUT_CHARS: usize = 12_000;
/// Larger character budget for web/browser tools that return structured page content or guides.
pub const WEB_MAX_OUTPUT_CHARS: usize = 16_000;

/// Built-in capability pack identifiers (used in `ExecutionPolicy.capabilities.enabled_packs`
/// and `approval.auto_approve_packs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BuiltinPack {
    FsRead,
    FsEdit,
    Shell,
    Browser,
    Knowledge,
    Delegate,
    Interact,
    Schedule,
}

impl BuiltinPack {
    pub const ALL: [Self; 8] = [
        Self::FsRead,
        Self::FsEdit,
        Self::Shell,
        Self::Browser,
        Self::Knowledge,
        Self::Delegate,
        Self::Interact,
        Self::Schedule,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FsRead => "fs_read",
            Self::FsEdit => "fs_edit",
            Self::Shell => "shell",
            Self::Browser => "browser",
            Self::Knowledge => "knowledge",
            Self::Delegate => "delegate",
            Self::Interact => "interact",
            Self::Schedule => "schedule",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "fs_read" => Some(Self::FsRead),
            "fs_edit" => Some(Self::FsEdit),
            "shell" => Some(Self::Shell),
            "browser" => Some(Self::Browser),
            "knowledge" => Some(Self::Knowledge),
            "delegate" => Some(Self::Delegate),
            "interact" => Some(Self::Interact),
            "schedule" => Some(Self::Schedule),
            _ => None,
        }
    }
}

/// Capability pack a tool belongs to (built-in pack, external `mcp:<server>`, or `custom`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ToolPack {
    Builtin(BuiltinPack),
    Mcp(String),
    Custom,
}

impl ToolPack {
    pub const FS_READ: Self = Self::Builtin(BuiltinPack::FsRead);
    pub const FS_EDIT: Self = Self::Builtin(BuiltinPack::FsEdit);
    pub const SHELL: Self = Self::Builtin(BuiltinPack::Shell);
    pub const BROWSER: Self = Self::Builtin(BuiltinPack::Browser);
    pub const KNOWLEDGE: Self = Self::Builtin(BuiltinPack::Knowledge);
    pub const DELEGATE: Self = Self::Builtin(BuiltinPack::Delegate);
    pub const INTERACT: Self = Self::Builtin(BuiltinPack::Interact);
    pub const SCHEDULE: Self = Self::Builtin(BuiltinPack::Schedule);

    pub fn id(&self) -> Cow<'static, str> {
        match self {
            Self::Builtin(pack) => Cow::Borrowed(pack.as_str()),
            Self::Mcp(server) => Cow::Owned(format!("mcp:{server}")),
            Self::Custom => Cow::Borrowed("custom"),
        }
    }

    pub fn parse(raw: &str) -> Self {
        if let Some(pack) = BuiltinPack::parse(raw) {
            return Self::Builtin(pack);
        }
        if let Some(server) = raw.strip_prefix("mcp:") {
            if !server.is_empty() {
                return Self::Mcp(server.to_owned());
            }
        }
        Self::Custom
    }
}

impl From<BuiltinPack> for ToolPack {
    fn from(pack: BuiltinPack) -> Self {
        Self::Builtin(pack)
    }
}

/// Controls whether adjacent tool calls in a single model step may execute concurrently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Concurrency {
    /// Side-effect-free call; runs concurrently with adjacent `Parallel` calls.
    Parallel,
    /// Workspace mutation restricted to normalized relative path prefixes; runs concurrently
    /// ONLY with adjacent `Scoped` calls whose prefixes are pairwise disjoint.
    Scoped(Vec<PathBuf>),
    /// Unscoped or global stateful call; always executes alone sequentially in call order.
    Sequential,
}

impl Concurrency {
    /// Returns `true` if two normalized relative prefix sets have no ancestor/descendant overlap.
    pub fn scopes_disjoint(a: &[PathBuf], b: &[PathBuf]) -> bool {
        if a.is_empty() || b.is_empty() {
            return false;
        }
        for pa in a {
            for pb in b {
                if pa.starts_with(pb) || pb.starts_with(pa) {
                    return false;
                }
            }
        }
        true
    }
}

/// Approval behavior under `ApprovalMode::AutoInSandbox`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxApproval {
    /// Auto-approved when running inside the configured sandbox boundary.
    AutoInSandbox,
    /// Prompts for explicit approval unless its pack is in `auto_approve_packs`.
    RequireApproval,
}

/// How a tool's `command` argument interacts with `ShellCommandRules`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellPolicyClass {
    /// Not a shell-command tool.
    None,
    /// Subject to `shell_rules` allow/deny evaluation; one-time approval only (`start_process`).
    Command,
    /// Subject to `shell_rules` AND eligible for `[A] Always` prefix memory (`run_shell`).
    RememberableCommand,
}

/// Static Single-Source-of-Truth specification for a built-in tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub pack: BuiltinPack,
    pub description: &'static str,
    pub concurrency: Concurrency,
    pub sandbox_approval: SandboxApproval,
    pub shell_policy: ShellPolicyClass,
    pub max_output_chars: usize,
}

impl ToolSpec {
    pub fn to_meta(self) -> ToolMeta {
        ToolMeta {
            name: Cow::Borrowed(self.name),
            pack: ToolPack::Builtin(self.pack),
            description: Cow::Borrowed(self.description),
            concurrency: self.concurrency,
            sandbox_approval: self.sandbox_approval,
            shell_policy: self.shell_policy,
            max_output_chars: self.max_output_chars,
        }
    }
}

/// Runtime metadata describing a registered tool (built-in, MCP, or custom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolMeta {
    pub name: Cow<'static, str>,
    pub pack: ToolPack,
    pub description: Cow<'static, str>,
    pub concurrency: Concurrency,
    pub sandbox_approval: SandboxApproval,
    pub shell_policy: ShellPolicyClass,
    pub max_output_chars: usize,
}

impl ToolMeta {
    pub fn new(
        name: impl Into<Cow<'static, str>>,
        pack: ToolPack,
        description: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self {
            name: name.into(),
            pack,
            description: description.into(),
            concurrency: Concurrency::Sequential,
            sandbox_approval: SandboxApproval::RequireApproval,
            shell_policy: ShellPolicyClass::None,
            max_output_chars: DEFAULT_MAX_OUTPUT_CHARS,
        }
    }

    pub fn custom(
        name: impl Into<Cow<'static, str>>,
        description: impl Into<Cow<'static, str>>,
    ) -> Self {
        Self::new(name, ToolPack::Custom, description)
    }

    pub fn parallel(mut self) -> Self {
        self.concurrency = Concurrency::Parallel;
        self
    }

    pub fn sequential(mut self) -> Self {
        self.concurrency = Concurrency::Sequential;
        self
    }

    pub fn auto_in_sandbox(mut self) -> Self {
        self.sandbox_approval = SandboxApproval::AutoInSandbox;
        self
    }

    pub fn shell_policy(mut self, class: ShellPolicyClass) -> Self {
        self.shell_policy = class;
        self
    }

    pub fn max_output_chars(mut self, chars: usize) -> Self {
        self.max_output_chars = chars;
        self
    }

    pub fn is_read_only(&self) -> bool {
        self.concurrency == Concurrency::Parallel
    }
}

impl From<ToolSpec> for ToolMeta {
    fn from(spec: ToolSpec) -> Self {
        spec.to_meta()
    }
}

/// Successful tool output returned to the model.
///
/// `artifacts` carries opaque artifact IDs (e.g. PNG screenshots) that are attached
/// natively to the next model turn rather than serialized into prompt text.
/// `subagent_trace` carries UI/storage-only subagent execution telemetry and is never
/// serialized into parent model prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolResponse {
    pub text: String,
    pub artifacts: Vec<String>,
    pub subagent_trace: Option<Box<crate::agent::events::SubagentTrace>>,
}

impl ToolResponse {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            artifacts: Vec::new(),
            subagent_trace: None,
        }
    }

    pub fn with_artifact(mut self, artifact_id: impl Into<String>) -> Self {
        self.artifacts.push(artifact_id.into());
        self
    }

    pub fn with_artifacts(mut self, artifacts: Vec<String>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub fn with_subagent_trace(mut self, trace: crate::agent::events::SubagentTrace) -> Self {
        self.subagent_trace = Some(Box::new(trace));
        self
    }
}

impl From<String> for ToolResponse {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for ToolResponse {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

/// Structured tool error surfaced cleanly to the model and test assertions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("cancelled: {0}")]
    Cancelled(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("{0}")]
    Execution(String),
    #[error("{message}")]
    SubagentFailed {
        message: String,
        trace: Box<crate::agent::events::SubagentTrace>,
    },
}

impl ToolError {
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::InvalidArguments(msg.into())
    }

    pub fn denied(msg: impl Into<String>) -> Self {
        Self::PermissionDenied(msg.into())
    }

    pub fn cancelled(msg: impl Into<String>) -> Self {
        Self::Cancelled(msg.into())
    }

    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::Unavailable(msg.into())
    }

    pub fn exec(msg: impl Into<String>) -> Self {
        Self::Execution(msg.into())
    }
}

impl From<JailError> for ToolError {
    fn from(err: JailError) -> Self {
        match err {
            JailError::DeniedHard(reason) => Self::PermissionDenied(reason),
            e @ JailError::NeedsEscalation { .. } => Self::PermissionDenied(e.into_tool_error()),
            JailError::Io(msg) => Self::Execution(msg),
        }
    }
}

impl From<String> for ToolError {
    fn from(msg: String) -> Self {
        Self::Execution(msg)
    }
}

impl From<&str> for ToolError {
    fn from(msg: &str) -> Self {
        Self::Execution(msg.to_owned())
    }
}

pub type ToolResult = Result<ToolResponse, ToolError>;

/// Dyn-safe runtime tool interface stored inside [`super::ToolRegistry`].
pub trait Tool: Send + Sync {
    fn meta(&self) -> ToolMeta;

    /// Complete JSON Schema used to validate tool calls and declare native API tools.
    fn parameters_schema(&self) -> Value;

    /// Optional simplified schema rendered in the initial non-native prompt (e.g. progressive
    /// disclosure where `help` reveals the complete schema). Execution always validates against
    /// [`Self::parameters_schema`].
    fn initial_parameters_schema(&self) -> Value {
        self.parameters_schema()
    }

    /// Argument-aware concurrency policy (defaults to [`ToolMeta::concurrency`]).
    fn concurrency_for_args(&self, _args: &Value) -> Concurrency {
        self.meta().concurrency
    }

    /// Execute the tool after schema validation and cancellation checks.
    fn execute(&self, args: &Value, ctx: &ToolContext) -> ToolResult;

    /// Lifecycle hook invoked once after an entire step batch finishes executing
    /// (before the next model turn). Enables tool-owned per-run state transitions
    /// without hardcoding tool names in `CodingAgent`.
    fn on_step_complete(&self, _batch: &[(&ToolCallRequest, &ToolOutput)], _ctx: &ToolContext) {}
}

/// High-level ergonomic trait for authoring tools with strongly-typed arguments.
///
/// Derive `Deserialize` and `JsonSchema` on `Args`; wrap into `Arc<dyn Tool>` via
/// [`into_tool`] or register directly with `ToolRegistry::register_typed`.
pub trait TypedTool: Send + Sync + 'static {
    type Args: DeserializeOwned + JsonSchema + Send;

    fn meta(&self) -> ToolMeta;

    /// Override auto-generated schema when a custom combinator schema is needed.
    fn parameters_schema_override(&self) -> Option<Value> {
        None
    }

    /// Override the initial prompt schema for progressive disclosure.
    fn initial_parameters_schema_override(&self) -> Option<Value> {
        None
    }

    /// Argument-aware concurrency decision based on already-parsed typed args.
    fn concurrency_for(&self, _args: &Self::Args) -> Concurrency {
        self.meta().concurrency
    }

    fn run(&self, args: Self::Args, ctx: &ToolContext) -> ToolResult;

    fn on_step_complete(&self, _batch: &[(&ToolCallRequest, &ToolOutput)], _ctx: &ToolContext) {}
}

/// Blanket adapter turning any [`TypedTool`] into a dyn-safe [`Tool`].
pub struct TypedToolAdapter<T: TypedTool> {
    inner: T,
    cached_schema: OnceLock<Value>,
}

impl<T: TypedTool> TypedToolAdapter<T> {
    pub fn new(inner: T) -> Self {
        Self {
            inner,
            cached_schema: OnceLock::new(),
        }
    }

    fn schema(&self) -> &Value {
        self.cached_schema.get_or_init(|| {
            self.inner
                .parameters_schema_override()
                .unwrap_or_else(schema_for_args::<T::Args>)
        })
    }
}

/// Wrap any [`TypedTool`] into an `Arc<dyn Tool>`.
pub fn into_tool<T: TypedTool>(tool: T) -> Arc<dyn Tool> {
    Arc::new(TypedToolAdapter::new(tool))
}

impl<T: TypedTool> Tool for TypedToolAdapter<T> {
    fn meta(&self) -> ToolMeta {
        self.inner.meta()
    }

    fn parameters_schema(&self) -> Value {
        self.schema().clone()
    }

    fn initial_parameters_schema(&self) -> Value {
        self.inner
            .initial_parameters_schema_override()
            .unwrap_or_else(|| self.parameters_schema())
    }

    fn concurrency_for_args(&self, args: &Value) -> Concurrency {
        match serde_json::from_value::<T::Args>(args.clone()) {
            Ok(parsed) => self.inner.concurrency_for(&parsed),
            Err(_) => self.inner.meta().concurrency,
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> ToolResult {
        let parsed: T::Args = serde_json::from_value(args.clone())
            .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        self.inner.run(parsed, ctx)
    }

    fn on_step_complete(&self, batch: &[(&ToolCallRequest, &ToolOutput)], ctx: &ToolContext) {
        self.inner.on_step_complete(batch, ctx);
    }
}
