//! Modular unit & contract test suite for the `src/tools/` subsystem.

mod core_packs;
mod fs_and_ast;
mod shell_and_web;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::tools::testing::{
    assert_registry_contracts, assert_tool_contract, tool_call, ToolHarness,
};
use crate::tools::{
    catalog, format_tool_signature, truncate_tool_output, validate_args_detailed, BuiltinPack,
    Concurrency, ToolContext, ToolMeta, ToolPack, ToolRegistry, ToolResponse, ToolResult,
    TypedTool,
};

// ----------------------------------------------------------------------------
// 1. Universal Contract & Catalog SSOT Tests
// ----------------------------------------------------------------------------

#[test]
fn coding_defaults_pass_all_universal_tool_contracts_and_match_catalog() {
    let reg = ToolRegistry::coding_defaults();
    assert_registry_contracts(&reg);

    // Every BuiltinSpec pack has at least one tool, and catalog lookups are self-consistent.
    for pack in BuiltinPack::ALL {
        let names = catalog::tool_names_for_pack(pack.as_str());
        assert!(!names.is_empty(), "pack '{}' has no tools", pack.as_str());
        for name in names {
            assert_eq!(catalog::pack_for_tool(name), ToolPack::Builtin(pack));
        }
    }
    assert_eq!(
        catalog::pack_for_tool("mcp__github__list_issues"),
        ToolPack::Mcp("github".into())
    );
    assert_eq!(catalog::pack_for_tool("my_custom_tool"), ToolPack::Custom);

    // Shell policy classification derived directly from catalog SSOT.
    assert!(catalog::is_shell_command_tool("run_shell"));
    assert!(catalog::is_shell_command_tool("start_process"));
    assert!(!catalog::is_shell_command_tool("process_output"));
    assert!(catalog::is_rememberable_shell_tool("run_shell"));
    assert!(!catalog::is_rememberable_shell_tool("start_process"));
}

// ----------------------------------------------------------------------------
// 2. TypedTool Authoring Ergonomics & Actionable Validation Diagnostics
// ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EchoArgs {
    /// Message to echo back.
    #[schemars(length(min = 1))]
    message: String,
    /// Optional repeat count (1..=5).
    #[schemars(range(min = 1, max = 5))]
    repeat: Option<u64>,
    /// Case transform mode.
    mode: Option<EchoMode>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum EchoMode {
    Plain,
    Upper,
}

struct EchoTool;

impl TypedTool for EchoTool {
    type Args = EchoArgs;

    fn meta(&self) -> ToolMeta {
        ToolMeta::custom(
            "echo_demo",
            "Echo a message with optional repeat and case transform.",
        )
        .parallel()
    }

    fn run(&self, args: EchoArgs, _ctx: &ToolContext) -> ToolResult {
        let count = args.repeat.unwrap_or(1) as usize;
        let text = match args.mode.unwrap_or(EchoMode::Plain) {
            EchoMode::Plain => args.message,
            EchoMode::Upper => args.message.to_uppercase(),
        };
        Ok(ToolResponse::text(vec![text; count].join(" ")))
    }
}

#[test]
fn typed_tool_generates_clean_schema_tolerates_optional_nulls_and_gives_field_errors() {
    let h = ToolHarness::for_typed_tool("echo_demo", EchoTool);
    let tool = h.registry.get("echo_demo").unwrap();
    assert_tool_contract(tool.as_ref());

    let schema = tool.parameters_schema();
    assert!(schema.get("$schema").is_none());
    assert!(schema.get("$defs").is_none());
    assert_eq!(
        schema["properties"]["mode"]["enum"],
        json!(["plain", "upper"])
    );

    // Works with omitted optional fields and with explicit null optional fields.
    let ok1 = h.call_ok("echo_demo", json!({"message": "hi"}));
    assert_eq!(ok1.output, "hi");
    let ok2 = h.call_ok(
        "echo_demo",
        json!({"message": "hi", "repeat": 2, "mode": "upper"}),
    );
    assert_eq!(ok2.output, "HI HI");
    let ok_null = h.call_ok(
        "echo_demo",
        json!({"message": "hi", "repeat": null, "mode": null}),
    );
    assert_eq!(ok_null.output, "hi");

    // Field-level actionable error messages for missing/unknown/range/enum errors.
    let missing = h.call_err("echo_demo", json!({}));
    assert!(
        missing.output.contains("missing required field 'message'"),
        "{}",
        missing.output
    );
    let unknown = h.call_err("echo_demo", json!({"message": "hi", "bogus": 1}));
    assert!(
        unknown.output.contains("unknown field 'bogus'"),
        "{}",
        unknown.output
    );
    let out_of_range = h.call_err("echo_demo", json!({"message": "hi", "repeat": 99}));
    assert!(
        out_of_range.output.contains("repeat") && out_of_range.output.contains("maximum"),
        "{}",
        out_of_range.output
    );
    let bad_enum = h.call_err("echo_demo", json!({"message": "hi", "mode": "shout"}));
    assert!(
        bad_enum.output.contains("mode") && bad_enum.output.contains("plain"),
        "{}",
        bad_enum.output
    );
}

#[test]
fn compact_tool_signatures_rendering_contract() {
    let reg = ToolRegistry::coding_defaults();
    let block = reg.render_compact_tools_block(&BTreeMap::new());

    assert!(
        block.contains("- edit_file(path: str, old_text: str, new_text: str, replace_all?: bool) \u{2014} Replace exact old_text with new_text in a file."),
        "actual: {block}"
    );
    assert!(
        block.contains("- read_file(path: str, start_line?: int, end_line?: int) \u{2014} Read file lines (1-based start_line..end_line, default: first 500 lines)."),
        "actual: {block}"
    );
    assert!(
        block.contains("- browser_control(action: \"help\") \u{2014} Interactive browser session. Call with {\"action\":\"help\"} alone first."),
        "actual: {block}"
    );
    assert!(
        block.contains("- web_fetch(url: str, format?: \"text\"|\"raw\", max_chars?: int) \u{2014} Fast local HTTP/HTTPS fetch (clean Markdown/text or raw, max_chars <= 16000)."),
        "actual: {block}"
    );
    assert!(
        block.contains("- grep_search(pattern: str, path?: str, context?: int, fixed_strings?: bool, glob?: str, head_limit?: int, output_mode?: \"content\"|\"files_with_matches\"|\"count\") \u{2014}"),
        "actual: {block}"
    );
    assert!(
        block.contains("- spawn_agent(mode: \"explore\"|\"review\"|\"verify\"|\"edit\", label: str, task: str, scope?: list[str]) \u{2014}"),
        "actual: {block}"
    );

    // Overrides collapse multiline whitespace cleanly.
    let mut overrides = BTreeMap::new();
    overrides.insert(
        "write_file".to_owned(),
        "Line 1 custom description.\n   Line 2 indented notes.  \nLine 3 final.".to_owned(),
    );
    let custom_block = reg.render_compact_tools_block(&overrides);
    assert!(
        custom_block.contains("- write_file(path: str, content: str) \u{2014} Line 1 custom description. Line 2 indented notes. Line 3 final."),
        "actual: {custom_block}"
    );

    // Array and items type formatting.
    let custom_schema = json!({
        "type": "object",
        "required": ["pattern"],
        "properties": {
            "pattern": { "type": "string" },
            "include_globs": { "type": "array", "items": { "type": "string" } }
        }
    });
    assert_eq!(
        format_tool_signature("custom_grep", "Custom grep description", &custom_schema),
        "- custom_grep(pattern: str, include_globs?: list[str]) \u{2014} Custom grep description"
    );
}

// ----------------------------------------------------------------------------
// 3. Batch Concurrency, Panic Isolation & Output Truncation
// ----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize, JsonSchema)]
struct EmptyArgs {}

struct SleepTool(&'static str, Concurrency);

impl TypedTool for SleepTool {
    type Args = EmptyArgs;

    fn meta(&self) -> ToolMeta {
        let mut m = ToolMeta::custom(self.0, "sleeps");
        m.concurrency = self.1.clone();
        m
    }

    fn run(&self, _args: EmptyArgs, _ctx: &ToolContext) -> ToolResult {
        std::thread::sleep(Duration::from_millis(250));
        Ok(ToolResponse::text(format!("{} done", self.0)))
    }
}

struct PanicTool;

impl TypedTool for PanicTool {
    type Args = EmptyArgs;

    fn meta(&self) -> ToolMeta {
        ToolMeta::custom("boom", "panics for testing")
    }

    fn run(&self, _args: EmptyArgs, _ctx: &ToolContext) -> ToolResult {
        panic!("intentional tool panic");
    }
}

#[test]
fn parallel_calls_run_concurrently_sequential_calls_stay_ordered_and_panics_are_isolated() {
    let mut reg = ToolRegistry::new();
    for n in ["r1", "r2", "r3"] {
        reg.register_typed(SleepTool(n, Concurrency::Parallel));
    }
    reg.register_typed(SleepTool("w1", Concurrency::Sequential));
    reg.register_typed(SleepTool("w2", Concurrency::Sequential));
    reg.register_typed(PanicTool);

    let h = ToolHarness::with_registry("batch_sched", reg);
    let started = Mutex::new(Vec::new());
    let calls: Vec<_> = ["r1", "r2", "r3"]
        .iter()
        .map(|n| tool_call(n, json!({})))
        .collect();
    let t = Instant::now();
    let outs = h.registry.execute_batch(
        &calls,
        &h.ctx,
        &|i, _| started.lock().unwrap().push(i),
        &|_, _, _, _| {},
        &|_, _, _| {},
    );
    assert!(
        t.elapsed() < Duration::from_millis(700),
        "parallel calls took {:?}",
        t.elapsed()
    );
    assert_eq!(
        outs.iter().map(|o| o.output.as_str()).collect::<Vec<_>>(),
        ["r1 done", "r2 done", "r3 done"]
    );
    assert_eq!(started.lock().unwrap().len(), 3);

    // Sequential calls do not overlap.
    let seq_calls: Vec<_> = ["w1", "w2"]
        .iter()
        .map(|n| tool_call(n, json!({})))
        .collect();
    let t = Instant::now();
    let (seq_outs, _) = h.exec_batch(&seq_calls);
    assert!(t.elapsed() >= Duration::from_millis(480));
    assert_eq!(seq_outs.len(), 2);

    // Panicking tools never crash the caller and surface panic details.
    let panicked = h.call_err("boom", json!({}));
    assert!(
        panicked
            .output
            .contains("tool panicked: intentional tool panic"),
        "{}",
        panicked.output
    );
}

#[test]
fn oversized_output_keeps_head_and_tail_and_detailed_validator_checks_nested_items() {
    let big: String = (0..2000).map(|i| format!("line-{i:04}\n")).collect();
    let t = truncate_tool_output(&big, 500);
    assert!(t.contains("line-0000"));
    assert!(t.contains("truncated"));
    assert!(t.contains("line-1999"));

    // Oversized run_shell output includes a verify subagent hint only when spawn_agent is registered.
    struct BigShellTool;
    impl crate::tools::Tool for BigShellTool {
        fn meta(&self) -> ToolMeta {
            let mut m: ToolMeta = catalog::RUN_SHELL.into();
            m.max_output_chars = 200;
            m
        }
        fn parameters_schema(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}, "required": []})
        }
        fn execute(&self, _args: &serde_json::Value, _ctx: &ToolContext) -> ToolResult {
            Ok(ToolResponse::text("x".repeat(1000)))
        }
    }

    let mut with_delegate = ToolRegistry::builder().with_coding_tools().build();
    with_delegate.register(std::sync::Arc::new(BigShellTool));
    let h_parent = ToolHarness::with_registry("trunc_hint_parent", with_delegate);
    let parent_out = h_parent.call_ok("run_shell", json!({}));
    assert!(
        parent_out.output.contains("spawn_agent(mode=\"verify\")"),
        "{}",
        parent_out.output
    );

    let mut without_delegate = ToolRegistry::new();
    without_delegate.register(std::sync::Arc::new(BigShellTool));
    let h_child = ToolHarness::with_registry("trunc_hint_child", without_delegate);
    let child_out = h_child.call_ok("run_shell", json!({}));
    assert!(
        child_out.output.contains("truncated")
            && !child_out.output.contains("spawn_agent(mode=\"verify\")"),
        "{}",
        child_out.output
    );

    let schema = json!({
        "type": "object",
        "properties": {
            "items": { "type": "array", "items": { "type": "integer", "minimum": 1 } }
        },
        "required": ["items"]
    });
    let err = validate_args_detailed(&schema, &json!({"items": [1, 0]})).unwrap_err();
    assert!(err.contains("items[1]") && err.contains("minimum"), "{err}");
}
