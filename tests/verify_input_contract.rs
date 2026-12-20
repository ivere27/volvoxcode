use serde_json::{json, Value};
use std::io::Write;
use std::process::{Command, Stdio};
use volvoxcode::{adapter, human_input};

fn run_driver_read_input_cases(provider: &str, cases: &[Value]) -> Option<Vec<Value>> {
    let script = adapter::script_for(provider, "driver.js").unwrap();
    let payload = json!({
        "provider": provider,
        "driver": script.as_ref(),
        "cases": cases,
    });

    let harness = r#"
const fs = require('fs');
const input = JSON.parse(fs.readFileSync(0, 'utf8'));

global.Node = { TEXT_NODE: 3, ELEMENT_NODE: 1 };
global.location = { origin: 'https://example.test', pathname: '/app', search: '', hostname: 'example.test' };
global.window = { innerWidth: 1280, innerHeight: 720 };
global.getComputedStyle = () => ({ display: 'block', visibility: 'visible', opacity: '1' });

function makeParagraph(text) {
  return {
    tagName: 'P',
    nodeName: 'P',
    nodeType: 1,
    textContent: text,
    childNodes: [{ nodeType: 3, nodeValue: text }],
    querySelector: () => null,
  };
}

function makeEditor(spec) {
  if (spec.missing) return null;
  if (spec.textarea) {
    return {
      tagName: 'TEXTAREA',
      value: spec.actual,
      isConnected: true,
      getClientRects: () => [{ width: 100, height: 24 }],
      closest: () => null,
      checkVisibility: () => true,
      children: [],
      querySelectorAll: () => [],
    };
  }
  const paragraphs = Array.isArray(spec.paragraphs) ? spec.paragraphs.map(makeParagraph) : [];
  return {
    tagName: 'DIV',
    innerText: spec.actual,
    textContent: spec.actual,
    isConnected: true,
    getClientRects: () => [{ width: 100, height: 24 }],
    closest: () => null,
    checkVisibility: () => true,
    children: paragraphs,
    querySelectorAll: sel => (sel === 'p' ? paragraphs : []),
  };
}

let currentEditor = null;
let queryCount = 0;
global.document = {
  readyState: 'complete',
  title: '',
  querySelectorAll: () => {
    queryCount += 1;
    return currentEditor ? [currentEditor] : [];
  },
  querySelector: () => {
    queryCount += 1;
    return currentEditor;
  },
};

const driver = eval('(' + input.driver + ')');
const results = input.cases.map(c => {
  currentEditor = makeEditor(c);
  queryCount = 0;
  const snapshot = driver({ op: 'read_input' });
  return { snapshot, query_count: queryCount };
});
process.stdout.write(JSON.stringify(results));
"#;

    let mut child = match Command::new("node")
        .arg("-e")
        .arg(harness)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => panic!("failed to launch node for driver.js contract test: {err}"),
    };

    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{provider} driver harness failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    Some(parsed)
}

#[test]
fn all_three_provider_drivers_implement_read_input_consistently_with_rust_verifier() {
    let cases = vec![
        json!({"name": "paragraphs_crlf_nbsp_zwsp", "expected": "Line 1\r\nLine 2\rLine 3", "actual": "ignored", "paragraphs": ["Line\u{00A0}1\u{200B}", "Line 2", "Line 3"], "expect_ok": true}),
        json!({"name": "markdown_normalized", "expected": "Check **bold**, _em_, `code_x` -- don't...\n- item 1\n> quote", "actual": "Check bold, em, code_x — don’t…\nitem 1\nquote", "expect_ok": true}),
        json!({"name": "symbol_only_match", "expected": "  ???\r\n---  ", "actual": "???\u{00A0}\n---", "expect_ok": true}),
        json!({"name": "empty_actual", "expected": "Hello world", "actual": "", "expect_ok": false}),
        json!({"name": "missing_editor", "expected": "Hello world", "actual": "", "missing": true, "expect_ok": false}),
        json!({"name": "same_len_substitution", "expected": "abc", "actual": "CCC", "expect_ok": false}),
        json!({"name": "symbol_only_empty", "expected": "???", "actual": "", "expect_ok": false}),
        json!({"name": "newline_loss_rejected", "expected": "foo\nbar", "actual": "foobar", "expect_ok": false}),
        json!({"name": "operator_loss_rejected", "expected": "return -1", "actual": "return 1", "expect_ok": false}),
        json!({"name": "punct_caret_scramble_rejected", "expected": "[USER_MESSAGE]\nretry", "actual": "[USER_MESSAGEretry]", "expect_ok": false}),
        json!({"name": "fenced_code_block_converted", "expected": "Example:\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\"}}]}\n```\n- read_file(path: str) — Read", "actual": "Example:\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\"}}]}\nread_file(path: str) -- Read", "expect_ok": true}),
        json!({"name": "nested_fence_and_inline_backticks", "expected": "Use `read_file`:\n````markdown\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a.rs\"}}]}\n```\n````\nInspect `src/lib.rs`.", "actual": "Use read_file:\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a.rs\"}}]}\n```\nInspect src/lib.rs.", "expect_ok": true}),
    ];

    let mut per_provider: Vec<(&str, Vec<Value>)> = Vec::new();
    for provider in ["gemini-web", "chatgpt-web", "claude-web"] {
        let Some(entries) = run_driver_read_input_cases(provider, &cases) else {
            eprintln!("skipping JS driver read_input test: `node` not available in PATH");
            return;
        };
        assert_eq!(entries.len(), cases.len(), "{provider}");

        let mut snapshots = Vec::with_capacity(entries.len());
        for (case, entry) in cases.iter().zip(&entries) {
            let name = case["name"].as_str().unwrap();
            let expected = case["expected"].as_str().unwrap();
            let expect_ok = case["expect_ok"].as_bool().unwrap();
            let snap = &entry["snapshot"];
            // Each `read_input` must look up the editor DOM element only once.
            assert_eq!(
                entry["query_count"],
                json!(1),
                "{provider} case={name}: expected single editor DOM query"
            );
            let actual = snap["text"].as_str().unwrap();
            let editor_found = snap["editor_found"].as_bool().unwrap();
            let result = human_input::verify_inserted_prompt(expected, actual, editor_found);
            assert_eq!(
                result.is_ok(),
                expect_ok,
                "{provider} case={name}: snapshot={snap} result={result:?}"
            );
            snapshots.push(snap.clone());
        }

        // Verify diagnostic details from real driver snapshot on mismatch & missing editor.
        let missing_err = human_input::verify_inserted_prompt(
            "Hello world",
            snapshots[4]["text"].as_str().unwrap(),
            snapshots[4]["editor_found"].as_bool().unwrap(),
        )
        .unwrap_err();
        assert!(
            missing_err.contains("editor_found=false"),
            "{provider}: {missing_err}"
        );

        let sub_err = human_input::verify_inserted_prompt(
            "abc",
            snapshots[5]["text"].as_str().unwrap(),
            snapshots[5]["editor_found"].as_bool().unwrap(),
        )
        .unwrap_err();
        assert!(
            sub_err.contains("diff at index 0 [normalized]"),
            "{provider}: {sub_err}"
        );
        assert!(sub_err.contains("U+0061(97)"), "{provider}: {sub_err}");
        assert!(sub_err.contains("U+0043(67)"), "{provider}: {sub_err}");

        per_provider.push((provider, snapshots));
    }

    // All three providers return identical read_input snapshots for identical DOMs.
    assert_eq!(
        per_provider[0].1, per_provider[1].1,
        "gemini-web vs chatgpt-web"
    );
    assert_eq!(
        per_provider[0].1, per_provider[2].1,
        "gemini-web vs claude-web"
    );

    // ChatGPT textarea editor path.
    let textarea_cases = vec![
        json!({"actual": "Line 1\nLine 2", "textarea": true}),
        json!({"actual": "CCC", "textarea": true}),
    ];
    let textarea_entries = run_driver_read_input_cases("chatgpt-web", &textarea_cases).unwrap();
    assert_eq!(textarea_entries[0]["query_count"], json!(1));
    assert_eq!(textarea_entries[0]["snapshot"]["editor_found"], json!(true));
    assert!(human_input::verify_inserted_prompt(
        "Line 1\r\nLine 2",
        textarea_entries[0]["snapshot"]["text"].as_str().unwrap(),
        true
    )
    .is_ok());
    assert!(human_input::verify_inserted_prompt(
        "abc",
        textarea_entries[1]["snapshot"]["text"].as_str().unwrap(),
        true
    )
    .is_err());
}
