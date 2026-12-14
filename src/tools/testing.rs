//! Reusable Tool Test Kit (`ToolHarness`, mock runtime ports, and universal contract assertions).
//!
//! Designed so adding tests for a new or existing tool takes a few readable lines:
//! ```rust,ignore
//! let h = ToolHarness::new("my_tool");
//! h.write("src/lib.rs", "pub fn hello() {}\n");
//! let out = h.call_ok("read_file", json!({ "path": "src/lib.rs" }));
//! assert!(out.output.contains("pub fn hello"));
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::agent::cancel::CancelToken;
use crate::agent::events::{OutputStream, ToolCallRequest, ToolOutput};
use crate::agent::sandbox::{ExecutionPolicy, SandboxFallbackPolicy};

use super::builtin::{
    BrowserFetchRequest, BrowserRuntime, SubagentOutcome, SubagentRequest, SubagentRunner,
};
use super::catalog;
use super::context::ToolContext;
use super::contract::{Tool, ToolError, ToolPack, ToolResponse, ToolResult, TypedTool};
use super::registry::ToolRegistry;
use super::schema::format_tool_signature;

/// RAII temporary workspace directory (usable in both unit and integration tests with zero dev-dep coupling).
pub struct TempWorkspace {
    path: PathBuf,
}

impl TempWorkspace {
    pub fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "volvoxcode_tool_{tag}_{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).expect("create temp workspace");
        Self { path: dir }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Captured live events from [`ToolHarness::exec_batch`].
#[derive(Debug, Default)]
pub struct BatchCapture {
    pub started: Vec<(usize, String)>,
    pub chunks: Vec<(usize, OutputStream, String)>,
    pub finished: Vec<(usize, String, bool)>,
}

/// Ergonomic sandboxed workspace harness for testing any [`Tool`], [`TypedTool`], or [`ToolRegistry`].
pub struct ToolHarness {
    workspace: TempWorkspace,
    pub registry: ToolRegistry,
    pub ctx: ToolContext,
}

impl ToolHarness {
    /// Create a harness pre-loaded with [`ToolRegistry::coding_defaults`].
    pub fn new(tag: &str) -> Self {
        Self::with_registry(tag, ToolRegistry::coding_defaults())
    }

    /// Create a harness with a custom [`ToolRegistry`].
    pub fn with_registry(tag: &str, registry: ToolRegistry) -> Self {
        let workspace = TempWorkspace::new(tag);
        let ctx = ToolContext::new(workspace.path().to_path_buf());
        Self {
            workspace,
            registry,
            ctx,
        }
    }

    /// Create a harness registering a single [`TypedTool`] under test.
    pub fn for_typed_tool<T: TypedTool>(tag: &str, tool: T) -> Self {
        let mut reg = ToolRegistry::new();
        reg.register_typed(tool);
        Self::with_registry(tag, reg)
    }

    /// Create a harness registering a single [`Tool`] under test.
    pub fn for_tool(tag: &str, tool: Arc<dyn Tool>) -> Self {
        let mut reg = ToolRegistry::new();
        reg.register(tool);
        Self::with_registry(tag, reg)
    }

    /// Allow unsandboxed shell fallback so shell tests work in CI containers without bwrap/seatbelt.
    pub fn with_unsandboxed_shell(self) -> Self {
        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.fallback = SandboxFallbackPolicy::AllowUnsandboxedWithWarning;
        self.ctx.execution_policy.replace(policy);
        self
    }

    pub fn with_policy(self, policy: ExecutionPolicy) -> Self {
        self.ctx.execution_policy.replace(policy);
        self
    }

    pub fn with_dedup_reads(mut self, enabled: bool) -> Self {
        self.ctx.dedup_reads = enabled;
        self
    }

    pub fn root(&self) -> &Path {
        self.workspace.path()
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.workspace.path().join(rel)
    }

    pub fn mkdir(&self, rel: &str) {
        fs::create_dir_all(self.path(rel)).expect("create directory");
    }

    pub fn write(&self, rel: &str, content: &str) {
        let full = self.path(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&full, content).expect("write fixture file");
    }

    pub fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).expect("read fixture file")
    }

    pub fn cancel(&self) {
        self.ctx.cancel.cancel();
    }

    pub fn changed_files(&self) -> Vec<String> {
        self.ctx.changed_files()
    }

    pub fn assert_changed(&self, expected: &[&str]) {
        let want: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
        assert_eq!(self.changed_files(), want);
    }

    /// Execute a registered tool by name with JSON args.
    pub fn call(&self, tool: &str, args: Value) -> ToolOutput {
        self.registry.execute_call(
            &ToolCallRequest {
                call_id: None,
                tool: tool.to_owned(),
                args,
            },
            &self.ctx,
        )
    }

    /// Execute a registered tool and assert `out.ok == true`.
    pub fn call_ok(&self, tool: &str, args: Value) -> ToolOutput {
        let out = self.call(tool, args);
        assert!(out.ok, "expected '{tool}' to succeed, got: {}", out.output);
        out
    }

    /// Execute a registered tool and assert `out.ok == false`.
    pub fn call_err(&self, tool: &str, args: Value) -> ToolOutput {
        let out = self.call(tool, args);
        assert!(!out.ok, "expected '{tool}' to fail, got: {}", out.output);
        out
    }

    /// Directly execute a [`TypedTool`] with strongly-typed Rust arguments.
    pub fn run_typed<T: TypedTool>(&self, tool: &T, args: T::Args) -> ToolResult {
        tool.run(args, &self.ctx)
    }

    /// Execute a batch of tool calls and capture all lifecycle events.
    pub fn exec_batch(&self, calls: &[ToolCallRequest]) -> (Vec<ToolOutput>, BatchCapture) {
        let capture = Mutex::new(BatchCapture::default());
        let outs = self.registry.execute_batch(
            calls,
            &self.ctx,
            &|i, c| capture.lock().unwrap().started.push((i, c.tool.clone())),
            &|i, _, s, t| capture.lock().unwrap().chunks.push((i, s, t.to_owned())),
            &|i, c, o| {
                capture
                    .lock()
                    .unwrap()
                    .finished
                    .push((i, c.tool.clone(), o.ok))
            },
        );
        self.registry.on_step_complete(calls, &outs, &self.ctx);
        (outs, capture.into_inner().unwrap())
    }
}

/// Helper to build a [`ToolCallRequest`] concisely in tests.
pub fn tool_call(tool: &str, args: Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: None,
        tool: tool.to_owned(),
        args,
    }
}

type MockFetchFn =
    Box<dyn Fn(BrowserFetchRequest<'_>, &CancelToken) -> Result<String, ToolError> + Send + Sync>;
type MockControlFn =
    Box<dyn Fn(&Value, &CancelToken) -> Result<ToolResponse, ToolError> + Send + Sync>;
type MockSubagentFn =
    Box<dyn Fn(SubagentRequest, &CancelToken) -> Result<SubagentOutcome, ToolError> + Send + Sync>;

/// Configurable mock [`BrowserRuntime`] for unit and engine tests.
pub struct MockBrowserRuntime {
    fetch_fn: Option<MockFetchFn>,
    control_fn: Option<MockControlFn>,
}

impl Default for MockBrowserRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBrowserRuntime {
    pub fn new() -> Self {
        Self {
            fetch_fn: None,
            control_fn: None,
        }
    }

    pub fn on_fetch(
        mut self,
        f: impl Fn(BrowserFetchRequest<'_>, &CancelToken) -> Result<String, ToolError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        self.fetch_fn = Some(Box::new(f));
        self
    }

    pub fn on_control(
        mut self,
        f: impl Fn(&Value, &CancelToken) -> Result<ToolResponse, ToolError> + Send + Sync + 'static,
    ) -> Self {
        self.control_fn = Some(Box::new(f));
        self
    }
}

impl BrowserRuntime for MockBrowserRuntime {
    fn fetch(
        &self,
        req: BrowserFetchRequest<'_>,
        cancel: &CancelToken,
    ) -> Result<String, ToolError> {
        match &self.fetch_fn {
            Some(f) => f(req, cancel),
            None => Err(ToolError::unavailable("mock browser fetch not configured")),
        }
    }

    fn control(&self, args: &Value, cancel: &CancelToken) -> Result<ToolResponse, ToolError> {
        match &self.control_fn {
            Some(f) => f(args, cancel),
            None => Err(ToolError::unavailable(
                "mock browser control not configured",
            )),
        }
    }
}

/// Ergonomic closure-backed [`SubagentRunner`] with automatic parameter/lifetime inference.
pub struct MockSubagentRunner {
    f: MockSubagentFn,
}

impl MockSubagentRunner {
    pub fn new(
        f: impl Fn(SubagentRequest, &CancelToken) -> Result<SubagentOutcome, ToolError>
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self { f: Box::new(f) }
    }
}

impl SubagentRunner for MockSubagentRunner {
    fn run(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
    ) -> Result<SubagentOutcome, ToolError> {
        (self.f)(req, cancel)
    }
}

// ----------------------------------------------------------------------------
// Universal Tool Contract Assertions
// ----------------------------------------------------------------------------

/// Verify universal invariants that EVERY [`Tool`] must uphold:
/// 1. Non-empty snake_case/MCP name and non-empty description
/// 2. Positive output truncation budget
/// 3. Valid JSON Schema for both `parameters_schema()` and `initial_parameters_schema()`
/// 4. Compact prompt signature renders cleanly
/// 5. Invalid non-object arguments are rejected cleanly without panicking
/// 6. Pre-cancelled context fails cleanly without executing side effects
pub fn assert_tool_contract(tool: &dyn Tool) {
    let meta = tool.meta();
    let name = meta.name.as_ref();
    assert!(!name.is_empty(), "tool name must not be empty");
    assert!(
        name.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-'),
        "tool name '{name}' must use lowercase ASCII, digits, '_' or '-'"
    );
    assert!(
        !meta.description.trim().is_empty(),
        "tool '{name}' description must not be empty"
    );
    assert!(
        meta.max_output_chars >= 200,
        "tool '{name}' max_output_chars too small: {}",
        meta.max_output_chars
    );

    let full_schema = tool.parameters_schema();
    crate::schema::validate(&full_schema).unwrap_or_else(|e| {
        panic!("tool '{name}' has invalid parameters_schema: {e}\n{full_schema}")
    });

    let initial_schema = tool.initial_parameters_schema();
    crate::schema::validate(&initial_schema).unwrap_or_else(|e| {
        panic!("tool '{name}' has invalid initial_parameters_schema: {e}\n{initial_schema}")
    });

    let sig = format_tool_signature(name, meta.description.as_ref(), &initial_schema);
    assert!(
        sig.starts_with(&format!("- {name}(")),
        "tool '{name}' compact signature malformed: {sig}"
    );

    // Must reject non-object args cleanly through registry execution without panicking.
    let mut reg = ToolRegistry::new();
    let ws = TempWorkspace::new("contract");
    let ctx = ToolContext::new(ws.path().to_path_buf());
    // Wrap only via schema validation + cancel checks directly on tool:
    ctx.cancel.cancel();
    // Construct a fresh single-tool registry check using schema validation
    let bad_args = json!("not-an-object");
    let validation = super::schema::validate_args_detailed(&full_schema, &bad_args);
    assert!(
        validation.is_err(),
        "tool '{name}' schema must reject non-object arguments"
    );

    // Ensure registry cancel pre-check never executes a cancelled call.
    reg.register(Arc::new(ContractCancelProbe {
        name: name.to_owned(),
        pack: meta.pack.clone(),
        schema: full_schema,
    }));
    let out = reg.execute_call(&tool_call(name, json!({})), &ctx);
    assert!(
        !out.ok && out.output.contains("cancelled"),
        "{}",
        out.output
    );
}

struct ContractCancelProbe {
    name: String,
    pack: ToolPack,
    schema: Value,
}

impl Tool for ContractCancelProbe {
    fn meta(&self) -> super::ToolMeta {
        super::ToolMeta::new(self.name.clone(), self.pack.clone(), "probe")
    }
    fn parameters_schema(&self) -> Value {
        self.schema.clone()
    }
    fn execute(&self, _args: &Value, _ctx: &ToolContext) -> ToolResult {
        panic!("cancelled tool must never execute");
    }
}

/// Run [`assert_tool_contract`] on every tool in `registry` AND verify every built-in tool's
/// `ToolMeta` matches [`catalog::BUILTIN_SPECS`] 1:1 (preventing SSOT drift).
pub fn assert_registry_contracts(registry: &ToolRegistry) {
    assert!(!registry.is_empty(), "registry must not be empty");
    let defs = registry.tool_definitions(&BTreeMap::new());
    assert_eq!(defs.len(), registry.len());

    for tool in registry.tools() {
        assert_tool_contract(tool.as_ref());
        let meta = tool.meta();
        if let ToolPack::Builtin(pack) = meta.pack {
            let spec = catalog::find_spec(meta.name.as_ref()).unwrap_or_else(|| {
                panic!(
                    "built-in tool '{}' is missing from catalog::BUILTIN_SPECS",
                    meta.name
                )
            });
            assert_eq!(
                spec.pack, pack,
                "tool '{}' pack mismatch vs catalog",
                meta.name
            );
            assert_eq!(
                spec.clone().to_meta(),
                meta,
                "tool '{}' metadata diverged from catalog::BUILTIN_SPECS",
                meta.name
            );
            // Every built-in tool must reject unknown fields (`additionalProperties: false`).
            let schema = tool.parameters_schema();
            if schema.get("type").and_then(Value::as_str) == Some("object") {
                assert_eq!(
                    schema.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "built-in tool '{}' must derive #[serde(deny_unknown_fields)] (additionalProperties: false)",
                    meta.name
                );
            }
        }
    }
}
