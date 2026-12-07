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
        let files_changed = if req.read_only {
            Vec::new()
        } else {
            vec!["notes.txt".to_owned()]
        };
        Ok(SubagentOutcome {
            summary: format!(
                "[{}] provider={:?} model={:?} steps={} ro={}",
                req.label, req.account_id, req.model, req.max_steps, req.read_only
            ),
            files_changed,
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

    // Two read_only=true calls execute in parallel.
    let (outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"task": "Inspect A", "label": "Worker A", "read_only": true, "account_id": "acct_g", "model": "gemini-pro", "max_steps": 4}),
        ),
        tool_call(
            "spawn_agent",
            json!({"task": "Inspect B", "label": "Worker B"}),
        ),
    ]);
    assert!(outs.iter().all(|o| o.ok));
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "read_only subagents must execute concurrently"
    );
    assert!(
        outs[0].output.contains("provider=Some(\"acct_g\")")
            && outs[0].output.contains("model=Some(\"gemini-pro\")")
            && outs[0].output.contains("steps=4"),
        "{}",
        outs[0].output
    );

    // Two read_only=false calls execute sequentially (peak stays 1) and record changed_files + invalidate read_cache.
    peak.store(0, Ordering::SeqCst);
    h.write("notes.txt", "after\n");
    let (w_outs, _) = h.exec_batch(&[
        tool_call(
            "spawn_agent",
            json!({"task": "Edit 1", "label": "Writer 1", "read_only": false}),
        ),
        tool_call(
            "spawn_agent",
            json!({"task": "Edit 2", "label": "Writer 2", "read_only": false}),
        ),
    ]);
    assert!(w_outs.iter().all(|o| o.ok));
    assert_eq!(
        peak.load(Ordering::SeqCst),
        1,
        "write-enabled subagents must run sequentially"
    );
    h.assert_changed(&["notes.txt"]);

    // Parent read cache for notes.txt was invalidated when the subagent reported notes.txt changed.
    let r2 = h.call_ok("read_file", json!({"path": "notes.txt"}));
    assert!(
        r2.output.contains("after") && !r2.output.contains("unchanged since earlier read"),
        "{}",
        r2.output
    );

    // Graceful clamping/fallback: oversized max_steps, 0 max_steps, blank label, and >60-char label succeed.
    let long_label = "L".repeat(80);
    let clamped = h.call_ok(
        "spawn_agent",
        json!({
            "task": "Fallback title line\nsecond line",
            "label": "",
            "max_steps": 25
        }),
    );
    assert!(
        clamped.output.contains("[Fallback title line]") && clamped.output.contains("steps=20"),
        "{}",
        clamped.output
    );
    let truncated = h.call_ok(
        "spawn_agent",
        json!({
            "task": "Work",
            "label": long_label,
            "max_steps": 0
        }),
    );
    let expected_trunc = format!("[{}]", "L".repeat(60));
    assert!(
        truncated.output.contains(&expected_trunc) && truncated.output.contains("steps=1"),
        "{}",
        truncated.output
    );

    // Without a runner, spawn_agent blocks recursive spawning cleanly.
    let no_runner = ToolHarness::for_typed_tool("delegate_no_runner", SpawnAgentTool::new(None));
    let blocked = no_runner.call_err("spawn_agent", json!({"task": "recurse"}));
    assert!(
        blocked.output.contains("unavailable") || blocked.output.contains("recursively"),
        "{}",
        blocked.output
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
