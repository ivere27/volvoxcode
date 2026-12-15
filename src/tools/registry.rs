//! `ToolRegistry`, `ToolRegistryBuilder`, validated execution pipeline, parallel batch scheduler,
//! output truncation, and post-step lifecycle hooks.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::agent::events::{OutputStream, ToolCallRequest, ToolOutput};
use crate::domain::{ToolDefinition, ToolKind};

use super::builtin::{self, BrowserRuntime, BuiltinRuntime, SubagentRunner};
use super::context::ToolContext;
use super::contract::{into_tool, Concurrency, Tool, ToolError, ToolMeta, ToolPack, TypedTool};
use super::schema::{format_tool_signature, strip_optional_nulls, validate_args_detailed};

/// Ordered map of registered tools driving schema export, prompt rendering,
/// validated single-call dispatch, and parallel read-only batch execution.
#[derive(Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::coding_defaults()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: BTreeMap::new(),
        }
    }

    pub fn builder() -> ToolRegistryBuilder {
        ToolRegistryBuilder::new()
    }

    /// Standard coding toolset (fs_read + AST, fs_edit, shell, web/browser, delegate)
    /// without live browser or subagent runtime ports attached.
    pub fn coding_defaults() -> Self {
        Self::builder().with_coding_tools().build()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.meta().name.into_owned();
        self.tools.insert(name, tool);
    }

    pub fn register_typed<T: TypedTool>(&mut self, tool: T) {
        self.register(into_tool(tool));
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    pub fn remove_pack(&mut self, pack: &ToolPack) {
        self.tools.retain(|_, t| &t.meta().pack != pack);
    }

    pub fn retain_names(&mut self, allowed: &BTreeSet<String>) {
        self.tools.retain(|name, _| allowed.contains(name));
    }

    pub fn remove_names(&mut self, excluded: &[&str]) {
        if excluded.is_empty() {
            return;
        }
        self.tools
            .retain(|name, _| !excluded.contains(&name.as_str()));
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn Tool>> {
        self.tools.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn has_pack(&self, pack: &ToolPack) -> bool {
        self.tools.values().any(|t| &t.meta().pack == pack)
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn tool_names(&self) -> BTreeSet<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn tools(&self) -> impl Iterator<Item = &Arc<dyn Tool>> {
        self.tools.values()
    }

    pub fn metas(&self) -> Vec<ToolMeta> {
        self.tools.values().map(|t| t.meta()).collect()
    }

    pub fn list_schemas(&self) -> Vec<Value> {
        self.schemas_with_overrides(&BTreeMap::new(), false)
    }

    pub fn list_schemas_with_overrides(&self, overrides: &BTreeMap<String, String>) -> Vec<Value> {
        self.schemas_with_overrides(overrides, false)
    }

    pub fn list_initial_schemas_with_overrides(
        &self,
        overrides: &BTreeMap<String, String>,
    ) -> Vec<Value> {
        self.schemas_with_overrides(overrides, true)
    }

    /// Export registered tools as typed [`ToolDefinition`]s for native JSON Schema API calls.
    pub fn tool_definitions(&self, overrides: &BTreeMap<String, String>) -> Vec<ToolDefinition> {
        self.tools
            .values()
            .map(|t| {
                let meta = t.meta();
                let name = meta.name.into_owned();
                let description = overrides
                    .get(&name)
                    .cloned()
                    .unwrap_or_else(|| meta.description.into_owned());
                ToolDefinition {
                    kind: ToolKind::Function,
                    name,
                    description,
                    parameters: t.parameters_schema(),
                }
            })
            .collect()
    }

    /// Render the compact `[TOOLS]` block used by non-native text prompts.
    pub fn render_compact_tools_block(&self, overrides: &BTreeMap<String, String>) -> String {
        self.list_initial_schemas_with_overrides(overrides)
            .iter()
            .map(|t| {
                let name = t["name"].as_str().unwrap_or_default();
                let desc = t["description"].as_str().unwrap_or_default();
                format_tool_signature(name, desc, &t["parameters"])
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn schemas_with_overrides(
        &self,
        overrides: &BTreeMap<String, String>,
        initial: bool,
    ) -> Vec<Value> {
        self.tools
            .values()
            .map(|t| {
                let meta = t.meta();
                let name = meta.name.as_ref();
                let desc = overrides
                    .get(name)
                    .map(String::as_str)
                    .unwrap_or_else(|| meta.description.as_ref());
                json!({
                    "name": name,
                    "description": desc,
                    "parameters": if initial {
                        t.initial_parameters_schema()
                    } else {
                        t.parameters_schema()
                    },
                })
            })
            .collect()
    }

    /// Execute one tool call through the full safety pipeline:
    /// 1. Lookup tool
    /// 2. Cancellation pre-check
    /// 3. Field-level JSON Schema validation (tolerating explicit `null` for optional keys)
    /// 4. Panic-isolated execution (`catch_unwind`)
    /// 5. Output head+tail truncation honoring `ToolMeta::max_output_chars`
    pub fn execute_call(&self, call: &ToolCallRequest, ctx: &ToolContext) -> ToolOutput {
        let started = Instant::now();
        let make = |ok: bool, output: String| ToolOutput {
            call_id: call.call_id.clone(),
            tool: call.tool.clone(),
            ok,
            output,
            artifacts: Vec::new(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            subagent_trace: None,
        };

        let Some(tool) = self.tools.get(&call.tool) else {
            return make(
                false,
                format!(
                    "unknown tool '{}'. Available tools: {}",
                    call.tool,
                    self.tools.keys().cloned().collect::<Vec<_>>().join(", ")
                ),
            );
        };
        if ctx.is_cancelled() {
            return make(false, "error: cancelled before execution".into());
        }

        let schema = tool.parameters_schema();
        if let Err(reason) = validate_args_detailed(&schema, &call.args) {
            return make(false, format!("error: invalid arguments: {reason}"));
        }

        let cleaned_args = strip_optional_nulls(&schema, &call.args);
        let effective_args = cleaned_args.as_ref().unwrap_or(&call.args);
        let max_output_chars = tool.meta().max_output_chars;
        let bound_ctx;
        let exec_ctx = if ctx.call_id.is_none() && call.call_id.is_some() {
            bound_ctx = ctx.with_call_id(call.call_id.clone());
            &bound_ctx
        } else {
            ctx
        };

        // A panicking tool must never take the whole agent thread down.
        let res = catch_unwind(AssertUnwindSafe(|| tool.execute(effective_args, exec_ctx)))
            .unwrap_or_else(|payload| {
                let detail = payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let msg = match detail {
                    Some(d) => format!("tool panicked: {d}"),
                    None => "tool panicked".to_string(),
                };
                Err(ToolError::exec(msg))
            });
        let truncation_hint = if call.tool == "run_shell" && self.tools.contains_key("spawn_agent")
        {
            Some(
                "for large test/build suites consider filtering flags or delegating to spawn_agent(mode=\"verify\")",
            )
        } else {
            None
        };
        match res {
            Ok(raw) => {
                let mut out = make(
                    true,
                    truncate_tool_output_with_hint(&raw.text, max_output_chars, truncation_hint),
                );
                out.artifacts = raw.artifacts;
                out.subagent_trace = raw.subagent_trace;
                out
            }
            Err(ToolError::SubagentFailed { message, trace }) => {
                let mut out = make(
                    false,
                    format!(
                        "error: {}",
                        truncate_tool_output(&message, max_output_chars)
                    ),
                );
                out.subagent_trace = Some(trace);
                out
            }
            Err(err) => make(
                false,
                format!(
                    "error: {}",
                    truncate_tool_output(&err.to_string(), max_output_chars)
                ),
            ),
        }
    }

    fn call_concurrency(&self, call: &ToolCallRequest) -> Concurrency {
        self.tools
            .get(&call.tool)
            .map_or(Concurrency::Sequential, |t| {
                t.concurrency_for_args(&call.args)
            })
    }

    /// Execute all calls of one model step.
    /// - Adjacent `Concurrency::Parallel` calls run concurrently together.
    /// - Adjacent `Concurrency::Scoped(prefixes)` calls run concurrently ONLY while their
    ///   prefixes are pairwise disjoint with all prefixes already in the group.
    /// - `Concurrency::Sequential` calls always run alone in call order.
    ///
    /// Results preserve call order, and `on_start` / `on_output` / `on_done` fire in strict
    /// causal order per call.
    pub fn execute_batch(
        &self,
        calls: &[ToolCallRequest],
        ctx: &ToolContext,
        on_start: &(dyn Fn(usize, &ToolCallRequest) + Sync),
        on_output: &(dyn Fn(usize, &ToolCallRequest, OutputStream, &str) + Sync),
        on_done: &(dyn Fn(usize, &ToolCallRequest, &ToolOutput) + Sync),
    ) -> Vec<ToolOutput> {
        self.execute_batch_with_call_ids(
            calls,
            ctx,
            &|_idx, call| call.call_id.clone(),
            on_start,
            on_output,
            on_done,
        )
    }

    /// Same as [`Self::execute_batch`], with a custom `call_id_for` provider injected into
    /// each call's [`ToolContext::call_id`] (e.g. `s{step}_c{index}` from `CodingAgent`).
    pub fn execute_batch_with_call_ids(
        &self,
        calls: &[ToolCallRequest],
        ctx: &ToolContext,
        call_id_for: &(dyn Fn(usize, &ToolCallRequest) -> Option<String> + Sync),
        on_start: &(dyn Fn(usize, &ToolCallRequest) + Sync),
        on_output: &(dyn Fn(usize, &ToolCallRequest, OutputStream, &str) + Sync),
        on_done: &(dyn Fn(usize, &ToolCallRequest, &ToolOutput) + Sync),
    ) -> Vec<ToolOutput> {
        enum BatchMsg {
            Output(usize, OutputStream, String),
            Done(usize, ToolOutput),
        }

        let canon_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        let concurrencies: Vec<Concurrency> = calls
            .iter()
            .map(|c| match self.call_concurrency(c) {
                Concurrency::Scoped(prefixes) => {
                    let mut resolved = Vec::with_capacity(prefixes.len());
                    for rel in &prefixes {
                        match crate::agent::sandbox::fs_jail::canonicalize_scope_prefix(
                            &canon_root,
                            rel,
                        ) {
                            Some(p) => resolved.push(p),
                            // Any symlink pointing to workspace root, outside workspace, or
                            // protected metadata falls back to sequential execution.
                            None => return Concurrency::Sequential,
                        }
                    }
                    if resolved.is_empty() {
                        Concurrency::Sequential
                    } else {
                        Concurrency::Scoped(resolved)
                    }
                }
                other => other,
            })
            .collect();
        let mut results: Vec<Option<ToolOutput>> = vec![None; calls.len()];
        let mut idx = 0;
        while idx < calls.len() {
            let mut end = idx + 1;
            match &concurrencies[idx] {
                Concurrency::Parallel => {
                    while end < calls.len() && concurrencies[end] == Concurrency::Parallel {
                        end += 1;
                    }
                }
                Concurrency::Scoped(first_prefixes) if !first_prefixes.is_empty() => {
                    let mut group_prefixes = first_prefixes.clone();
                    while end < calls.len() {
                        if let Concurrency::Scoped(next_prefixes) = &concurrencies[end] {
                            if Concurrency::scopes_disjoint(&group_prefixes, next_prefixes) {
                                group_prefixes.extend(next_prefixes.iter().cloned());
                                end += 1;
                                continue;
                            }
                        }
                        break;
                    }
                }
                Concurrency::Scoped(_) | Concurrency::Sequential => {}
            }
            // Emit all `on_start` notifications synchronously on the coordinator thread before
            // spawning worker threads so `ToolStarted` is causally ordered ahead of any
            // in-execution events (e.g. `SubagentStatus(Started)`).
            for (i, call) in calls.iter().enumerate().take(end).skip(idx) {
                on_start(i, call);
            }
            let (tx, rx) = std::sync::mpsc::channel::<BatchMsg>();
            std::thread::scope(|s| {
                let mut handles = Vec::with_capacity(end - idx);
                for (i, call) in calls.iter().enumerate().take(end).skip(idx) {
                    let worker_tx = tx.clone();
                    let existing_cb = ctx.on_output.clone();
                    let out_tx = worker_tx.clone();
                    let call_id = call_id_for(i, call);
                    let call_ctx = ctx.with_call_context(
                        call_id,
                        Arc::new(move |stream, text| {
                            if let Some(prev) = &existing_cb {
                                prev(stream, text);
                            }
                            let _ = out_tx.send(BatchMsg::Output(i, stream, text.to_owned()));
                        }),
                    );
                    handles.push((
                        i,
                        s.spawn(move || {
                            let out = self.execute_call(call, &call_ctx);
                            let _ = worker_tx.send(BatchMsg::Done(i, out));
                        }),
                    ));
                }
                drop(tx);
                for msg in rx {
                    match msg {
                        BatchMsg::Output(i, stream, text) => {
                            on_output(i, &calls[i], stream, &text);
                        }
                        BatchMsg::Done(i, out) => {
                            on_done(i, &calls[i], &out);
                            results[i] = Some(out);
                        }
                    }
                }
                for (i, handle) in handles {
                    if handle.join().is_err() && results[i].is_none() {
                        let out = ToolOutput {
                            call_id: calls[i].call_id.clone(),
                            tool: calls[i].tool.clone(),
                            ok: false,
                            output: "error: tool worker thread panicked".into(),
                            artifacts: Vec::new(),
                            elapsed_ms: 0,
                            subagent_trace: None,
                        };
                        on_done(i, &calls[i], &out);
                        results[i] = Some(out);
                    }
                }
            });
            idx = end;
        }
        results.into_iter().flatten().collect()
    }

    /// Notify registered tools that a model step batch has completed (before the next turn).
    pub fn on_step_complete(
        &self,
        calls: &[ToolCallRequest],
        outputs: &[ToolOutput],
        ctx: &ToolContext,
    ) {
        let pairs: Vec<(&ToolCallRequest, &ToolOutput)> = calls.iter().zip(outputs).collect();
        for tool in self.tools.values() {
            tool.on_step_complete(&pairs, ctx);
        }
    }
}

/// Fluent builder for composing custom or policy-driven [`ToolRegistry`] instances.
#[derive(Default)]
pub struct ToolRegistryBuilder {
    registry: ToolRegistry,
    browser: Option<Arc<dyn BrowserRuntime>>,
    subagent: Option<Arc<dyn SubagentRunner>>,
    include_coding: bool,
}

impl ToolRegistryBuilder {
    pub fn new() -> Self {
        Self {
            registry: ToolRegistry::new(),
            browser: None,
            subagent: None,
            include_coding: false,
        }
    }

    /// Register the standard coding packs (`fs_read`, `fs_edit`, `shell`, `browser`, `delegate`).
    pub fn with_coding_tools(mut self) -> Self {
        self.include_coding = true;
        self
    }

    /// Attach a live [`BrowserRuntime`] for `browser_fetch` and `browser_control`.
    pub fn with_browser(mut self, runtime: Arc<dyn BrowserRuntime>) -> Self {
        self.browser = Some(runtime);
        self
    }

    /// Attach a live [`SubagentRunner`] for `spawn_agent`.
    pub fn with_subagent(mut self, runner: Arc<dyn SubagentRunner>) -> Self {
        self.subagent = Some(runner);
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.registry.register(tool);
        self
    }

    pub fn with_typed_tool<T: TypedTool>(mut self, tool: T) -> Self {
        self.registry.register_typed(tool);
        self
    }

    pub fn without_tool(mut self, name: &str) -> Self {
        self.registry.remove(name);
        self
    }

    pub fn without_pack(mut self, pack: &ToolPack) -> Self {
        self.registry.remove_pack(pack);
        self
    }

    /// Assemble tools governed by `policy` and `runtime` ports.
    pub fn from_policy(policy: &crate::rpc::pb::ExecutionPolicy, runtime: BuiltinRuntime) -> Self {
        Self {
            registry: builtin::assemble_for_policy(policy, runtime),
            browser: None,
            subagent: None,
            include_coding: false,
        }
    }

    pub fn build(mut self) -> ToolRegistry {
        if self.include_coding {
            let mut base =
                builtin::register_coding_tools(self.browser.take(), self.subagent.take());
            for tool in self.registry.tools.into_values() {
                base.register(tool);
            }
            return base;
        }
        if let Some(browser) = self.browser.take() {
            if self.registry.contains("browser_fetch") {
                self.registry
                    .register_typed(builtin::web::BrowserFetchTool::new(Some(Arc::clone(
                        &browser,
                    ))));
            }
            if self.registry.contains("browser_control") {
                self.registry
                    .register(Arc::new(builtin::web::BrowserControlTool::new(Some(
                        browser,
                    ))));
            }
        }
        if let Some(subagent) = self.subagent.take() {
            if self.registry.contains("spawn_agent") {
                self.registry
                    .register_typed(builtin::delegate::SpawnAgentTool::new(Some(Arc::clone(
                        &subagent,
                    ))));
            }
            if self.registry.contains("resume_agent") {
                self.registry
                    .register_typed(builtin::delegate::ResumeAgentTool::new(Some(subagent)));
            }
        }
        self.registry
    }
}

/// Keep the head (60%) and tail (40%) of oversized output (errors usually sit at the end).
pub fn truncate_tool_output(s: &str, max_chars: usize) -> String {
    truncate_tool_output_with_hint(s, max_chars, None)
}

/// Same as [`truncate_tool_output`], optionally appending a short hint inside the truncation marker.
pub fn truncate_tool_output_with_hint(s: &str, max_chars: usize, hint: Option<&str>) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_owned();
    }
    let head_n = max_chars * 6 / 10;
    let tail_n = max_chars - head_n;
    let head: String = s.chars().take(head_n).collect();
    let tail: String = s.chars().skip(count - tail_n).collect();
    let omitted = count - max_chars;
    match hint {
        Some(h) if !h.is_empty() => {
            format!("{head}\n... [truncated {omitted} chars; {h}] ...\n{tail}")
        }
        _ => format!("{head}\n... [truncated {omitted} chars] ...\n{tail}"),
    }
}
