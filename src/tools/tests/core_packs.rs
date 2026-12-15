use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use serde_json::json;

use crate::agent::sandbox::ExecutionPolicy;
use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
use crate::core::interaction_gate::InteractionGate;
use crate::rpc::pb;
use crate::store::Store;
use crate::tools::builtin::{
    assemble_for_policy, AskUserTool, BuiltinRuntime, CancelTriggerTool, CreateTriggerTool,
    ListNotesTool, ListTriggersTool, SaveNoteTool, SearchKnowledgeTool, SpawnAgentTool,
    SubagentOutcome,
};
use crate::tools::testing::{
    assert_registry_contracts, tool_call, MockSubagentRunner, TempWorkspace, ToolHarness,
};
use crate::tools::{ToolPack, ToolRegistry};

fn temp_store(tag: &str) -> (TempWorkspace, Store) {
    let dir = TempWorkspace::new(tag);
    let store = Store::open(dir.path()).expect("open temp store");
    (dir, store)
}

#[test]
fn knowledge_pack_save_list_search_and_workspace_isolation() {
    let (_dir, store) = temp_store("knowledge_pack");
    let ws_a = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "ws-a".into(),
            kind: pb::WorkspaceKind::Notebook as i32,
            ..Default::default()
        })
        .unwrap()
        .id;

    let mut reg = ToolRegistry::new();
    reg.register_typed(SaveNoteTool::new(store.clone(), &ws_a));
    reg.register_typed(ListNotesTool::new(store.clone(), &ws_a));
    reg.register_typed(SearchKnowledgeTool::new(store.clone(), &ws_a));
    assert_registry_contracts(&reg);

    let h = ToolHarness::with_registry("knowledge_ws", reg);
    assert!(h
        .call_ok("list_notes", json!({}))
        .output
        .contains("No notes saved"));

    let saved = h.call_ok(
        "save_note",
        json!({
            "slug": "arch-decisions",
            "title": "Architecture Decisions",
            "content": "We adopted typed schemars tool contracts for VolvoxCode.",
            "tags": ["architecture", "tools"]
        }),
    );
    assert!(saved.output.contains("arch-decisions"), "{}", saved.output);

    let listed = h.call_ok("list_notes", json!({}));
    assert!(
        listed.output.contains("arch-decisions"),
        "{}",
        listed.output
    );

    let found = h.call_ok("search_knowledge", json!({"query": "schemars"}));
    assert!(
        found.output.contains("typed schemars tool contracts"),
        "{}",
        found.output
    );

    // Boundary validation: empty/whitespace query fails; limit 0 or huge limit clamps cleanly.
    let blank_q = h.call_err("search_knowledge", json!({"query": "   "}));
    assert!(blank_q.output.contains("query"), "{}", blank_q.output);
    let clamped_low = h.call_ok("search_knowledge", json!({"query": "schemars", "limit": 0}));
    assert!(clamped_low.output.contains("schemars"));
    let clamped_high = h.call_ok(
        "search_knowledge",
        json!({"query": "schemars", "limit": 999}),
    );
    assert!(clamped_high.output.contains("schemars"));

    // Cross-workspace knowledge queries must be denied.
    let denied = h.call_err(
        "search_knowledge",
        json!({"query": "secret", "source": "ws:other_ws:notes"}),
    );
    assert!(denied.output.contains("denied"), "{}", denied.output);
}

#[test]
fn schedule_pack_create_list_cancel_and_workspace_isolation() {
    let (_dir, store) = temp_store("schedule_pack");
    let ws1 = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "ws-1".into(),
            kind: pb::WorkspaceKind::Personal as i32,
            ..Default::default()
        })
        .unwrap();
    let ws2 = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "ws-2".into(),
            kind: pb::WorkspaceKind::Personal as i32,
            ..Default::default()
        })
        .unwrap();

    let ses1 = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: ws1.id.clone(),
                title: Some("sched-ses".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();

    let mut reg = ToolRegistry::new();
    reg.register_typed(CreateTriggerTool::new(store.clone(), &ws1.id, &ses1.id));
    reg.register_typed(ListTriggersTool::new(store.clone(), &ws1.id));
    reg.register_typed(CancelTriggerTool::new(store.clone(), &ws1.id));
    assert_registry_contracts(&reg);

    let h = ToolHarness::with_registry("schedule_ws", reg);
    assert!(h
        .call_ok("list_triggers", json!({}))
        .output
        .contains("No triggers configured"));

    // Must provide either cron_expr or webhook_slug (mutually exclusive, non-whitespace).
    let bad = h.call_err(
        "create_trigger",
        json!({"name": "bad", "prompt_template": "hi"}),
    );
    assert!(bad.output.contains("cron_expr"), "{}", bad.output);
    let blank_cron = h.call_err(
        "create_trigger",
        json!({"name": "bad", "cron_expr": "   ", "prompt_template": "hi"}),
    );
    assert!(
        blank_cron.output.contains("cron_expr"),
        "{}",
        blank_cron.output
    );
    let both = h.call_err(
        "create_trigger",
        json!({
            "name": "both",
            "cron_expr": "0 9 * * *",
            "webhook_slug": "hook",
            "prompt_template": "hi"
        }),
    );
    assert!(both.output.contains("not both"), "{}", both.output);

    // Create a cron trigger and a webhook trigger (with secret ref now declared in schema!).
    let c1 = h.call_ok(
        "create_trigger",
        json!({
            "name": "Morning Brief",
            "cron_expr": "0 9 * * 1-5",
            "prompt_template": "Summarize inbox",
            "reuse_current_session": true
        }),
    );
    assert!(c1.output.contains("Morning Brief"), "{}", c1.output);

    let c2 = h.call_ok(
        "create_trigger",
        json!({
            "name": "CI Hook",
            "webhook_slug": "ci-events",
            "webhook_secret_ref": "ci_webhook_token",
            "prompt_template": "Analyze CI failure"
        }),
    );
    assert!(c2.output.contains("CI Hook"), "{}", c2.output);

    let list = h.call_ok("list_triggers", json!({}));
    assert!(
        list.output.contains("Morning Brief") && list.output.contains("CI Hook"),
        "{}",
        list.output
    );

    // Create a trigger in ws2 and verify ws1 cannot delete it.
    let foreign = store
        .upsert_trigger(pb::UpsertTriggerRequest {
            id: None,
            workspace_id: ws2.id.clone(),
            target_session_id: None,
            name: "Foreign".into(),
            enabled: true,
            prompt_template: "nope".into(),
            schedule: Some(pb::upsert_trigger_request::Schedule::CronExpr(
                "0 0 * * *".into(),
            )),
            webhook_secret_ref: None,
            notify_binding_ids: Vec::new(),
        })
        .unwrap();
    let denied = h.call_err("cancel_trigger", json!({"trigger_id": foreign.id}));
    assert!(denied.output.contains("denied"), "{}", denied.output);

    // Delete own trigger succeeds.
    let own_triggers = store.list_triggers(Some(&ws1.id)).unwrap();
    assert_eq!(own_triggers.len(), 2);
    let del = h.call_ok("cancel_trigger", json!({"trigger_id": own_triggers[0].id}));
    assert!(del.output.contains("Deleted trigger"), "{}", del.output);
    assert_eq!(store.list_triggers(Some(&ws1.id)).unwrap().len(), 1);
}

#[test]
fn spawn_agent_runs_read_only_in_parallel_serializes_writers_and_invalidates_parent_cache() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&active);
    let p = Arc::clone(&peak);

    let runner = Arc::new(MockSubagentRunner::new(move |req, _cancel| {
        let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
        p.fetch_max(cur, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(120));
        a.fetch_sub(1, Ordering::SeqCst);
        let files_changed = if req.mode.is_read_only() {
            Vec::new()
        } else {
            vec!["notes.txt".to_owned()]
        };
        Ok(SubagentOutcome {
            summary: format!(
                "[{}] mode={} steps={} ro={} cid={:?}",
                req.label,
                req.mode.as_str(),
                req.max_steps,
                req.mode.is_read_only(),
                req.parent_call_id
            ),
            files_changed,
            trace: None,
        })
    }));

    let reg = ToolRegistry::builder()
        .with_coding_tools()
        .with_subagent(runner)
        .build();
    let h = ToolHarness::with_registry("delegate_test", reg).with_dedup_reads(true);
    h.write("notes.txt", "before\n");

    // Populate parent read cache for notes.txt.
    let r1 = h.call_ok("read_file", json!({"path": "notes.txt"}));
    assert!(r1.output.contains("before"));

    // Explore & Review calls execute in parallel.
    let (outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"mode": "explore", "label": "Worker A", "task": "Inspect A"}),
        ),
        tool_call(
            "spawn_agent",
            json!({"mode": "review", "label": "Worker B", "task": "Review B"}),
        ),
    ]);
    assert!(outs.iter().all(|o| o.ok));
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "explore/review subagents must execute concurrently"
    );
    assert!(
        outs[0].output.contains("[Worker A]") && outs[0].output.contains("steps=24"),
        "{}",
        outs[0].output
    );
    assert!(
        outs[1].output.contains("[Worker B]") && outs[1].output.contains("mode=review"),
        "{}",
        outs[1].output
    );

    // Unscoped edit calls execute sequentially (peak stays 1) and invalidate parent read_cache.
    peak.store(0, Ordering::SeqCst);
    h.write("notes.txt", "after\n");
    let (w_outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "Writer 1", "task": "Edit 1"}),
        ),
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "Writer 2", "task": "Edit 2"}),
        ),
    ]);
    assert!(w_outs.iter().all(|o| o.ok));
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "unscoped edit subagents must run sequentially"
    );
    h.assert_changed(&["notes.txt"]);

    // Parent read cache for notes.txt was invalidated when the subagent reported notes.txt changed.
    let r2 = h.call_ok("read_file", json!({"path": "notes.txt"}));
    assert!(
        r2.output.contains("after") && !r2.output.contains("unchanged since earlier read"),
        "{}",
        r2.output
    );

    // Label clipping (>60 chars) succeeds; empty/whitespace label or task fails closed.
    let long_label = "L".repeat(80);
    let truncated = h.call_ok(
        "spawn_agent",
        json!({
            "mode": "explore",
            "label": long_label,
            "task": "Work"
        }),
    );
    let expected_trunc = format!("[{}]", "L".repeat(60));
    assert!(
        truncated.output.contains(&expected_trunc),
        "{}",
        truncated.output
    );
    assert!(
        !h.call_err(
            "spawn_agent",
            json!({"mode": "explore", "label": "   ", "task": "Work"})
        )
        .ok
    );
    assert!(
        !h.call_err(
            "spawn_agent",
            json!({"mode": "explore", "label": "Title", "task": "   "})
        )
        .ok
    );

    // Legacy fields are rejected via deny_unknown_fields.
    for legacy in [
        json!({"mode": "explore", "label": "A", "task": "T", "read_only": true}),
        json!({"mode": "explore", "label": "A", "task": "T", "account_id": "other"}),
        json!({"mode": "explore", "label": "A", "task": "T", "model": "gpt-5"}),
        json!({"mode": "explore", "label": "A", "task": "T", "thinking": "high"}),
        json!({"mode": "explore", "label": "A", "task": "T", "max_steps": 4}),
    ] {
        let err = h.call_err("spawn_agent", legacy);
        assert!(!err.ok, "legacy field should be rejected: {}", err.output);
    }

    // Without a runner, spawn_agent blocks recursive spawning cleanly.
    let no_runner = ToolHarness::for_typed_tool("delegate_no_runner", SpawnAgentTool::new(None));
    let blocked = no_runner.call_err(
        "spawn_agent",
        json!({"mode": "explore", "label": "Recurse", "task": "recurse"}),
    );
    assert!(
        blocked.output.contains("unavailable") || blocked.output.contains("recursively"),
        "{}",
        blocked.output
    );
}

#[test]
fn spawn_agent_modes_scoped_parallel_edit_and_fail_closed_validation() {
    use crate::tools::SubagentMode;

    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let a = Arc::clone(&active);
    let p = Arc::clone(&peak);

    let runner = Arc::new(MockSubagentRunner::new(move |req, _cancel| {
        let cur = a.fetch_add(1, Ordering::SeqCst) + 1;
        p.fetch_max(cur, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        a.fetch_sub(1, Ordering::SeqCst);
        Ok(SubagentOutcome {
            summary: format!(
                "mode={} ro={} steps={} scope={:?}",
                req.mode.as_str(),
                req.mode.is_read_only(),
                req.max_steps,
                req.scope
            ),
            files_changed: Vec::new(),
            trace: None,
        })
    }));

    let reg = ToolRegistry::builder()
        .with_coding_tools()
        .with_subagent(runner)
        .build();
    assert_registry_contracts(&reg);

    // Verify normalized JSON Schema exposes all 4 modes and ZERO provider/model/step fields.
    let spawn_schema = reg
        .list_schemas()
        .into_iter()
        .find(|s| s["name"] == "spawn_agent")
        .expect("spawn_agent schema");
    let props = spawn_schema["parameters"]["properties"]
        .as_object()
        .expect("properties object");
    assert_eq!(props["mode"]["type"], json!("string"));
    assert_eq!(
        props["mode"]["enum"],
        json!(["explore", "review", "verify", "edit"])
    );
    for forbidden in ["read_only", "account_id", "model", "thinking", "max_steps"] {
        assert!(
            !props.contains_key(forbidden),
            "forbidden field '{forbidden}' leaked into schema"
        );
    }

    let h = ToolHarness::with_registry("delegate_modes_test", reg);

    // 1. Disjoint `scope` edit subagents run in parallel (default max_steps=32).
    let (disjoint_outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "FE", "task": "Update frontend", "scope": ["frontend/"]}),
        ),
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "BE", "task": "Update backend", "scope": ["backend/"]}),
        ),
    ]);
    assert!(disjoint_outs.iter().all(|o| o.ok));
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "disjoint scoped edit subagents must execute concurrently"
    );
    assert!(disjoint_outs[0]
        .output
        .contains("mode=edit ro=false steps=40"));

    // 2. Overlapping `scope` edit subagents (`a/` vs `a/sub/`) run sequentially.
    peak.store(0, Ordering::SeqCst);
    let (overlap_outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "Parent", "task": "Edit a", "scope": ["a/"]}),
        ),
        tool_call(
            "spawn_agent",
            json!({"mode": "edit", "label": "Child", "task": "Edit a/sub", "scope": ["a/sub/"]}),
        ),
    ]);
    assert!(overlap_outs.iter().all(|o| o.ok));
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "overlapping scoped edit subagents must run sequentially"
    );

    // 2b. Symlink alias pointing to the same directory (`fe_link` -> `frontend`) must also
    //     run sequentially rather than concurrently.
    #[cfg(unix)]
    {
        std::fs::create_dir_all(h.ctx.workspace_root.join("frontend")).unwrap();
        std::os::unix::fs::symlink(
            h.ctx.workspace_root.join("frontend"),
            h.ctx.workspace_root.join("fe_link"),
        )
        .unwrap();
        peak.store(0, Ordering::SeqCst);
        let (alias_outs, _) = h.exec_batch(&[
            tool_call(
                "spawn_agent",
                json!({"mode": "edit", "label": "Link", "task": "Edit via symlink", "scope": ["fe_link/"]}),
            ),
            tool_call(
                "spawn_agent",
                json!({"mode": "edit", "label": "Real", "task": "Edit real dir", "scope": ["frontend/"]}),
            ),
        ]);
        assert!(alias_outs.iter().all(|o| o.ok));
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "symlink alias and target directory edit scopes must run sequentially"
        );
    }

    // 3. `mode: "verify"` runs sequentially with default max_steps=16.
    peak.store(0, Ordering::SeqCst);
    let (ver_outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"mode": "verify", "label": "Test", "task": "Run cargo test"}),
        ),
        tool_call(
            "spawn_agent",
            json!({"mode": "verify", "label": "Lint", "task": "Run clippy"}),
        ),
    ]);
    assert!(ver_outs.iter().all(|o| o.ok));
    assert_eq!(peak.load(Ordering::SeqCst), 1);
    assert!(ver_outs[0].output.contains("mode=verify ro=false steps=20"));

    // 4. Non-edit modes reject non-empty `scope`; invalid scopes are rejected in `edit`.
    let non_edit_scope = h.call_err(
        "spawn_agent",
        json!({"mode": "explore", "label": "Bad", "task": "X", "scope": ["src/"]}),
    );
    assert!(
        non_edit_scope
            .output
            .contains("only valid when mode=\"edit\""),
        "{}",
        non_edit_scope.output
    );
    let empty_non_edit = h.call_err(
        "spawn_agent",
        json!({"mode": "explore", "label": "Bad", "task": "X", "scope": []}),
    );
    assert!(!empty_non_edit.ok, "empty scope must fail closed");
    for bad_scope in [
        json!([]),
        json!([""]),
        json!(["../outside"]),
        json!(["/etc/passwd"]),
        json!(["."]),
        json!(["/"]),
        json!([".git/hooks"]),
        json!([".GIT/hooks"]),
        json!([".volvox"]),
        json!([".VOLVOX"]),
    ] {
        let err = h.call_err(
            "spawn_agent",
            json!({"mode": "edit", "label": "Bad", "task": "X", "scope": bad_scope}),
        );
        assert!(!err.ok, "bad scope should be rejected: {}", err.output);
    }

    // 5. Fail-closed SubagentMode::parse_from_json checks.
    assert_eq!(SubagentMode::parse_from_json(&json!({})), None);
    assert_eq!(
        SubagentMode::parse_from_json(&json!({"mode": "VERIFY"})),
        None
    );
    assert_eq!(SubagentMode::parse_from_json(&json!({"mode": 123})), None);
    assert_eq!(
        SubagentMode::parse_from_json(&json!({"mode": "review"})),
        Some(SubagentMode::Review)
    );
    assert_eq!(
        SubagentMode::parse_from_json(&json!({"mode": "verify"})),
        Some(SubagentMode::Verify)
    );
}

#[test]
fn assemble_for_policy_wires_exact_packs_for_all_builtin_profiles() {
    let (_dir, store) = temp_store("policy_assemble");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let session_bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(store.clone(), session_bus, global_bus));

    let make_runtime = || BuiltinRuntime {
        store: store.clone(),
        gate: Arc::clone(&gate),
        tokio_handle: rt.handle().clone(),
        workspace_id: "ws_1".into(),
        session_id: "ses_1".into(),
        run_id: "run_1".into(),
        browser: None,
        subagent: Some(Arc::new(MockSubagentRunner::new(|_, _| {
            Ok(SubagentOutcome::default())
        }))),
    };

    // coding: fs_read, fs_edit, shell, browser, delegate, interact
    let coding = assemble_for_policy(
        &ExecutionPolicy::default_coding().to_proto(),
        make_runtime(),
    );
    assert_registry_contracts(&coding);
    assert!(coding.has_pack(&ToolPack::FS_READ));
    assert!(coding.has_pack(&ToolPack::FS_EDIT));
    assert!(coding.has_pack(&ToolPack::SHELL));
    assert!(coding.has_pack(&ToolPack::BROWSER));
    assert!(coding.has_pack(&ToolPack::DELEGATE));
    assert!(coding.has_pack(&ToolPack::INTERACT));
    assert!(!coding.has_pack(&ToolPack::SCHEDULE));

    // notebook: knowledge, browser, interact (no fs/shell)
    let notebook = assemble_for_policy(&ExecutionPolicy::notebook().to_proto(), make_runtime());
    assert_registry_contracts(&notebook);
    assert!(notebook.has_pack(&ToolPack::KNOWLEDGE));
    assert!(notebook.has_pack(&ToolPack::BROWSER));
    assert!(notebook.has_pack(&ToolPack::INTERACT));
    assert!(!notebook.has_pack(&ToolPack::FS_READ));
    assert!(!notebook.has_pack(&ToolPack::SHELL));

    // assistant: knowledge, browser, interact, schedule
    let assistant = assemble_for_policy(&ExecutionPolicy::assistant().to_proto(), make_runtime());
    assert_registry_contracts(&assistant);
    assert!(assistant.has_pack(&ToolPack::KNOWLEDGE));
    assert!(assistant.has_pack(&ToolPack::SCHEDULE));
    assert!(assistant.has_pack(&ToolPack::INTERACT));

    // chat: zero tools
    let chat = assemble_for_policy(&ExecutionPolicy::chat().to_proto(), make_runtime());
    assert!(chat.is_empty());
}

#[test]
fn interact_pack_ask_user_resolves_structured_answer_and_honors_cancel() {
    let (_dir, store) = temp_store("interact_pack");
    let ws = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "ws-ix".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let ses = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("s1".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();

    let run = store
        .create_run(&ses.id, "user", &pb::InputOrigin::default())
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let session_bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(store.clone(), session_bus, global_bus));

    let tool = AskUserTool::new(
        Arc::clone(&gate),
        rt.handle().clone(),
        ws.id.clone(),
        ses.id.clone(),
        run.id,
    );
    let h = ToolHarness::for_typed_tool("interact_ws", tool);
    assert_registry_contracts(&h.registry);

    // Spawn a responder thread that watches for the pending interaction and resolves it.
    let gate_bg = Arc::clone(&gate);
    let ws_id_bg = ws.id.clone();
    let ses_id_bg = ses.id.clone();
    let responder = std::thread::spawn(move || {
        for _ in 0..100 {
            if let Ok(pending) = gate_bg.list_pending(Some(&ws_id_bg), Some(&ses_id_bg)) {
                if let Some(ix) = pending.first() {
                    gate_bg
                        .respond(pb::RespondInteractionRequest {
                            interaction_id: ix.id.clone(),
                            actor: None,
                            decision: Some(
                                pb::respond_interaction_request::Decision::UserQuestion(
                                    pb::UserQuestionAnswer {
                                        selected_option_ids: vec!["opt_a".into()],
                                        free_text: Some("Use schemars".into()),
                                    },
                                ),
                            ),
                        })
                        .unwrap();
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for ask_user interaction");
    });

    let out = h.call_ok(
        "ask_user",
        json!({
            "question": "Which schema strategy?",
            "options": [
                {"id": "opt_a", "label": "schemars", "description": "derive JsonSchema"},
                {"id": "opt_b", "label": "manual"}
            ],
            "multi_select": false,
            "allow_free_text": true
        }),
    );
    responder.join().unwrap();

    let parsed: serde_json::Value = serde_json::from_str(&out.output).unwrap();
    assert_eq!(parsed["selected_option_ids"], json!(["opt_a"]));
    assert_eq!(parsed["free_text"], json!("Use schemars"));
}

#[test]
fn resume_agent_tool_concurrency_for_matches_saved_mode_and_scope() {
    use crate::agent::CancelToken;
    use crate::tools::builtin::{ResumeAgentArgs, ResumeAgentTool};
    use crate::tools::contract::TypedTool;
    use crate::tools::{
        Concurrency, SavedSubagentMeta, SubagentMode, SubagentOutcome, SubagentRequest,
        SubagentRunner, ToolError,
    };
    use std::path::PathBuf;

    struct InspectOnlyRunner;
    impl SubagentRunner for InspectOnlyRunner {
        fn run(
            &self,
            _req: SubagentRequest,
            _cancel: &CancelToken,
        ) -> Result<SubagentOutcome, ToolError> {
            unreachable!()
        }
        fn inspect_saved(&self, agent_id: &str) -> Option<SavedSubagentMeta> {
            match agent_id {
                "sub_explore" => Some(SavedSubagentMeta {
                    mode: SubagentMode::Explore,
                    label: "e".into(),
                    scope: None,
                }),
                "sub_review" => Some(SavedSubagentMeta {
                    mode: SubagentMode::Review,
                    label: "r".into(),
                    scope: None,
                }),
                "sub_edit_scoped" => Some(SavedSubagentMeta {
                    mode: SubagentMode::Edit,
                    label: "ed".into(),
                    scope: Some(vec![PathBuf::from("src/a.rs")]),
                }),
                "sub_edit_unscoped" => Some(SavedSubagentMeta {
                    mode: SubagentMode::Edit,
                    label: "ed2".into(),
                    scope: None,
                }),
                "sub_verify" => Some(SavedSubagentMeta {
                    mode: SubagentMode::Verify,
                    label: "v".into(),
                    scope: None,
                }),
                _ => None,
            }
        }
    }

    let tool = ResumeAgentTool::new(Some(Arc::new(InspectOnlyRunner)));
    let mk = |id: &str| ResumeAgentArgs {
        agent_id: id.into(),
        task: "go".into(),
    };
    assert_eq!(
        tool.concurrency_for(&mk("sub_explore")),
        Concurrency::Parallel
    );
    assert_eq!(
        tool.concurrency_for(&mk("sub_review")),
        Concurrency::Parallel
    );
    assert_eq!(
        tool.concurrency_for(&mk("sub_edit_scoped")),
        Concurrency::Scoped(vec![PathBuf::from("src/a.rs")])
    );
    assert_eq!(
        tool.concurrency_for(&mk("sub_edit_unscoped")),
        Concurrency::Sequential
    );
    assert_eq!(
        tool.concurrency_for(&mk("sub_verify")),
        Concurrency::Sequential
    );
    assert_eq!(
        tool.concurrency_for(&mk("sub_missing")),
        Concurrency::Sequential
    );
}
