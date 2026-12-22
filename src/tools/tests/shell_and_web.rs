use std::fs;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::tools::builtin::web::{acknowledge_browser_help, WebFetchArgs, WebFetchTool};
use crate::tools::testing::ToolHarness;
use crate::tools::ToolError;

#[test]
fn coding_tools_find_grep_read_edit_write_and_shell() {
    let h = ToolHarness::new("coding_all").with_unsandboxed_shell();

    h.call_ok(
        "write_file",
        json!({"path": "src/hello.rs", "content": "pub fn greet() -> &'static str {\n    \"hello\"\n}\n"}),
    );

    let f = h.call_ok("find_files", json!({"pattern": "*.rs"}));
    assert!(f.output.contains("src/hello.rs"));

    let g = h.call_ok("grep_search", json!({"pattern": "greet", "path": "src"}));
    assert!(
        g.output.contains("src/hello.rs\n1:pub fn greet"),
        "{}",
        g.output
    );

    h.call_ok(
        "edit_file",
        json!({"path": "src/hello.rs", "old_text": "\"hello\"", "new_text": "\"hello agent\""}),
    );

    let r = h.call_ok(
        "read_file",
        json!({"path": "src/hello.rs", "start_line": 1, "end_line": 3}),
    );
    assert!(r.output.contains("\"hello agent\""));

    let b = h.call_ok(
        "run_shell",
        json!({"command": if cfg!(windows) {
            "Write-Output 'shell-ok'; [Console]::Error.WriteLine('err'); exit 3"
        } else {
            "echo shell-ok; echo err >&2; exit 3"
        }}),
    );
    assert!(
        b.output.contains("exit_code: 3")
            && b.output.contains("shell-ok")
            && b.output.contains("err"),
        "{}",
        b.output
    );
    h.assert_changed(&["src/hello.rs"]);
}

#[test]
fn shell_timeout_returns_partial_output_and_kills_tree() {
    let h = ToolHarness::new("timeout").with_unsandboxed_shell();
    let t = Instant::now();
    let out = h.call_err(
        "run_shell",
        json!({
            "command": if cfg!(windows) { "Write-Output started; Start-Sleep -Seconds 30" } else { "echo started; sleep 30" },
            "timeout_secs": 1
        }),
    );
    assert!(t.elapsed() < Duration::from_secs(10));
    assert!(
        out.output.contains("timed out") && out.output.contains("started"),
        "{}",
        out.output
    );
}

#[test]
fn shell_is_cancellable() {
    let h = ToolHarness::new("cancelshell").with_unsandboxed_shell();
    let cancel = h.ctx.cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel();
    });
    let t = Instant::now();
    let out = h.call_err(
        "run_shell",
        json!({"command": if cfg!(windows) { "Start-Sleep -Seconds 30" } else { "sleep 30" }}),
    );
    assert!(t.elapsed() < Duration::from_secs(10));
    assert!(out.output.contains("cancelled"), "{}", out.output);
}

#[test]
fn background_process_lifecycle() {
    let h = ToolHarness::new("bg").with_unsandboxed_shell();
    let go_path = h.path("go");
    let win_cmd = format!(
        "[Console]::Out.WriteLine('first'); [Console]::Out.Flush(); while (-not [System.IO.File]::Exists('{}')) {{ [System.Threading.Thread]::Sleep(50) }}; [Console]::Out.WriteLine('second'); [Console]::Out.Flush(); [System.Threading.Thread]::Sleep(60000)",
        go_path.display().to_string().replace('\'', "''")
    );
    h.call_ok(
        "start_process",
        json!({"command": if cfg!(windows) {
            win_cmd.as_str()
        } else {
            "echo first; while [ ! -f go ]; do sleep 0.05; done; echo second; sleep 30"
        }}),
    );
    let o1 = h.call_ok(
        "process_output",
        json!({"id": 1, "wait_secs": if cfg!(windows) { 30 } else { 5 }}),
    );
    let o1_stdout = o1.output.split("[stdout]").nth(1).unwrap_or_default();
    assert!(
        o1_stdout.contains("first")
            && !o1_stdout.contains("second")
            && o1.output.contains("(running)"),
        "{}",
        o1.output
    );
    fs::write(&go_path, "1").unwrap();
    let o2 = h.call_ok(
        "process_output",
        json!({"id": 1, "wait_secs": if cfg!(windows) { 15 } else { 5 }}),
    );
    let o2_stdout = o2.output.split("[stdout]").nth(1).unwrap_or_default();
    assert!(
        o2_stdout.contains("second") && !o2_stdout.contains("first"),
        "{}",
        o2.output
    );
    h.call_ok("stop_process", json!({"id": 1}));
    assert!(h.ctx.background.list()[0].contains("exited"));
    let bad = h.call_err("process_output", json!({"id": 99}));
    assert!(bad.output.contains("unknown background"), "{}", bad.output);
}

#[test]
fn web_tools_progressive_browser_control_schema_and_ssrf_checks() {
    let h = ToolHarness::new("webtools");
    assert!(!h.registry.contains("web_search"));
    for name in ["web_fetch", "browser_fetch", "browser_control"] {
        assert!(h.registry.contains(name), "missing tool {name}");
    }

    let initial = h
        .registry
        .list_initial_schemas_with_overrides(&Default::default())
        .into_iter()
        .find(|t| t["name"] == "browser_control")
        .unwrap();
    assert!(crate::schema::is_valid(&initial["parameters"], &json!({"action": "help"})).unwrap());
    assert!(!crate::schema::is_valid(
        &initial["parameters"],
        &json!({"action": "open", "url": "https://example.com/"})
    )
    .unwrap());

    let full = h
        .registry
        .list_schemas_with_overrides(&Default::default())
        .into_iter()
        .find(|t| t["name"] == "browser_control")
        .unwrap();
    assert_eq!(full["parameters"], crate::browser_control::schema());

    // Without a browser runtime attached, browser_fetch fails cleanly; browser_control help works.
    let missing = h.call_err("browser_fetch", json!({"url": "https://example.com/"}));
    assert!(missing.output.contains("unavailable"), "{}", missing.output);

    let help = h.call_ok("browser_control", json!({"action": "help"}));
    assert!(
        help.output.contains("\"action\": \"open\""),
        "{}",
        help.output
    );
    let (_, schema) = help
        .output
        .split_once(
            "Full browser_control argument schema (replaces the initial help-only schema):\n",
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(schema).unwrap(),
        crate::browser_control::schema()
    );

    // Before help is acknowledged via step completion, browser actions are blocked.
    let blocked = h.call_err(
        "browser_control",
        json!({"action": "open", "url": "https://example.com/"}),
    );
    assert!(
        blocked.output.contains("not executed"),
        "{}",
        blocked.output
    );

    acknowledge_browser_help(&h.ctx);
    let missing_ctrl = h.call_err(
        "browser_control",
        json!({"action": "open", "url": "https://example.com/"}),
    );
    assert!(
        missing_ctrl.output.contains("unavailable"),
        "{}",
        missing_ctrl.output
    );

    // Schema validation rejects unknown keys with actionable diagnostics.
    let bad_args = h.call_err(
        "web_fetch",
        json!({"url": "https://example.com/", "extra": 1}),
    );
    assert!(
        bad_args.output.contains("extra") && bad_args.output.contains("schema"),
        "{}",
        bad_args.output
    );

    // When BrowserRuntime reports help_acknowledged() == true (continuing session),
    // browser_control unlocks full schema and execution without requiring help again.
    struct UnlockedRuntime;
    impl crate::tools::BrowserRuntime for UnlockedRuntime {
        fn control(
            &self,
            args: &Value,
            _cancel: &crate::agent::CancelToken,
        ) -> Result<crate::tools::ToolResponse, crate::tools::ToolError> {
            Ok(crate::tools::ToolResponse::text(format!(
                "ran {}",
                args["action"]
            )))
        }
        fn help_acknowledged(&self) -> bool {
            true
        }
    }
    let tool = crate::tools::builtin::web::BrowserControlTool::new(Some(std::sync::Arc::new(
        UnlockedRuntime,
    )));
    use crate::tools::Tool as _;
    assert_eq!(
        tool.initial_parameters_schema(),
        crate::browser_control::schema()
    );
    let fresh_ctx = crate::tools::ToolContext::new(h.ctx.workspace_root.clone());
    let resp = tool
        .execute(&json!({"action": "tabs"}), &fresh_ctx)
        .expect("continuing session should not require help again");
    assert!(resp.text.contains("tabs"), "{}", resp.text);

    // SSRF guard blocks loopback endpoints and classifies policy denial as ToolError::PermissionDenied.
    let ssrf = h.call_err(
        "web_fetch",
        json!({"url": "http://127.0.0.1:9222/json/list"}),
    );
    assert!(
        ssrf.output.contains("Private/local")
            || ssrf.output.contains("private/local")
            || ssrf.output.contains("permission denied"),
        "{}",
        ssrf.output
    );
    let typed_err = h
        .run_typed(
            &WebFetchTool,
            WebFetchArgs {
                url: "http://127.0.0.1:9222/json/list".into(),
                format: None,
                max_chars: None,
            },
        )
        .unwrap_err();
    assert!(
        matches!(typed_err, ToolError::PermissionDenied(_)),
        "expected PermissionDenied, got {typed_err:?}"
    );
}
