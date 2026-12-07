use std::fs;

use serde_json::{json, Value};

use crate::agent::sandbox::ExecutionPolicy;
use crate::tools::testing::{tool_call, ToolHarness};

#[test]
fn atomic_file_tools_report_success_and_changes() {
    let h = ToolHarness::new("atomic_fs");
    let created = h.call_ok(
        "write_file",
        json!({"path": "nested/result.txt", "content": "original"}),
    );
    assert!(created.output.contains("Wrote"));
    assert_eq!(h.read("nested/result.txt"), "original");
    h.assert_changed(&["nested/result.txt"]);

    let edited = h.call_ok(
        "edit_file",
        json!({"path": "nested/result.txt", "old_text": "original", "new_text": "updated"}),
    );
    assert!(edited.output.contains("1 replacement"));
    assert_eq!(h.read("nested/result.txt"), "updated");
    h.assert_changed(&["nested/result.txt"]);
    assert_eq!(fs::read_dir(h.path("nested")).unwrap().count(), 1);
}

#[test]
fn grep_search_regex_smart_case_modes_and_fallback() {
    let h = ToolHarness::new("grep_regex");
    h.write(
        "src/a.rs",
        "fn alpha() {}\nlet x = 1;\nfn Beta() {}\nfoo(bar)\n",
    );
    h.write("src/b.txt", "fn gamma\r\nnothing\r\n");

    let grep = |args: Value| h.call_ok("grep_search", args).output;

    let out = grep(json!({"pattern": r"^fn \w+$|^fn \w+\(\)"}));
    assert!(out.contains("Found 3 match(es) in 2 file(s):"), "{out}");
    assert!(
        out.contains("src/a.rs\n1:fn alpha() {}\n3:fn Beta() {}"),
        "{out}"
    );
    assert!(out.contains("src/b.txt\n1:fn gamma"), "{out}");

    assert!(grep(json!({"pattern": "beta"})).contains("3:fn Beta"));
    assert!(grep(json!({"pattern": "BETA"})).starts_with("No matches"));
    assert!(grep(json!({"pattern": "(?-i)beta"})).starts_with("No matches"));
    assert!(grep(json!({"pattern": r"\w+eta"})).contains("3:fn Beta"));

    let out = grep(json!({"pattern": "foo(bar", "glob": "*.rs"}));
    assert!(out.starts_with("[invalid regex"), "{out}");
    assert!(grep(json!({"pattern": "foo(bar)", "fixed_strings": true})).contains("4:foo(bar)"));

    let out = grep(json!({"pattern": "alpha|Beta", "path": "src/a.rs", "context": 1}));
    assert!(
        out.contains("src/a.rs\n1:fn alpha() {}\n2-let x = 1;\n3:fn Beta() {}\n4-foo(bar)"),
        "{out}"
    );

    let out = grep(json!({"pattern": "fn", "output_mode": "files_with_matches"}));
    assert!(
        out.contains("Found 2 file(s):\nsrc/a.rs\nsrc/b.txt"),
        "{out}"
    );
    let out = grep(json!({"pattern": "fn", "output_mode": "count"}));
    assert!(out.contains("src/a.rs:2\nsrc/b.txt:1"), "{out}");
    let out = grep(json!({"pattern": "fn", "head_limit": 1}));
    assert!(
        out.contains("Found 1 match(es)") && out.contains("[stopped at head_limit=1"),
        "{out}"
    );

    let bad = h.call_err(
        "grep_search",
        json!({"pattern": "x", "output_mode": "nope"}),
    );
    assert!(bad.output.contains("output_mode"), "{}", bad.output);

    // Dead alias "files" is rejected cleanly by schema validation, and unknown typo fields fail fast.
    let old_alias = h.call_err(
        "grep_search",
        json!({"pattern": "x", "output_mode": "files"}),
    );
    assert!(
        old_alias.output.contains("output_mode"),
        "{}",
        old_alias.output
    );
    let typo = h.call_err(
        "grep_search",
        json!({"pattern": "x", "case_insensitive": true}),
    );
    assert!(
        typo.output.contains("unknown field 'case_insensitive'"),
        "{}",
        typo.output
    );
}

#[cfg(feature = "tree-sitter")]
#[test]
fn ast_tools_outline_find_symbol_and_find_references() {
    let h = ToolHarness::new("ast_tools");
    h.write(
        "src/lib.rs",
        "/// Primary grep engine\npub struct Grep;\n\nimpl Grep {\n    /// Run grep with a multi-line signature\n    pub fn execute(\n        &self,\n        limit: usize,\n    ) -> u8 {\n        1\n    }\n}\n\nfn execute_all() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn it_runs() {\n        let g = super::Grep;\n        let _ = g.execute(1);\n    }\n}\n",
    );
    h.write(
        "src/caller.rs",
        "use crate::Grep;\n\nstruct Other;\nimpl Other {\n    fn execute(&self) {}\n}\n\n/// Calls Grep::execute\nfn run_caller(g: &Grep) -> u8 {\n    // g.execute(0) in comment must be ignored\n    let _s = \"execute(9) in string must be ignored\";\n    g.execute(42)\n}\n\nfn run_other() {\n    Other::execute(&Other);\n}\n",
    );
    h.write(
        "src/app.ts",
        "/** Render item */\nexport function render(g: { execute(n: number): number }) {\n  return g.execute(7);\n}\n",
    );
    h.write("src/notes.txt", "execute\n");

    let run = |tool: &str, args: Value| h.call_ok(tool, args).output;

    let out = run("code_outline", json!({"path": "src/lib.rs"}));
    assert!(
        out.starts_with("src/lib.rs (rust, 23 lines, 6 definitions)"),
        "{out}"
    );
    assert!(
        out.contains("2  pub struct Grep;  // Primary grep engine\n4-12  impl Grep\n  6-11  pub fn execute(&self, limit: usize) -> u8  // Run grep with a multi-line signature"),
        "{out}"
    );

    let out = run("code_outline", json!({"path": "src"}));
    assert!(
        out.contains("src/lib.rs (23 lines)\n2  pub struct Grep;  // Primary grep engine\n4-12  impl Grep  (+1)"),
        "{out}"
    );
    assert!(
        out.contains("export function render(g: { execute(n: number): number })  // Render item"),
        "{out}"
    );
    assert!(!out.contains("notes.txt"), "{out}");

    let out = run("find_symbol", json!({"name": "Grep::execute"}));
    assert!(out.contains("Found 1 definition(s)"), "{out}");
    assert!(
        out.contains("src/lib.rs:6-11  Grep/execute  pub fn execute(&self, limit: usize) -> u8  // Run grep with a multi-line signature"),
        "{out}"
    );
    let out = run("find_symbol", json!({"name": "EXEC"}));
    assert!(
        out.starts_with("[no exact match") && out.contains("Found 3 definition(s)"),
        "{out}"
    );
    let out = run(
        "find_symbol",
        json!({"name": "Grep/execute", "include_body": true}),
    );
    assert!(
        out.contains("   6 |     pub fn execute(\n   7 |         &self,\n   8 |         limit: usize,\n   9 |     ) -> u8 {"),
        "{out}"
    );
    assert!(run("find_symbol", json!({"name": "missing"})).starts_with("No definitions"));

    let out = run("find_references", json!({"name": "Grep::execute"}));
    assert!(
        out.contains("Found 2 reference(s) to 'Grep::execute' in 2 file(s):"),
        "{out}"
    );
    assert!(
        out.contains("src/app.ts\n  3 [export function render(g: { execute(n: number): number })]  return g.execute(7);"),
        "{out}"
    );
    assert!(
        out.contains("src/caller.rs\n  12 [fn run_caller(g: &Grep) -> u8]  g.execute(42)"),
        "{out}"
    );
    assert!(
        !out.contains("Other::execute")
            && !out.contains("in comment")
            && !out.contains("in string")
            && !out.contains("it_runs")
            && !out.contains("src/lib.rs"),
        "{out}"
    );

    let out = run(
        "find_references",
        json!({"name": "execute", "path": "src/lib.rs", "include_tests": true}),
    );
    assert!(out.contains("21 [mod tests::fn it_runs()]"), "{out}");

    let bad = h.call_err("code_outline", json!({"path": "src/notes.txt"}));
    assert!(
        bad.output.contains("unsupported language"),
        "{}",
        bad.output
    );
}

#[test]
fn workspace_walk_honors_gitignore_and_keeps_dotfiles() {
    let h = ToolHarness::new("gitignore_walk");
    h.write(".gitignore", "gen/\n*.log\nbuild/\n");
    h.write("src/.gitignore", "local.rs\n");
    for f in [
        "gen/a.rs",
        "x.log",
        "src/build/b.rs",
        "src/local.rs",
        ".git/config",
    ] {
        h.write(f, "needle\n");
    }
    h.write("src/main.rs", "needle\n");
    h.write(".github/ci.yml", "needle\n");

    let g = h.call_ok(
        "grep_search",
        json!({"pattern": "needle", "output_mode": "files_with_matches"}),
    );
    assert!(
        g.output
            .contains("Found 2 file(s):\n.github/ci.yml\nsrc/main.rs"),
        "{}",
        g.output
    );

    let g = h.call_ok(
        "grep_search",
        json!({"pattern": "needle", "path": "src", "output_mode": "files_with_matches"}),
    );
    assert!(
        g.output.contains("Found 1 file(s):\nsrc/main.rs"),
        "{}",
        g.output
    );

    let f = h.call_ok("find_files", json!({"pattern": "*.rs"}));
    assert!(
        f.output.contains("src/main.rs") && !f.output.contains("gen/"),
        "{}",
        f.output
    );
}

#[test]
fn edit_file_requires_unique_match_and_rejects_unknown_tool() {
    let h = ToolHarness::new("edit_unique");
    h.write("a.txt", "x x");

    let e = h.call_err(
        "edit_file",
        json!({"path": "a.txt", "old_text": "x", "new_text": "y"}),
    );
    assert!(e.output.contains("2 locations"), "{}", e.output);

    h.call_ok(
        "edit_file",
        json!({"path": "a.txt", "old_text": "x", "new_text": "y", "replace_all": true}),
    );
    assert_eq!(h.read("a.txt"), "y y");

    let u = h.call_err("nope", json!({}));
    assert!(u.output.contains("unknown tool"), "{}", u.output);
}

#[test]
fn workspace_escape_is_blocked_lexically_and_via_symlink() {
    let h = ToolHarness::new("escape").with_policy(ExecutionPolicy::strict());
    let outside = crate::tools::testing::TempWorkspace::new("outside");
    fs::write(outside.path().join("secret.txt"), "top secret").unwrap();

    assert!(h.ctx.resolve_workspace_path("../etc/passwd").is_err());
    assert!(h.ctx.resolve_workspace_path("/etc/passwd").is_err());
    assert!(h.ctx.resolve_workspace_path("a/b/new.txt").is_ok());

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), h.path("link")).unwrap();
        let err = h
            .ctx
            .resolve_workspace_path("link/secret.txt")
            .unwrap_err()
            .to_string();
        assert!(err.contains("symlink"), "{err}");
        assert!(h.ctx.resolve_workspace_path("link/new.txt").is_err());
        h.call_err("read_file", json!({"path": "link/secret.txt"}));

        h.ctx
            .execution_policy
            .replace(ExecutionPolicy::default_coding());
        h.call_err(
            "write_file",
            json!({"path": "link/pwn.txt", "content": "x"}),
        );
        assert!(!outside.path().join("pwn.txt").exists());
    }
}

#[test]
fn shared_read_cache_and_changed_files_work_across_parallel_batches() {
    let h = ToolHarness::new("ctx_shared_arc").with_dedup_reads(true);
    h.write("base.txt", "hello world\n");

    let read_calls = vec![
        tool_call("read_file", json!({"path": "base.txt"})),
        tool_call("read_file", json!({"path": "base.txt"})),
    ];
    let (outputs, _) = h.exec_batch(&read_calls);
    assert!(outputs.iter().all(|o| o.ok));

    let cached = h.call_ok("read_file", json!({"path": "base.txt"}));
    assert!(
        cached.output.contains("[unchanged since earlier read"),
        "{}",
        cached.output
    );

    let edit_calls = vec![
        tool_call(
            "write_file",
            json!({"path": "created.txt", "content": "fresh"}),
        ),
        tool_call(
            "edit_file",
            json!({"path": "base.txt", "old_text": "hello", "new_text": "updated"}),
        ),
    ];
    let (edit_outs, _) = h.exec_batch(&edit_calls);
    assert!(edit_outs.iter().all(|o| o.ok));
    h.assert_changed(&["base.txt", "created.txt"]);

    let fresh = h.call_ok("read_file", json!({"path": "base.txt"}));
    assert!(fresh.output.contains("updated world"), "{}", fresh.output);
}
