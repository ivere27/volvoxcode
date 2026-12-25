use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::*;

struct TempWorkspace {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl std::ops::Deref for TempWorkspace {
    type Target = PathBuf;

    fn deref(&self) -> &Self::Target {
        &self.path
    }
}

impl AsRef<Path> for TempWorkspace {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl AsRef<std::ffi::OsStr> for TempWorkspace {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.path.as_os_str()
    }
}

fn temp_ws(tag: &str) -> TempWorkspace {
    let dir = tempfile::Builder::new()
        .prefix(&format!("volvoxcode_agent_{tag}_"))
        .tempdir()
        .unwrap();
    let path = dir.path().to_path_buf();
    TempWorkspace { _dir: dir, path }
}

fn tool_block(tool: &str, args: Value) -> String {
    format!(
        "```json\n{}\n```",
        json!({"tool_calls": [{"tool": tool, "args": args}]})
    )
}

type Script = Box<dyn FnMut(usize, &str) -> Result<String, String> + Send>;

/// Scripted backend recording every prompt it receives.
struct MockBackend {
    script: Script,
    calls: usize,
    prompts: Arc<Mutex<Vec<String>>>,
    resets: Arc<AtomicUsize>,
}

impl MockBackend {
    fn replies(replies: Vec<String>) -> (Self, Arc<Mutex<Vec<String>>>) {
        let mut q: VecDeque<String> = replies.into();
        Self::scripted(Box::new(move |_, _| {
            Ok(q.pop_front().unwrap_or_else(|| "All done!".to_string()))
        }))
    }

    fn scripted(script: Script) -> (Self, Arc<Mutex<Vec<String>>>) {
        let prompts = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                script,
                calls: 0,
                prompts: Arc::clone(&prompts),
                resets: Arc::new(AtomicUsize::new(0)),
            },
            prompts,
        )
    }
}

impl AgentBackend for MockBackend {
    fn reset_session(&mut self) -> Result<(), String> {
        self.resets.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn retry_safe(&self) -> bool {
        true
    }
    fn ask_step(
        &mut self,
        prompt: &str,
        _is_first: bool,
        on_chunk: &mut dyn FnMut(&str),
    ) -> Result<String, String> {
        self.prompts.lock().unwrap().push(prompt.to_string());
        let idx = self.calls;
        self.calls += 1;
        let r = (self.script)(idx, prompt)?;
        on_chunk(&r);
        Ok(r)
    }
}

fn test_execution_policy() -> crate::agent::sandbox::ExecutionPolicy {
    let mut policy = crate::agent::sandbox::ExecutionPolicy::default_coding();
    policy.sandbox.fallback =
        crate::agent::sandbox::SandboxFallbackPolicy::AllowUnsandboxedWithWarning;
    policy.approval.auto_approve_packs = policy.capabilities.enabled_packs.clone();
    policy
}

fn cfg(ws: &Path) -> AgentConfig {
    AgentConfig {
        workspace_root: ws.to_path_buf(),
        max_steps: 6,
        step_retries: 1,
        prompts_dir: Some(ws.join(".test-no-prompts")),
        policy: LivePolicy::new(test_execution_policy()),
        ..Default::default()
    }
}

fn call(tool: &str, args: Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: None,
        tool: tool.into(),
        args,
    }
}

// ----------------------------------------------------------------------------- engine

#[test]
fn react_loop_multi_step_with_files_changed_and_events() {
    let ws = temp_ws("loop");
    let (mock, prompts) = MockBackend::replies(vec![
        format!(
            "Create a file.\n{}",
            tool_block("write_file", json!({"path": "note.txt", "content": "v1"}))
        ),
        format!(
            "Update it.\n{}",
            tool_block(
                "edit_file",
                json!({"path": "note.txt", "old_text": "v1", "new_text": "v2"})
            )
        ),
        "Task completed: note.txt is now v2.".to_string(),
    ]);
    let events = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let ev2 = Arc::clone(&events);
    let control = RunControl::with_events(EventSink::new(move |e| ev2.lock().unwrap().push(e)));

    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("Create and update note.txt", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.steps.len(), 3);
    assert_eq!(res.final_response, "Task completed: note.txt is now v2.");
    assert_eq!(res.files_changed, vec!["note.txt".to_string()]);
    assert_eq!(fs::read_to_string(ws.join("note.txt")).unwrap(), "v2");

    // persistent chat: later prompts carry only the new observations, not the system prompt
    let p = prompts.lock().unwrap();
    assert!(p[0].contains("[TOOLS]"));
    assert!(p[1].starts_with("[TOOL_RESULTS]") && !p[1].contains("[TOOLS]"));

    let evs = events.lock().unwrap();
    assert!(matches!(evs.first(), Some(AgentEvent::Started { .. })));
    assert!(matches!(evs.last(), Some(AgentEvent::Finished { .. })));
    let tool_starts = evs
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolStarted { .. }))
        .count();
    let tool_ends = evs
        .iter()
        .filter(|e| matches!(e, AgentEvent::ToolFinished { ok: true, .. }))
        .count();
    assert_eq!((tool_starts, tool_ends), (2, 2));
    assert!(evs
        .iter()
        .any(|e| matches!(e, AgentEvent::ModelChunk { .. })));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn persistent_chat_keeps_session_past_the_old_context_budget() {
    let ws = tempfile::tempdir().unwrap();
    fs::write(ws.path().join("large.txt"), "x".repeat(15_000)).unwrap();
    let mut replies: Vec<_> = (0..5)
        .map(|_| tool_block("read_file", json!({"path": "large.txt"})))
        .collect();
    replies.push("done".into());
    let (mock, prompts) = MockBackend::replies(replies);
    let resets = mock.resets.clone();
    let config = cfg(ws.path());
    let budget = config.context_budget_chars;
    let mut agent = CodingAgent::new(mock, config);
    let result = agent.run("Read the file", &RunControl::default()).unwrap();
    assert_eq!(result.status, AgentStatus::Completed);
    assert_eq!(resets.load(Ordering::SeqCst), 0);
    let prompts = prompts.lock().unwrap();
    assert!(prompts.iter().map(|p| p.chars().count()).sum::<usize>() > budget);
    assert!(prompts[1..].iter().all(|p| {
        p.starts_with("[TOOL_RESULTS]") && !p.contains("[TOOLS]") && !p.contains("elided")
    }));
}

#[test]
fn persistent_chat_passes_large_initial_and_steering_prompts_to_backend() {
    let ws = tempfile::tempdir().unwrap();
    let control = RunControl::default();
    let inbox = control.inbox.clone();
    let steering = "Additional instructions\n".repeat(20_000);
    let expected_steering = steering.clone();
    let (mock, prompts) = MockBackend::scripted(Box::new(move |step, _| {
        if step == 0 {
            inbox.push(steering.clone());
        }
        Ok("done".into())
    }));
    let resets = mock.resets.clone();
    let mut agent = CodingAgent::new(mock, cfg(ws.path()));
    let task = "Initial task\n".repeat(10_000);
    let result = agent.run(&task, &control).unwrap();
    assert_eq!(result.status, AgentStatus::Completed);
    assert_eq!(resets.load(Ordering::SeqCst), 0);
    let prompts = prompts.lock().unwrap();
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].ends_with(&task));
    assert_eq!(prompts[1], format!("[USER_MESSAGE]\n{expected_steering}"));
}

#[test]
fn temp_chat_resends_compacted_transcript() {
    let ws = temp_ws("temp");
    fs::write(ws.join("big.txt"), "z".repeat(30_000)).unwrap();
    let (mock, prompts) = MockBackend::replies(vec![
        tool_block("read_file", json!({"path": "big.txt"})),
        tool_block("read_file", json!({"path": "big.txt", "start_line": 1})),
        tool_block("find_files", json!({})),
        "done".into(),
    ]);
    let mut c = cfg(&ws);
    c.temp_chat = true;
    c.context_budget_chars = 20_000;
    let mut agent = CodingAgent::new(mock, c);
    agent.run("t", &RunControl::default()).unwrap();
    let p = prompts.lock().unwrap();
    assert!(p[3].contains("[TOOLS]"), "task prompt must stay");
    assert!(
        p[3].contains("older tool results elided"),
        "old observations should be elided"
    );
    assert!(p[3].chars().count() < 30_000);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn malformed_tool_block_is_fed_back_instead_of_ending_the_run() {
    let ws = temp_ws("malformed");
    let (mock, prompts) = MockBackend::replies(vec![
        "```json\n{\"tool_calls\": [{\"tool\": \"write_file\", \"args\": {oops}}]}\n```"
            .to_string(),
        tool_block("write_file", json!({"path": "ok.txt", "content": "fine"})),
        "finished".to_string(),
    ]);
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("x", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.steps.len(), 3);
    assert!(prompts.lock().unwrap()[1].starts_with("[TOOL_ERROR]"));
    assert_eq!(fs::read_to_string(ws.join("ok.txt")).unwrap(), "fine");

    // endless garbage never aborts the run: errors keep being fed back (with a stronger hint
    // after repeated failures) until the step budget ends it.
    let (mock, prompts) = MockBackend::scripted(Box::new(|_, _| {
        Ok("```json\n{\"tool_calls\": [not json]}\n```".to_string())
    }));
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("x", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::MaxSteps);
    let p = prompts.lock().unwrap();
    assert!(p.last().unwrap().contains("malformed attempt"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn step_budget_and_repeat_warning() {
    let ws = temp_ws("budget");
    let (mock, prompts) = MockBackend::scripted(Box::new(|_, _| {
        Ok(tool_block("find_files", json!({"pattern": "*.nothing"})))
    }));
    let mut c = cfg(&ws);
    c.max_steps = 4;
    let mut agent = CodingAgent::new(mock, c);
    let res = agent.run("loop", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::MaxSteps);
    assert_eq!(res.steps.len(), 4);
    assert!(prompts.lock().unwrap()[3].contains("repeating the same tool call"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn per_step_tool_call_limit_is_enforced() {
    let ws = temp_ws("limit");
    let many = (0..5)
        .map(|_| json!({"tool": "find_files", "args": {}}))
        .collect::<Vec<_>>();
    let (mock, prompts) = MockBackend::replies(vec![
        format!("```json\n{}\n```", json!({"tool_calls": many})),
        "ok".into(),
    ]);
    let mut c = cfg(&ws);
    c.max_tool_calls_per_step = 2;
    let mut agent = CodingAgent::new(mock, c);
    let res = agent.run("x", &RunControl::default()).unwrap();
    assert_eq!(res.steps[0].tool_calls.len(), 2);
    assert!(prompts.lock().unwrap()[1].contains("3 more were skipped"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn shell_tools_hidden_when_disabled() {
    let ws = temp_ws("noshell");
    let (mock, prompts) = MockBackend::replies(vec![
        tool_block("run_shell", json!({"command": "echo hi"})),
        "ok".into(),
    ]);
    let c = cfg(&ws);
    c.policy
        .mutate_root(|p| p.set_pack(crate::core::model::PACK_SHELL, false));
    let mut agent = CodingAgent::new(mock, c);
    let res = agent.run("x", &RunControl::default()).unwrap();
    let p = prompts.lock().unwrap();
    assert!(!p[0].contains("start_process") && !p[0].contains("- run_shell"));
    assert!(!res.steps[0].observations[0].ok);
    assert!(
        res.steps[0].observations[0].output.contains("unknown tool")
            || res.steps[0].observations[0].output.contains("disabled")
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn transient_backend_errors_are_retried_then_surface() {
    let ws = temp_ws("retry");
    let (mock, _) = MockBackend::scripted(Box::new(|i, _| {
        if i == 0 {
            Err("tab crashed".into())
        } else {
            Ok("recovered".into())
        }
    }));
    let events = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let ev2 = Arc::clone(&events);
    let control = RunControl::with_events(EventSink::new(move |e| ev2.lock().unwrap().push(e)));
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("x", &control).unwrap();
    assert_eq!(res.final_response, "recovered");
    assert!(events
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, AgentEvent::Retrying { attempt: 1, .. })));

    let (mock, _) = MockBackend::scripted(Box::new(|_, _| Err("always broken".into())));
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let err = agent.run("x", &RunControl::default()).unwrap_err();
    assert!(
        err.contains("always broken") && err.contains("2 attempt"),
        "{err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn steering_messages_reach_the_model_and_extend_a_finished_run() {
    let ws = temp_ws("steer");
    let control = RunControl::default();

    // queued before the run starts -> part of the first prompt
    control.inbox.push("prefer tabs over spaces");
    let inbox = control.inbox.clone();
    let (mock, prompts) = MockBackend::scripted(Box::new(move |i, _| {
        if i == 0 {
            // user speaks up while the model is "thinking" about its final answer
            inbox.push("also add a README");
            Ok("final answer v1".into())
        } else {
            Ok("final answer v2".into())
        }
    }));
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("x", &control).unwrap();
    assert_eq!(res.final_response, "final answer v2");
    assert_eq!(res.steps.len(), 2);
    let p = prompts.lock().unwrap();
    assert!(p[0].contains("[USER_MESSAGE]\nprefer tabs over spaces"));
    assert!(p[1].contains("[USER_MESSAGE]\nalso add a README"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn cancel_before_and_during_run() {
    let ws = temp_ws("cancel");
    let control = RunControl::default();
    control.cancel.cancel();
    let (mock, prompts) = MockBackend::replies(vec![]);
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent.run("x", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Cancelled);
    assert!(prompts.lock().unwrap().is_empty());
    let _ = fs::remove_dir_all(&ws);
}

#[cfg(unix)]
#[test]
fn timeout_survives_shell_exit_with_descendant_holding_pipes() {
    let ws = temp_ws("orphan_pipes");
    let mut ctx = ToolContext::new(ws.clone());
    ctx.shell_timeout = Duration::from_millis(150);
    // Test CapturedProcess's pipe-holder timeout directly (under Linux `bwrap --unshare-pid`,
    // PID 1 exit immediately reaps `sleep 30 &` so no orphan survives to hold pipes).
    ctx.policy
        .replace_root(crate::agent::sandbox::ExecutionPolicy::yolo());
    let registry = ToolRegistry::coding_defaults();
    let start = std::time::Instant::now();
    let result = registry.execute_call(&call("run_shell", json!({"command":"sleep 30 &"})), &ctx);
    assert!(!result.ok, "{}", result.output);
    assert!(start.elapsed() < Duration::from_secs(2));
    let _ = fs::remove_dir_all(ws);
}

#[test]
fn attachment_steering_is_delivered_before_its_model_turn() {
    struct Attached {
        inbox: SteerInbox,
        ids: Vec<String>,
        seen: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl AgentBackend for Attached {
        fn add_artifacts(&mut self, ids: &[String]) -> Result<(), String> {
            self.ids.extend_from_slice(ids);
            Ok(())
        }
        fn ask_step(
            &mut self,
            prompt: &str,
            _: bool,
            _: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            assert!(!prompt.contains("artifact_"));
            self.seen.lock().unwrap().push(self.ids.clone());
            if self.seen.lock().unwrap().len() == 1 {
                self.inbox.push_with_artifacts(
                    "also use the second attachment".into(),
                    vec!["artifact_second".into()],
                );
            }
            Ok("Done".into())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let control = RunControl::default();
    control
        .inbox
        .push_with_artifacts("use the attachment".into(), vec!["artifact_first".into()]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let backend = Attached {
        inbox: control.inbox.clone(),
        ids: vec![],
        seen: seen.clone(),
    };
    let mut agent = CodingAgent::new(backend, cfg(dir.path()));
    let result = agent.run("Summarize attachments", &control).unwrap();
    assert_eq!(result.status, AgentStatus::Completed);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            vec!["artifact_first".to_owned()],
            vec!["artifact_first".to_owned(), "artifact_second".to_owned()]
        ]
    );
}

#[test]
fn screenshot_tool_images_reach_only_the_next_model_turn() {
    struct Images {
        seen: Arc<Mutex<Vec<Vec<String>>>>,
        pending: Vec<String>,
        turn: usize,
    }
    impl AgentBackend for Images {
        fn set_step_artifacts(&mut self, ids: &[String]) -> Result<(), String> {
            self.pending = ids.to_vec();
            Ok(())
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _first: bool,
            _chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.seen
                .lock()
                .unwrap()
                .push(std::mem::take(&mut self.pending));
            self.turn += 1;
            Ok(if self.turn == 1 {
                tool_block("browser_control", json!({"action":"help"}))
            } else if self.turn <= 13 {
                tool_block("browser_control", json!({"action":"screenshot"}))
            } else if self.turn == 14 {
                tool_block("browser_control", json!({"action":"tabs"}))
            } else {
                "Done".into()
            })
        }
    }
    let ws = temp_ws("visual");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let count = AtomicUsize::new(0);
    let mut config = cfg(&ws);
    config.max_steps = 20;
    let browser = Arc::new(crate::tools::testing::MockBrowserRuntime::new().on_control(
        move |args, _| {
            Ok(if args["action"] == "screenshot" {
                let n = count.fetch_add(1, Ordering::SeqCst);
                ToolResponse::text(format!("Screenshot shot_{n}"))
                    .with_artifact(format!("artifact_{n}"))
            } else {
                ToolResponse::text("Tabs: tab_1")
            })
        },
    ));
    let registry = ToolRegistry::builder()
        .with_coding_tools()
        .with_browser(browser)
        .build();
    let mut agent = CodingAgent::with_registry(
        Images {
            seen: seen.clone(),
            pending: vec![],
            turn: 0,
        },
        registry,
        config,
    );
    let result = agent
        .run("Inspect the page", &RunControl::default())
        .unwrap();
    assert_eq!(result.status, AgentStatus::Completed);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 15);
    assert!(seen[0].is_empty());
    assert!(seen[1].is_empty());
    for n in 0..12 {
        assert_eq!(seen[n + 2], vec![format!("artifact_{n}")]);
        assert_eq!(result.steps[n + 1].observations[0].artifacts, seen[n + 2]);
    }
    assert!(seen[14].is_empty());
    fs::remove_dir_all(ws).unwrap();
}

#[test]
fn web_tools_browser_runtime_integrates_with_agent_and_progressive_browser_control() {
    let ws = temp_ws("webtools");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = recorded.clone();
    let ctrl_recorded = Arc::new(Mutex::new(Vec::new()));
    let ctrl_clone = ctrl_recorded.clone();
    let (mock, prompts) = MockBackend::replies(vec![
        tool_block(
            "browser_fetch",
            json!({"url": "https://spa.example/", "account_id": "work", "wait_ms": 250, "max_chars": 500}),
        ),
        tool_block("browser_control", json!({"action": "help"})),
        tool_block(
            "browser_control",
            json!({"action": "open", "url": "https://reserve.example/"}),
        ),
        "Done".into(),
    ]);
    let agent_cfg = cfg(&ws);
    agent_cfg.policy.mutate_root(|p| {
        p.sandbox
            .network
            .allow_domains
            .push("spa.example".to_string());
    });
    let browser = Arc::new(
        crate::tools::testing::MockBrowserRuntime::new()
            .on_fetch(move |req, _cancel| {
                rec_clone.lock().unwrap().push((
                    req.url.to_owned(),
                    req.account_id.map(str::to_owned),
                    req.wait_ms,
                    req.max_chars,
                ));
                Ok(crate::web::format_untrusted_web_page(
                    req.url,
                    None,
                    Some("SPA Title"),
                    "Dynamic content",
                    req.max_chars,
                ))
            })
            .on_control(move |args, _cancel| {
                ctrl_clone.lock().unwrap().push(args.clone());
                Ok(ToolResponse::text("TabID: btab_1\nRendered"))
            }),
    );
    let registry = ToolRegistry::builder()
        .with_coding_tools()
        .with_browser(browser)
        .build();
    let mut agent = CodingAgent::with_registry(mock, registry, agent_cfg);
    let res = agent.run("Check SPA", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.steps[0].observations.len(), 1);
    assert!(res.steps[0].observations[0].ok);
    assert!(res.steps[0].observations[0]
        .output
        .contains("[UNTRUSTED_WEB_CONTENT source=\"https://spa.example/\"]"));
    assert_eq!(
        *recorded.lock().unwrap(),
        vec![("https://spa.example/".into(), Some("work".into()), 250, 500)]
    );
    assert_eq!(
        *ctrl_recorded.lock().unwrap(),
        vec![json!({"action": "open", "url": "https://reserve.example/"})]
    );
    let p = prompts.lock().unwrap();
    assert!(
        !p[0].contains("- web_search")
            && p[0].contains("- web_fetch(")
            && p[0].contains("- browser_fetch(")
            && p[0].contains("- browser_control(")
    );
    assert!(!p[0].contains("screenshot_id"));
    assert!(!p[0].contains("\"action\":\"open\""));
    assert!(p[2].contains("Browser control guide"));
    assert!(p[2].contains("Full browser_control argument schema"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn browser_actions_wait_for_help_from_an_earlier_model_turn_in_each_run() {
    let ws = temp_ws("browser-help");
    let actions = Arc::new(Mutex::new(Vec::new()));
    let observed = actions.clone();
    let open = json!({"action":"open","url":"https://example.com/"});
    let (mock, prompts) = MockBackend::replies(vec![
        tool_block("browser_control", open.clone()),
        format!(
            "```json\n{}\n```",
            json!({"tool_calls":[
                {"tool":"browser_control","args":{"action":"help"}},
                {"tool":"browser_control","args":open}
            ]})
        ),
        tool_block("browser_control", open.clone()),
        "Done".into(),
        tool_block("browser_control", open.clone()),
        "Done".into(),
    ]);
    let browser = Arc::new(crate::tools::testing::MockBrowserRuntime::new().on_control(
        move |args, _| {
            observed.lock().unwrap().push(args.clone());
            Ok(ToolResponse::text("Opened page"))
        },
    ));
    let registry = ToolRegistry::builder()
        .with_coding_tools()
        .with_browser(browser)
        .build();
    let mut agent = CodingAgent::with_registry(mock, registry, cfg(&ws));
    let result = agent.run("Inspect a page", &RunControl::default()).unwrap();
    assert_eq!(result.status, AgentStatus::Completed);
    assert!(!result.steps[0].observations[0].ok);
    assert!(result.steps[0].observations[0]
        .output
        .contains("not executed"));
    assert!(result.steps[1].observations[0].ok);
    assert!(!result.steps[1].observations[1].ok);
    assert!(result.steps[2].observations[0].ok);
    assert!(prompts.lock().unwrap()[2].contains("Browser control guide"));
    assert_eq!(*actions.lock().unwrap(), vec![open.clone()]);

    let next = agent
        .run("Inspect another page", &RunControl::default())
        .unwrap();
    assert!(!next.steps[0].observations[0].ok);
    assert_eq!(*actions.lock().unwrap(), vec![open]);
    fs::remove_dir_all(ws).unwrap();
}

#[test]
fn spawn_agent_runs_parallel_workers_isolates_context_and_blocks_recursive_spawning() {
    let ws = temp_ws("spawn_agent");
    // Temp-chat CodingAgent automatically removes spawn_agent from its registry.
    let (temp_mock, temp_prompts) = MockBackend::replies(vec!["done".into()]);
    let mut temp_cfg = cfg(&ws);
    temp_cfg.temp_chat = true;
    let mut temp_agent = CodingAgent::new(temp_mock, temp_cfg);
    temp_agent
        .run("sub-agent task", &RunControl::default())
        .unwrap();
    assert!(
        !temp_prompts.lock().unwrap()[0].contains("- spawn_agent"),
        "temp_chat worker must not advertise spawn_agent"
    );

    // Batched read-only spawn_agent calls execute concurrently; write-enabled worker runs
    // sequentially afterward and propagates files_changed into the parent run result.
    let batched_calls = json!({
        "tool_calls": [
            {"tool": "spawn_agent", "args": {"mode": "explore", "label": "Trace auth", "task": "Inspect auth module"}},
            {"tool": "spawn_agent", "args": {"mode": "review", "label": "Trace rpc", "task": "Inspect rpc module"}},
            {"tool": "spawn_agent", "args": {"mode": "edit", "label": "Patch config", "task": "Update config defaults"}}
        ]
    });
    let (master_mock, master_prompts) = MockBackend::replies(vec![
        format!("```json\n{batched_calls}\n```"),
        "Combined worker findings.".into(),
    ]);
    let active_workers = Arc::new(AtomicUsize::new(0));
    let peak_workers = Arc::new(AtomicUsize::new(0));
    let active_clone = active_workers.clone();
    let peak_clone = peak_workers.clone();

    let runner = Arc::new(crate::tools::testing::MockSubagentRunner::new(
        move |req, _cancel| {
            let cur = active_clone.fetch_add(1, Ordering::SeqCst) + 1;
            peak_clone.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            active_clone.fetch_sub(1, Ordering::SeqCst);
            let files_changed = if req.mode.is_read_only() {
                Vec::new()
            } else {
                vec!["src/config.rs".to_string()]
            };
            Ok(crate::tools::SubagentOutcome {
                summary: format!(
                    "[{}] summary for '{}' (read_only={})",
                    req.label,
                    req.task,
                    req.mode.is_read_only()
                ),
                files_changed,
                trace: None,
            })
        },
    ));
    let registry = ToolRegistry::builder()
        .with_coding_tools()
        .with_subagent(runner)
        .build();
    let mut master = CodingAgent::with_registry(master_mock, registry, cfg(&ws));
    let res = master
        .run("Coordinate sub-tasks", &RunControl::default())
        .unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert!(
        peak_workers.load(Ordering::SeqCst) >= 2,
        "batched read-only spawn_agent calls must execute in parallel"
    );
    assert_eq!(res.files_changed, vec!["src/config.rs".to_string()]);
    let prompts = master_prompts.lock().unwrap();
    assert!(prompts[1].contains("[Trace auth] summary for 'Inspect auth module' (read_only=true)"));
    assert!(prompts[1].contains("[Trace rpc] summary for 'Inspect rpc module' (read_only=true)"));
    assert!(prompts[1]
        .contains("[Patch config] summary for 'Update config defaults' (read_only=false)"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn runtime_prompts_tool_overrides_and_agents_md_reload_without_recompile() {
    let ws = temp_ws("prompts_override");
    let prompts_dir = ws.join("custom_prompts");
    fs::create_dir_all(prompts_dir.join("tools")).unwrap();

    // 1. Seed starter files once; subsequent calls never overwrite existing user edits.
    let reg = ToolRegistry::coding_defaults();
    let (seeded_dir, created) = init_prompt_files(Some(&prompts_dir), &reg).unwrap();
    assert_eq!(seeded_dir, prompts_dir);
    assert_eq!(created, vec!["system.md", "tools.toml", "subagent.md"]);

    // Modify tools.toml, add tools/grep_search.md (which takes precedence), customize system.md,
    // and place workspace AGENTS.md + .volvoxcode/AGENTS.md.
    fs::write(
        prompts_dir.join("tools.toml"),
        "# Custom descriptions\n\
         [tools]\n\
         read_file = \"Read file via CUSTOM description.\"\n\
         grep_search = \"Should be overridden by tools/grep_search.md\"\n\
         edit_file = \"\"\"\nLine 1 custom edit.\nLine 2 strict exact match.\n\"\"\"\n",
    )
    .unwrap();
    fs::write(
        prompts_dir.join("tools/grep_search.md"),
        "Markdown override for grep_search.",
    )
    .unwrap();
    fs::write(
        prompts_dir.join("system.md"),
        "Custom persona in {{workspace}}.\n\n{{injected_instructions}}\n\n{{tools}}\n\n{{user_task}}",
    )
    .unwrap();
    fs::write(
        prompts_dir.join("subagent.md"),
        "Custom subagent worker directive.",
    )
    .unwrap();
    fs::write(ws.join("AGENTS.md"), "Always prefer zero-copy parsing.").unwrap();
    fs::create_dir_all(ws.join(".volvoxcode")).unwrap();
    fs::write(
        ws.join(".volvoxcode/AGENTS.md"),
        "Run cargo check before replying.",
    )
    .unwrap();

    // Running init_prompt_files again preserves custom files.
    let (_, second_created) = init_prompt_files(Some(&prompts_dir), &reg).unwrap();
    assert!(second_created.is_empty());

    assert_eq!(
        load_subagent_instructions(Some(&prompts_dir)),
        "Custom subagent worker directive."
    );

    let (mock, prompts) = MockBackend::replies(vec!["ok".into()]);
    let mut c = cfg(&ws);
    c.prompts_dir = Some(prompts_dir.clone());
    c.load_instructions = true;
    let mut agent = CodingAgent::new(mock, c.clone());
    agent
        .run("Check runtime prompts", &RunControl::default())
        .unwrap();

    let first = &prompts.lock().unwrap()[0];
    assert!(first.starts_with("Custom persona in "));
    assert!(first.contains("- read_file(path: str, start_line?: int, end_line?: int) \u{2014} Read file via CUSTOM description."));
    assert!(first.contains("- grep_search(pattern: str"));
    assert!(first.contains("\u{2014} Markdown override for grep_search."));
    assert!(first.contains("- edit_file(path: str, old_text: str, new_text: str, replace_all?: bool) \u{2014} Line 1 custom edit. Line 2 strict exact match."));
    assert!(first.contains("[PROJECT_INSTRUCTIONS source=\"AGENTS.md\"]\nAlways prefer zero-copy parsing.\n[/PROJECT_INSTRUCTIONS]"));
    assert!(first.contains("[PROJECT_INSTRUCTIONS source=\".volvoxcode/AGENTS.md\"]\nRun cargo check before replying.\n[/PROJECT_INSTRUCTIONS]"));
    // Safety fallback keeps tool protocol instructions even when omitted from custom system.md.
    assert!(first.contains("\"tool_calls\""));
    assert!(first.contains("Check runtime prompts"));

    // Live reload on next run without recompiling or rebuilding CodingAgent:
    fs::write(ws.join("AGENTS.md"), "Updated workspace directive v2.").unwrap();
    let (mock2, prompts2) = MockBackend::replies(vec!["ok".into()]);
    let mut agent2 = CodingAgent::new(mock2, c);
    agent2.run("Second task", &RunControl::default()).unwrap();
    let second = &prompts2.lock().unwrap()[0];
    assert!(second.contains("Updated workspace directive v2."));
    assert!(!second.contains("Always prefer zero-copy parsing."));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn persistent_session_deduplicates_unchanged_read_file_and_invalidates_on_edit() {
    let ws = temp_ws("dedup_read");
    fs::write(ws.join("sample.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
    let (mock, prompts) = MockBackend::replies(vec![
        tool_block("read_file", json!({"path": "sample.rs"})),
        tool_block("read_file", json!({"path": "sample.rs"})),
        tool_block(
            "edit_file",
            json!({"path": "sample.rs", "old_text": "fn beta() {}", "new_text": "fn gamma() {}"}),
        ),
        tool_block("read_file", json!({"path": "sample.rs"})),
        "done".into(),
    ]);
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let res = agent
        .run("Inspect and update sample.rs", &RunControl::default())
        .unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    let p = prompts.lock().unwrap();
    assert!(p[1].contains("fn alpha() {}") && p[1].contains("fn beta() {}"));
    assert!(
        p[2].contains("[unchanged since earlier read in this session")
            && !p[2].contains("fn alpha() {}"),
        "actual step 2 prompt: {}",
        p[2]
    );
    assert!(
        p[4].contains("fn gamma() {}") && !p[4].contains("[unchanged"),
        "actual step 4 prompt: {}",
        p[4]
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn ask_all_prompts_entire_tool_batch_once_and_runs_all_on_approve() {
    let ws = temp_ws("approval_batch_yes");
    let (mock, _) = MockBackend::replies(vec![
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "write_file", "args": {"path": "a.txt", "content": "alpha"}},
                    {"tool": "write_file", "args": {"path": "b.txt", "content": "beta"}}
                ]
            })
        ),
        "both written".into(),
    ]);
    let c = cfg(&ws);
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs.clear();
    });
    let mut agent = CodingAgent::new(mock, c);

    let gate = ToolApprovalGate::default();
    let gate_responder = gate.clone();
    let (req_tx, req_rx) = std::sync::mpsc::channel::<String>();
    let events_log = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let events_ref = Arc::clone(&events_log);
    let responder = std::thread::spawn(move || {
        let approval_id = req_rx.recv().unwrap();
        assert!(gate_responder.resolve(&approval_id, true));
    });

    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| {
            if let AgentEvent::ToolApprovalRequested { id, .. } = &ev {
                let _ = req_tx.send(id.clone());
            }
            events_ref.lock().unwrap().push(ev);
        }),
    };
    let res = agent.run("Create two files", &control).unwrap();
    responder.join().unwrap();

    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.final_response, "both written");
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "alpha");
    assert_eq!(fs::read_to_string(ws.join("b.txt")).unwrap(), "beta");
    assert_eq!(res.files_changed, vec!["a.txt", "b.txt"]);

    let events = events_log.lock().unwrap();
    let req_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::ToolApprovalRequested { step: 1, calls, .. } if calls.len() == 2
            )
        })
        .expect("single batch ToolApprovalRequested with 2 calls");
    let resolved_idx = events
        .iter()
        .position(|e| {
            matches!(
                e,
                AgentEvent::ToolApprovalResolved {
                    step: 1,
                    approved: true,
                    ..
                }
            )
        })
        .expect("ToolApprovalResolved(true)");
    let first_started_idx = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ToolStarted { .. }))
        .expect("ToolStarted after approval");
    assert!(req_idx < resolved_idx && resolved_idx < first_started_idx);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolApprovalRequested { .. }))
            .count(),
        1
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn ask_all_skips_entire_batch_on_reject_and_returns_rejection_feedback() {
    let ws = temp_ws("approval_batch_no");
    fs::write(ws.join("keep.txt"), "original").unwrap();
    let (mock, prompts) = MockBackend::replies(vec![
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "write_file", "args": {"path": "keep.txt", "content": "overwritten"}},
                    {"tool": "run_shell", "args": {"command": "echo should-not-run"}}
                ]
            })
        ),
        "stopped safely".into(),
    ]);
    let c = cfg(&ws);
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs.clear();
    });
    let mut agent = CodingAgent::new(mock, c);

    let gate = ToolApprovalGate::default();
    let gate_responder = gate.clone();
    let (req_tx, req_rx) = std::sync::mpsc::channel::<String>();
    let events_log = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let events_ref = Arc::clone(&events_log);
    let responder = std::thread::spawn(move || {
        let approval_id = req_rx.recv().unwrap();
        std::thread::sleep(Duration::from_millis(15));
        assert!(gate_responder.resolve(&approval_id, false));
    });

    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| {
            if let AgentEvent::ToolApprovalRequested { id, .. } = &ev {
                let _ = req_tx.send(id.clone());
            }
            events_ref.lock().unwrap().push(ev);
        }),
    };
    let res = agent.run("Attempt overwrite", &control).unwrap();
    responder.join().unwrap();

    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.final_response, "stopped safely");
    assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "original");
    assert!(prompts.lock().unwrap()[1].contains("Tool execution rejected by user."));

    let events = events_log.lock().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolApprovalResolved {
            step: 1,
            approved: false,
            ..
        }
    )));
    assert!(
        !events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolStarted { .. } | AgentEvent::ToolFinished { .. }
        )),
        "rejected batch must never emit ToolStarted/ToolFinished"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn approval_wait_cancels_cleanly_when_cancel_token_fires() {
    let ws = temp_ws("approval_cancel");
    let (mock, _) = MockBackend::replies(vec![
        tool_block("write_file", json!({"path": "c.txt", "content": "x"})),
        "never".into(),
    ]);
    let c = cfg(&ws);
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs.clear();
    });
    let mut agent = CodingAgent::new(mock, c);

    let cancel = CancelToken::new();
    let gate = ToolApprovalGate::default();
    let cancel_trigger = cancel.clone();
    let gate_trigger = gate.clone();
    let events_log = Arc::new(Mutex::new(Vec::<AgentEvent>::new()));
    let events_ref = Arc::clone(&events_log);
    let control = RunControl {
        cancel,
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| {
            if matches!(ev, AgentEvent::ToolApprovalRequested { .. }) {
                cancel_trigger.cancel();
                gate_trigger.wake_all();
            }
            events_ref.lock().unwrap().push(ev);
        }),
    };
    let res = agent.run("Write while cancelled", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Cancelled);
    assert!(!ws.join("c.txt").exists());
    assert!(!events_log
        .lock()
        .unwrap()
        .iter()
        .any(|e| matches!(e, AgentEvent::ToolStarted { .. })));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn structured_permission_rules_prompt_only_for_unapproved_calls_in_mixed_batch() {
    let ws = temp_ws("approval_rules");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/info.txt"), "hello-src").unwrap();
    let (mock, prompts) = MockBackend::replies(vec![
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "read_file", "args": {"path": "src/info.txt"}},
                    {"tool": "write_file", "args": {"path": "out.txt", "content": "new"}},
                    {"tool": "run_shell", "args": {"command": "rm -rf ."}},
                    {"tool": "run_shell", "args": {"command": "echo safe-ok"}}
                ]
            })
        ),
        "done after mixed policy".into(),
    ]);
    let c = cfg(&ws);
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs = vec![crate::core::model::PACK_FS_READ.into()];
        let allow_echo = if cfg!(windows) {
            "echo safe-ok"
        } else {
            "echo"
        };
        p.approval.shell_rules = crate::agent::sandbox::ShellCommandRules {
            deny: vec!["rm".into()],
            ask: vec![],
            allow: vec![allow_echo.into()],
            unsandboxed_allow: vec![],
        };
    });
    let mut agent = CodingAgent::new(mock, c);

    let gate = ToolApprovalGate::default();
    let gate_responder = gate.clone();
    let prompted_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let prompted_ref = Arc::clone(&prompted_tools);
    let started_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let started_ref = Arc::clone(&started_tools);
    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| match ev {
            AgentEvent::ToolApprovalRequested { id, calls, .. } => {
                *prompted_ref.lock().unwrap() = calls.iter().map(|c| c.tool.clone()).collect();
                assert!(gate_responder.resolve(&id, false));
            }
            AgentEvent::ToolStarted { tool, .. } => {
                started_ref.lock().unwrap().push(tool);
            }
            _ => {}
        }),
    };
    let res = agent.run("Mixed permission rules batch", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(
        *prompted_tools.lock().unwrap(),
        vec!["write_file".to_string()],
        "only Ask calls should require user approval"
    );
    assert_eq!(
        *started_tools.lock().unwrap(),
        vec!["read_file".to_string(), "run_shell".to_string()]
    );
    assert!(!ws.join("out.txt").exists());
    let step1_prompt = &prompts.lock().unwrap()[1];
    assert!(step1_prompt.contains("hello-src"));
    assert!(step1_prompt.contains("safe-ok"));
    assert!(step1_prompt.contains("matched shell deny rule"));
    assert!(step1_prompt.contains("Tool execution rejected by user."));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn permission_matchers_block_path_traversal_prefix_boundary_and_shell_chaining() {
    let mut exec = crate::agent::sandbox::ExecutionPolicy::default_coding();
    exec.approval.shell_rules = crate::agent::sandbox::ShellCommandRules {
        deny: vec!["rm".into()],
        ask: vec![],
        allow: vec!["echo".into()],
        unsandboxed_allow: vec![],
    };
    let policy = LivePolicy::new(exec);

    if cfg!(windows) {
        assert_eq!(
            policy.evaluate_call(&call("run_shell", json!({"command": "echo"}))),
            PermissionDecision::Allow
        );
        assert_eq!(
            policy.evaluate_call(&call("run_shell", json!({"command": "echo hello"}))),
            PermissionDecision::Ask
        );
    } else {
        assert_eq!(
            policy.evaluate_call(&call("run_shell", json!({"command": "echo hello"}))),
            PermissionDecision::Allow
        );
    }
    assert_eq!(
        policy.evaluate_call(&call("run_shell", json!({"command": "echo_evil"}))),
        PermissionDecision::Ask
    );
    assert_eq!(
        policy.evaluate_call(&call("run_shell", json!({"command": "echo $(id)"}))),
        PermissionDecision::Ask
    );
    assert_eq!(
        policy.evaluate_call(&call("run_shell", json!({"command": "echo ok; ls"}))),
        PermissionDecision::Ask
    );
    assert!(matches!(
        policy.evaluate_call(&call(
            "run_shell",
            json!({"command": "echo ok && rm -rf ."})
        )),
        PermissionDecision::Deny { .. }
    ));
    assert!(matches!(
        policy.evaluate_call(&call(
            "run_shell",
            json!({"command": "rm -rf . && echo hi"})
        )),
        PermissionDecision::Deny { .. }
    ));

    let gate = ToolApprovalGate::default();
    {
        let _guard = gate.register_guard("ap-drop");
    }
    assert!(
        !gate.resolve("ap-drop", true),
        "dropped ApprovalGuard must clean up unresolved approval_id"
    );
}

#[cfg(unix)]
#[test]
fn shell_tool_streams_output_chunks_with_coalescing_and_64kib_cap() {
    let ws = temp_ws("shell_stream");
    let (mock, _) = MockBackend::replies(vec![
        // Command 1: staggered stdout & stderr over ~240ms to verify live chunk streaming.
        tool_block(
            "run_shell",
            json!({
                "command": "printf 'line-1\\n'; printf 'err-1\\n' >&2; sleep 0.14; printf 'line-2\\n'"
            }),
        ),
        // Command 2: > 80 KiB output to verify 64 KiB streaming cap.
        tool_block(
            "run_shell",
            json!({
                "command": "head -c 90000 /dev/zero | tr '\\0' 'A'"
            }),
        ),
        "streamed ok".into(),
    ]);
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    let chunks = Arc::new(Mutex::new(
        Vec::<(usize, usize, OutputStream, String)>::new(),
    ));
    let chunks_ref = Arc::clone(&chunks);
    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: ToolApprovalGate::default(),
        events: EventSink::new(move |ev| {
            if let AgentEvent::ToolOutputChunk {
                step,
                index,
                stream,
                text,
                ..
            } = ev
            {
                chunks_ref.lock().unwrap().push((step, index, stream, text));
            }
        }),
    };
    let res = agent.run("Stream shell output", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);

    let captured = chunks.lock().unwrap();
    let step1_stdout: String = captured
        .iter()
        .filter(|(s, i, st, _)| *s == 1 && *i == 0 && *st == OutputStream::Stdout)
        .map(|(_, _, _, t)| t.as_str())
        .collect();
    let step1_stderr: String = captured
        .iter()
        .filter(|(s, i, st, _)| *s == 1 && *i == 0 && *st == OutputStream::Stderr)
        .map(|(_, _, _, t)| t.as_str())
        .collect();
    assert!(step1_stdout.contains("line-1") && step1_stdout.contains("line-2"));
    assert!(step1_stderr.contains("err-1"));

    let step2_bytes: usize = captured
        .iter()
        .filter(|(s, i, _, _)| *s == 2 && *i == 0)
        .map(|(_, _, _, t)| t.len())
        .sum();
    assert!(step2_bytes > 0, "expected streamed chunks for step 2");
    assert!(
        step2_bytes <= 64 * 1024,
        "streamed shell output exceeded 64 KiB cap: {step2_bytes}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn partial_approval_batch_emits_exact_original_call_indices() {
    let ws = temp_ws("approval_call_indices");
    fs::write(ws.join("info.txt"), "ok").unwrap();
    let (mock, _) = MockBackend::replies(vec![
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "read_file", "args": {"path": "info.txt"}},
                    {"tool": "write_file", "args": {"path": "one.txt", "content": "1"}},
                    {"tool": "read_file", "args": {"path": "info.txt"}},
                    {"tool": "write_file", "args": {"path": "two.txt", "content": "2"}}
                ]
            })
        ),
        "finished".into(),
    ]);
    let c = cfg(&ws);
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs = vec![crate::core::model::PACK_FS_READ.into()];
    });
    let mut agent = CodingAgent::new(mock, c);
    let gate = ToolApprovalGate::default();
    let gate_ref = gate.clone();
    let recorded_indices = Arc::new(Mutex::new(Vec::<usize>::new()));
    let indices_ref = Arc::clone(&recorded_indices);
    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| {
            if let AgentEvent::ToolApprovalRequested {
                id, call_indices, ..
            } = ev
            {
                *indices_ref.lock().unwrap() = call_indices;
                assert!(gate_ref.resolve(&id, true));
            }
        }),
    };
    let res = agent.run("Check call_indices mapping", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(*recorded_indices.lock().unwrap(), vec![1, 3]);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn shell_rules_mixed_batch_and_runtime_remember_allow_applies_immediately() {
    let ws = temp_ws("shell_rules_mixed_batch");
    fs::write(ws.join("info.txt"), "hello world").unwrap();
    let (mock, prompts) = MockBackend::replies(vec![
        // Step 1: mixed batch — read (auto), grep (auto), allowed compound shell, ask shell, denied shell.
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "read_file", "args": {"path": "info.txt"}},
                    {"tool": "grep_search", "args": {"pattern": "hello"}},
                    {"tool": "run_shell", "args": {"command": "pwd && ls"}},
                    {"tool": "run_shell", "args": {"command": "echo step-one"}},
                    {"tool": "run_shell", "args": {"command": "git push origin main"}}
                ]
            })
        ),
        // Step 2: repeat `echo` after [A] Always remembered it — must NOT prompt again.
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "run_shell", "args": {"command": "echo step-two"}}
                ]
            })
        ),
        "all done".into(),
    ]);
    let mut exec_policy = crate::agent::sandbox::ExecutionPolicy::strict();
    exec_policy.sandbox.fallback =
        crate::agent::sandbox::SandboxFallbackPolicy::AllowUnsandboxedWithWarning;
    exec_policy.approval.shell_rules = crate::agent::sandbox::ShellCommandRules {
        deny: vec!["git push".into()],
        ask: vec![],
        allow: vec!["pwd".into(), "ls".into()],
        unsandboxed_allow: vec![],
    };
    let live_policy = LivePolicy::new(exec_policy);
    let mut c = cfg(&ws);
    c.policy = live_policy.clone();
    let mut agent = CodingAgent::new(mock, c);

    let gate = ToolApprovalGate::default();
    let gate_ref = gate.clone();
    let policy_ref = live_policy.clone();
    let prompt_batches = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
    let prompt_batches_ref = Arc::clone(&prompt_batches);
    let control = RunControl {
        cancel: CancelToken::new(),
        step_cancel: None,
        idle_triggered: None,
        inbox: SteerInbox::default(),
        approvals: gate,
        events: EventSink::new(move |ev| {
            if let AgentEvent::ToolApprovalRequested { id, calls, .. } = ev {
                let names: Vec<String> = calls
                    .iter()
                    .map(|c| format!("{}:{}", c.tool, c.args["command"].as_str().unwrap_or("")))
                    .collect();
                prompt_batches_ref.lock().unwrap().push(names);
                assert!(gate_ref.resolve_with(&id, true, || {
                    let rule = if cfg!(windows) {
                        "echo step-two"
                    } else {
                        "echo"
                    };
                    policy_ref.mutate_root(|p| {
                        p.approval.shell_rules.allow.push(rule.to_owned());
                    });
                }));
            }
        }),
    };
    let res = agent.run("Run mixed batch", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    let batches = prompt_batches.lock().unwrap();
    assert_eq!(
        batches.len(),
        1,
        "step 2 must auto-allow after runtime remember"
    );
    assert_eq!(batches[0], vec!["run_shell:echo step-one".to_owned()]);
    let step1_obs = &prompts.lock().unwrap()[1];
    assert!(step1_obs.contains("matched shell deny rule: git push"));
    assert!(
        step1_obs.contains("step-one"),
        "expected step-one in step1_obs, got:\n{step1_obs}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn omit_system_prompt_sends_only_user_task_and_digest_tracks_changes() {
    let ws = temp_ws("omit_sys_prompt");

    // 1. system_prompt_digest is deterministic and reacts to tool/instruction changes.
    let (m1, _) = MockBackend::replies(vec![]);
    let (m2, _) = MockBackend::replies(vec![]);
    let a1 = CodingAgent::new(m1, cfg(&ws));
    let a2 = CodingAgent::new(m2, cfg(&ws));
    let d1 = a1.system_prompt_digest().expect("coding agent has digest");
    assert_eq!(Some(d1.clone()), a2.system_prompt_digest());

    let no_shell = cfg(&ws);
    no_shell
        .policy
        .mutate_root(|p| p.set_pack(crate::core::model::PACK_SHELL, false));
    let (m3, _) = MockBackend::replies(vec![]);
    let d_no_shell = CodingAgent::new(m3, no_shell)
        .system_prompt_digest()
        .unwrap();
    assert_ne!(d1, d_no_shell);

    let mut with_extra = cfg(&ws);
    with_extra
        .extra_instructions
        .push(("profile:custom".into(), "Be brief.".into()));
    let (m4, _) = MockBackend::replies(vec![]);
    let d_extra = CodingAgent::new(m4, with_extra)
        .system_prompt_digest()
        .unwrap();
    assert_ne!(d1, d_extra);

    let (m5, _) = MockBackend::replies(vec![]);
    let chat_only = CodingAgent::with_registry(m5, ToolRegistry::new(), cfg(&ws));
    assert!(chat_only.system_prompt_digest().is_none());

    // 2. When omit_system_prompt is enabled with tools, step 1 omits the full system preamble
    //    but appends a compact [TOOL_REMINDER] so long web sessions never forget tool calling.
    let (mock, prompts) = MockBackend::replies(vec!["Sure, done.".into()]);
    let mut agent = CodingAgent::new(mock, cfg(&ws));
    agent.set_omit_system_prompt(true);

    let res = agent
        .run("Follow-up question", &RunControl::default())
        .unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    let sent = prompts.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].starts_with("Follow-up question\n\n[TOOL_REMINDER]"));
    assert!(sent[0].contains("\"tool_calls\""));
    assert!(!sent[0].contains("Active tools:"));
    assert!(!sent[0].contains("Workspace:"));
    assert!(!sent[0].contains("[TOOLS]"));

    // 3. When no tools are registered (chat-only), omit_system_prompt sends only the user task.
    let (chat_mock, chat_prompts) = MockBackend::replies(vec!["Hello!".into()]);
    let mut chat_agent = CodingAgent::with_registry(chat_mock, ToolRegistry::new(), cfg(&ws));
    chat_agent.set_omit_system_prompt(true);
    let chat_res = chat_agent
        .run("Just chatting", &RunControl::default())
        .unwrap();
    assert_eq!(chat_res.status, AgentStatus::Completed);
    let chat_sent = chat_prompts.lock().unwrap();
    assert_eq!(chat_sent.len(), 1);
    assert_eq!(chat_sent[0], "Just chatting");
    assert!(!chat_sent[0].contains("[TOOL_REMINDER]"));

    // 4. Web provider uses the strengthened anti-refusal protocol and [TOOL_REMINDER],
    //    which also produces a distinct system_prompt_digest from non-web configs.
    let mut web_cfg = cfg(&ws);
    web_cfg.is_web_provider = true;
    let (web_mock, web_prompts) = MockBackend::replies(vec!["Done.".into()]);
    let mut web_agent = CodingAgent::new(web_mock, web_cfg);
    let d_web = web_agent.system_prompt_digest().expect("web agent digest");
    assert_ne!(d1, d_web);
    let web_initial = web_agent.build_initial_prompt("Check files");
    let bridge_pos = web_initial
        .find("How this chat works:")
        .expect("web prompt must start with wrapper explanation");
    let ws_pos = web_initial
        .find("Workspace:")
        .expect("web prompt must contain Workspace:");
    assert!(bridge_pos < ws_pos);
    assert!(web_initial.contains("I am not asking you to execute anything"));
    assert!(!web_initial.contains("You do not have native function-calling tools"));
    assert!(web_initial.contains("listed under [TOOLS]"));
    assert!(web_initial.contains("Request Format (text only; the runner executes):"));

    web_agent.set_omit_system_prompt(true);
    let web_res = web_agent
        .run("Follow-up on web", &RunControl::default())
        .unwrap();
    assert_eq!(web_res.status, AgentStatus::Completed);
    let web_sent = web_prompts.lock().unwrap();
    assert_eq!(web_sent.len(), 1);
    assert!(web_sent[0].starts_with("Follow-up on web\n\nFormat note:"));
    assert!(web_sent[0].contains("my runner will paste the results back"));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn core_subagent_runner_injects_instructions_and_enforces_mode_tools() {
    use crate::agent::prompts::VERIFY_SUBAGENT_INSTRUCTIONS;
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::subagent::CoreSubagentRunner;
    use crate::rpc::pb;
    use crate::store::Store;
    use crate::tools::{SubagentMode, SubagentRequest, SubagentRunner};

    let ws = temp_ws("core_subagent_instructions");
    let store_dir = ws.join("store");
    let home_dir = ws.join("home");
    fs::create_dir_all(&store_dir).unwrap();
    fs::create_dir_all(home_dir.join("prompts")).unwrap();

    let store = Store::open(&store_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "ws-sub".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                title: Some("sub-test".into()),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let session_bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&session_bus),
        global_bus,
    ));

    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_c = Arc::clone(&captured);
    let backend_factory: crate::core::orchestrator::BackendFactory = Arc::new(move |_spec| {
        struct CapturingBackend {
            shared: Arc<Mutex<Vec<String>>>,
        }
        impl AgentBackend for CapturingBackend {
            fn ask_step(
                &mut self,
                prompt: &str,
                _is_first_step: bool,
                _on_chunk: &mut dyn FnMut(&str),
            ) -> Result<String, String> {
                self.shared.lock().unwrap().push(prompt.to_owned());
                Ok("Summary: ok".into())
            }
        }
        Ok(Box::new(CapturingBackend {
            shared: Arc::clone(&captured_c),
        }))
    });

    let runner = CoreSubagentRunner {
        store: store.clone(),
        gate,
        session_bus,
        backend_factory,
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.path.clone(),
        volvoxcode_home: Some(home_dir.clone()),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };

    // Seed global AGENTS.md under volvoxcode_home to verify child subagents inherit it like parent.
    fs::write(home_dir.join("AGENTS.md"), "Global home rule for workers.").unwrap();

    // 1. Explore mode without custom subagent.md injects EXPLORE_SUBAGENT_INSTRUCTIONS,
    // global AGENTS.md, exposes read_file, and excludes edit_file, run_shell, ask_user, and spawn_agent.
    let explore_out = runner
        .run(
            SubagentRequest {
                task: "Inspect workspace structure".into(),
                label: "Explore".into(),
                mode: SubagentMode::Explore,
                max_steps: 8,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        explore_out.summary.starts_with("[subagent_id: sub_")
            && explore_out
                .summary
                .contains("mode: explore | status: completed")
            && explore_out.summary.ends_with("Summary: ok"),
        "unexpected explore summary: {}",
        explore_out.summary
    );
    {
        let prompts = captured.lock().unwrap();
        let p = prompts.last().expect("explore prompt captured");
        assert!(
            p.contains("Global home rule for workers."),
            "explore worker must inherit <volvoxcode_home>/AGENTS.md: {p}"
        );
        assert!(
            p.contains("[PROJECT_INSTRUCTIONS source=\"subagent:explore\"]")
                && p.contains(crate::agent::prompts::EXPLORE_SUBAGENT_INSTRUCTIONS),
            "explore worker must receive EXPLORE_SUBAGENT_INSTRUCTIONS: {p}"
        );
        assert!(!p.contains("subagent:verify"));
        assert!(p.contains("- read_file("));
        assert!(p.contains("- web_fetch("));
        assert!(p.contains("- browser_fetch("));
        assert!(
            !p.contains("- browser_control("),
            "explore worker must exclude stateful browser_control: {p}"
        );
        assert!(!p.contains("- edit_file("));
        assert!(!p.contains("- run_shell("));
        assert!(!p.contains("- spawn_agent("));
        assert!(!p.contains("- ask_user("));
    }

    // 2. Verify mode without custom subagent.md injects VERIFY_SUBAGENT_INSTRUCTIONS.
    let verify_default_out = runner
        .run(
            SubagentRequest {
                task: "Run tests without custom subagent.md".into(),
                label: "VerifyDefault".into(),
                mode: SubagentMode::Verify,
                max_steps: 8,
                scope: None,
                parent_call_id: Some("s1_c1".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        verify_default_out.summary.starts_with("[subagent_id: sub_")
            && verify_default_out
                .summary
                .contains("mode: verify | status: completed")
            && verify_default_out.summary.ends_with("Summary: ok"),
        "unexpected verify summary: {}",
        verify_default_out.summary
    );
    {
        let prompts = captured.lock().unwrap();
        let p = prompts.last().expect("verify default prompt captured");
        assert!(p.contains(VERIFY_SUBAGENT_INSTRUCTIONS));
        assert!(!p.contains(crate::agent::prompts::EXPLORE_SUBAGENT_INSTRUCTIONS));
    }

    // 3. Verify mode with custom subagent.md injects both custom subagent.md and
    // VERIFY_SUBAGENT_INSTRUCTIONS, exposes run_shell, and excludes edit_file/spawn_agent/ask_user.
    fs::write(
        home_dir.join("prompts/subagent.md"),
        "Custom subagent summary directive.",
    )
    .unwrap();
    let verify_out = runner
        .run(
            SubagentRequest {
                task: "Run cargo test and summarize failures".into(),
                label: "Verify".into(),
                mode: SubagentMode::Verify,
                max_steps: 8,
                scope: None,
                parent_call_id: Some("s1_c2".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        verify_out.summary.starts_with("[subagent_id: sub_")
            && verify_out
                .summary
                .contains("mode: verify | status: completed")
            && verify_out.summary.ends_with("Summary: ok"),
        "unexpected verify summary: {}",
        verify_out.summary
    );
    {
        let prompts = captured.lock().unwrap();
        let p = prompts.last().expect("verify prompt captured");
        assert!(
            p.contains("Custom subagent summary directive."),
            "verify worker must receive custom subagent.md: {p}"
        );
        assert!(
            p.contains("[PROJECT_INSTRUCTIONS source=\"subagent:verify\"]")
                && p.contains(VERIFY_SUBAGENT_INSTRUCTIONS),
            "verify worker must receive VERIFY_SUBAGENT_INSTRUCTIONS: {p}"
        );
        assert!(p.contains("- read_file("));
        assert!(p.contains("- run_shell("));
        assert!(!p.contains("- edit_file("));
        assert!(!p.contains("- write_file("));
        assert!(!p.contains("- spawn_agent("));
        assert!(!p.contains("- ask_user("));
    }
}

#[test]
fn core_subagent_runner_routes_by_mode_prevents_model_leak_and_falls_back() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::CoreSubagentRunner;
    use crate::domain::ServiceError;
    use crate::rpc::pb;
    use crate::store::{Store, SubagentConfig};
    use crate::tools::{SubagentMode, SubagentRequest, SubagentRunner};

    struct OkBackend;
    impl AgentBackend for OkBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            Ok("ok".into())
        }
    }

    struct RuntimeFailBackend;
    impl AgentBackend for RuntimeFailBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            Err("429 quota exceeded on first turn".into())
        }
    }

    let ws = temp_ws("subagent_routing_test");
    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "test-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();

    // Seed saved default model for `gemini-saved` in settings.json.
    store
        .put(
            "ui",
            "model_selection",
            "gemini-saved",
            &serde_json::json!({"model": "gemini-2.5-flash", "thinking": "low"}),
        )
        .unwrap();

    // Configure per-mode routes:
    // - explore -> gemini-saved (model/thinking omitted -> must load saved preference, NEVER inherit Claude)
    // - review  -> other-acct (no saved preference -> model=None, NEVER inherit Claude)
    // - verify  -> broken-acct (simulated backend failure -> fallback_to_parent)
    // - edit    -> omitted (inherit parent)
    let mut cfg = SubagentConfig::default();
    cfg.set_mode_route(
        SubagentMode::Explore,
        Some("gemini-saved".into()),
        None,
        None,
    );
    cfg.set_mode_route(SubagentMode::Review, Some("other-acct".into()), None, None);
    cfg.set_mode_route(
        SubagentMode::Verify,
        Some("broken-acct".into()),
        Some("broken-model".into()),
        None,
    );
    store.set_subagent_config(&cfg).unwrap();

    let seen_specs: Arc<Mutex<Vec<pb::ModelSelection>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = Arc::clone(&seen_specs);
    let backend_factory: crate::core::orchestrator::BackendFactory =
        Arc::new(move |spec: &RunBackendSpec| {
            let sel = spec.model_selection.clone().unwrap_or_default();
            seen_clone.lock().unwrap().push(sel.clone());
            if sel.account_id == "broken-acct" {
                return Err(ServiceError::invalid("account quota exhausted"));
            }
            if sel.account_id == "runtime-fail-acct" {
                return Ok(Box::new(RuntimeFailBackend));
            }
            Ok(Box::new(OkBackend))
        });

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();

    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let mut sub_rx = bus
        .subscribe(pb::SubscribeSessionRequest {
            session_id: session.id.clone(),
            include_ephemeral: true,
            ..Default::default()
        })
        .unwrap();

    let parent_model = pb::ModelSelection {
        account_id: "claude-main".into(),
        model: Some("claude-opus-4".into()),
        thinking: Some("high".into()),
    };
    let runner = CoreSubagentRunner {
        store: store.clone(),
        gate,
        session_bus: Arc::clone(&bus),
        backend_factory,
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: Some(parent_model.clone()),
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };

    // 1. Explore routes to gemini-saved, uses saved model/thinking, and NEVER inherits parent Claude model.
    runner
        .run(
            SubagentRequest {
                task: "Explore".into(),
                label: "Explore".into(),
                mode: SubagentMode::Explore,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(
        seen_specs.lock().unwrap().last().unwrap(),
        &pb::ModelSelection {
            account_id: "gemini-saved".into(),
            model: Some("gemini-2.5-flash".into()),
            thinking: Some("low".into()),
        }
    );

    // 2. Review routes to other-acct (no saved model) -> model=None (never leaks parent's claude-opus-4).
    runner
        .run(
            SubagentRequest {
                task: "Review".into(),
                label: "Review".into(),
                mode: SubagentMode::Review,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c1".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(
        seen_specs.lock().unwrap().last().unwrap(),
        &pb::ModelSelection {
            account_id: "other-acct".into(),
            model: None,
            thinking: None,
        }
    );

    // 3. Edit route is omitted -> inherits parent model cleanly.
    runner
        .run(
            SubagentRequest {
                task: "Edit".into(),
                label: "Edit".into(),
                mode: SubagentMode::Edit,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c2".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert_eq!(seen_specs.lock().unwrap().last().unwrap(), &parent_model);

    // 4. Verify routes to broken-acct -> fails -> fallback_to_parent=true retries parent once
    // and emits SubagentStatus with Fallback phase and exact `parent_call_id`.
    runner
        .run(
            SubagentRequest {
                task: "Verify".into(),
                label: "Verify".into(),
                mode: SubagentMode::Verify,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c3".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    {
        let specs = seen_specs.lock().unwrap();
        let n = specs.len();
        assert_eq!(specs[n - 2].account_id, "broken-acct");
        assert_eq!(specs[n - 1], parent_model);
    }
    let saw_fallback_progress = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while let Ok(Some(Ok(ev))) = tokio::time::timeout_at(deadline, sub_rx.recv()).await {
            if let Some(pb::session_event::Payload::SubagentStatus(s)) = ev.payload {
                if s.phase == pb::SubagentPhase::Fallback as i32
                    && s.parent_call_id == "s1_c3"
                    && s.detail.as_deref().is_some_and(|d| !d.is_empty())
                {
                    return true;
                }
            }
        }
        false
    });
    assert!(
        saw_fallback_progress,
        "fallback_to_parent must report Fallback phase and parent_call_id in SubagentStatus"
    );

    // 5. Runtime first-turn failure (factory returned Ok, ask_step failed before any tool call)
    // also falls back to parent once and emits `phase="fallback"` with `fallback→parent`.
    let mut rt_fail_routes = store.get_subagent_config().unwrap();
    rt_fail_routes.set_mode_route(
        SubagentMode::Verify,
        Some("runtime-fail-acct".into()),
        Some("remote-model".into()),
        None,
    );
    store.set_subagent_config(&rt_fail_routes).unwrap();
    runner
        .run(
            SubagentRequest {
                task: "VerifyRuntimeFail".into(),
                label: "VerifyRuntimeFail".into(),
                mode: SubagentMode::Verify,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c4".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    {
        let specs = seen_specs.lock().unwrap();
        let n = specs.len();
        assert_eq!(specs[n - 2].account_id, "runtime-fail-acct");
        assert_eq!(specs[n - 1], parent_model);
    }
    let saw_runtime_fallback = rt.block_on(async {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while let Ok(Some(Ok(ev))) = tokio::time::timeout_at(deadline, sub_rx.recv()).await {
            if let Some(pb::session_event::Payload::SubagentStatus(s)) = ev.payload {
                if s.phase == pb::SubagentPhase::Fallback as i32
                    && s.parent_call_id == "s1_c4"
                    && s.detail
                        .as_deref()
                        .is_some_and(|d| d.contains("429 quota exceeded"))
                {
                    return true;
                }
            }
        }
        false
    });
    assert!(
        saw_runtime_fallback,
        "runtime first-turn failure must emit Fallback phase with failure reason in SubagentStatus"
    );

    // 6. With fallback_to_parent=false, broken-acct fails immediately without falling back.
    let mut no_fb = store.get_subagent_config().unwrap();
    no_fb.set_mode_route(
        SubagentMode::Verify,
        Some("broken-acct".into()),
        Some("broken-model".into()),
        None,
    );
    no_fb.fallback_to_parent = false;
    store.set_subagent_config(&no_fb).unwrap();
    let err = runner
        .run(
            SubagentRequest {
                task: "VerifyStrict".into(),
                label: "VerifyStrict".into(),
                mode: SubagentMode::Verify,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s1_c5".into()),
            },
            &CancelToken::default(),
        )
        .unwrap_err();
    assert!(err.to_string().contains("account quota exhausted"));
}

#[test]
fn subagent_grace_synthesis_turn_and_write_scope_jail_enforced() {
    use crate::agent::sandbox::{
        ExecutionPolicy, LivePolicy, PathAccessMode, PathAccessVerdict, WorkspaceJail,
    };
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::CoreSubagentRunner;
    use crate::rpc::pb;
    use crate::store::Store;
    use crate::tools::{SubagentMode, SubagentRequest, SubagentRunner};

    let ws = temp_ws("subagent_grace_scope_test");
    fs::create_dir_all(ws.join("frontend")).unwrap();
    fs::create_dir_all(ws.join("backend")).unwrap();
    fs::write(ws.join("frontend/app.ts"), "export const x = 1;\n").unwrap();
    fs::write(ws.join("backend/lib.rs"), "pub fn f() {}\n").unwrap();

    // 1. WorkspaceJail enforces `write_scope` even under --yolo / WorkspaceWrite.
    let jail = WorkspaceJail::new(
        &ws,
        LivePolicy::new(ExecutionPolicy::default_coding()),
        None,
        None,
    )
    .unwrap()
    .with_write_scope(Some(vec![PathBuf::from("frontend")]));
    assert!(matches!(
        jail.authorize_path("frontend/app.ts", PathAccessMode::Write),
        PathAccessVerdict::Allowed(_)
    ));
    assert!(matches!(
        jail.authorize_path("backend/lib.rs", PathAccessMode::Write),
        PathAccessVerdict::DeniedHard { .. }
    ));
    assert!(matches!(
        jail.authorize_path("backend/lib.rs", PathAccessMode::Read),
        PathAccessVerdict::Allowed(_)
    ));

    // 2. Grace Synthesis Turn: when subagent uses tools through max_steps=1, engine executes
    // one final tool-disabled synthesis turn and CoreSubagentRunner prepends the limit header.
    struct AlwaysToolUntilSynthesisBackend {
        calls: usize,
    }
    impl AgentBackend for AlwaysToolUntilSynthesisBackend {
        fn ask_step(
            &mut self,
            prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.calls += 1;
            if prompt.contains("Step budget reached. Do not emit any tool calls.") {
                Ok("Synthesized findings: frontend/app.ts:1 defines x = 1.".into())
            } else {
                Ok(r#"```json
{"tool_calls": [{"tool": "read_file", "args": {"path": "frontend/app.ts"}}]}
```"#
                    .into())
            }
        }
    }

    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "grace-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let runner = CoreSubagentRunner {
        store: store.clone(),
        gate,
        session_bus: Arc::clone(&bus),
        backend_factory: Arc::new(|_spec: &RunBackendSpec| {
            Ok(Box::new(AlwaysToolUntilSynthesisBackend { calls: 0 }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };

    let out = runner
        .run(
            SubagentRequest {
                task: "Inspect frontend".into(),
                label: "Grace".into(),
                mode: SubagentMode::Explore,
                max_steps: 1,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        out.summary.starts_with("[subagent_id: sub_")
            && out.summary.contains("mode: explore | status: max_steps"),
        "expected max_steps meta header: {}",
        out.summary
    );
    assert!(
        out.summary
            .contains("Synthesized findings: frontend/app.ts:1 defines x = 1."),
        "expected synthesized findings: {}",
        out.summary
    );

    // 3. Shell-side workspace mutation detection:
    //    - `edit` detects files modified outside edit_file/write_file (e.g. via shell/codegen)
    //      and reports them in `files_changed` so parent `read_file` cache invalidates.
    //    - `verify` detects shell-mutated files, reports them in `files_changed`, AND prepends
    //      `[WARNING: verify subagent modified workspace files via shell: ...]`.
    let mut_ws = ws.clone();
    struct MutatingBackend {
        target: PathBuf,
        content: String,
    }
    impl AgentBackend for MutatingBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            fs::write(&self.target, &self.content).unwrap();
            Ok("Finished shell check.".into())
        }
    }

    let runner_mut = CoreSubagentRunner {
        store: runner.store.clone(),
        gate: Arc::clone(&runner.gate),
        session_bus: Arc::clone(&runner.session_bus),
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(MutatingBackend {
                target: mut_ws.join("frontend/generated.txt"),
                content: "generated by shell\n".into(),
            }))
        }),
        bridges: None,
        runtime: runner.runtime.clone(),
        workspace: runner.workspace.clone(),
        session: runner.session.clone(),
        profile: runner.profile.clone(),
        parent_model: None,
        parent_policy: runner.parent_policy.clone(),
        workspace_root: ws.clone(),
        volvoxcode_home: runner.volvoxcode_home.clone(),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: runner.run_id.clone(),
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };

    let edit_mut_out = runner_mut
        .run(
            SubagentRequest {
                task: "Run codegen".into(),
                label: "Codegen".into(),
                mode: SubagentMode::Edit,
                max_steps: 4,
                scope: Some(vec![PathBuf::from("frontend")]),
                parent_call_id: Some("s2_c0".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        edit_mut_out
            .files_changed
            .contains(&"frontend/generated.txt".to_owned()),
        "edit subagent must detect shell-created file in files_changed: {:?}",
        edit_mut_out.files_changed
    );

    // Now test verify mode mutating a file via shell: must emit warning + files_changed.
    let mut_ws2 = ws.clone();
    let runner_verify_mut = CoreSubagentRunner {
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(MutatingBackend {
                target: mut_ws2.join("backend/touched.txt"),
                content: "oops\n".into(),
            }))
        }),
        ..runner_mut
    };
    let verify_mut_out = runner_verify_mut
        .run(
            SubagentRequest {
                task: "Run verify".into(),
                label: "VerifyMut".into(),
                mode: SubagentMode::Verify,
                max_steps: 4,
                scope: None,
                parent_call_id: Some("s2_c1".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        verify_mut_out
            .files_changed
            .contains(&"backend/touched.txt".to_owned()),
        "verify subagent must report shell-mutated file in files_changed: {:?}",
        verify_mut_out.files_changed
    );
    assert!(
        verify_mut_out.summary.contains(
            "[WARNING: verify subagent modified workspace files via shell: backend/touched.txt]"
        ),
        "verify subagent must warn when shell mutates workspace files: {}",
        verify_mut_out.summary
    );

    // 4. Out-of-scope shell mutation in `edit` is still reported in `files_changed` so parent
    //    read_cache invalidates.
    let mut_ws3 = ws.clone();
    let runner_out_of_scope = CoreSubagentRunner {
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(MutatingBackend {
                target: mut_ws3.join("backend/shell_side_effect.txt"),
                content: "side effect\n".into(),
            }))
        }),
        ..runner_verify_mut
    };
    let oos_out = runner_out_of_scope
        .run(
            SubagentRequest {
                task: "Run shell".into(),
                label: "OosShell".into(),
                mode: SubagentMode::Edit,
                max_steps: 4,
                scope: Some(vec![PathBuf::from("frontend")]),
                parent_call_id: Some("s2_c2".into()),
            },
            &CancelToken::default(),
        )
        .unwrap();
    assert!(
        oos_out
            .files_changed
            .contains(&"backend/shell_side_effect.txt".to_owned()),
        "out-of-scope shell mutations must still invalidate parent cache: {:?}",
        oos_out.files_changed
    );

    // 5. `summarize_tool_result` produces deterministic 1-line summaries and
    //    `strip_raw_tool_call_blocks` strips raw tool_calls JSON from grace synthesis output.
    assert_eq!(
        crate::agent::events::summarize_tool_result(
            "grep_search",
            &serde_json::json!({"pattern": "TokenExpired", "path": "src/"}),
            true,
            "src/auth.rs:10:TokenExpired\nsrc/rpc.rs:42:TokenExpired",
            18
        ),
        "2 matches in 2 files"
    );
    assert_eq!(
        crate::agent::engine::strip_raw_tool_call_blocks(
            "Found auth flow in src/auth.rs:12.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a\"}}]}\n```"
        ),
        "Found auth flow in src/auth.rs:12."
    );
    assert_eq!(
        crate::agent::engine::strip_raw_tool_call_blocks(
            "{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a\"}}]}"
        ),
        ""
    );

    // 6. Workspace-internal symlink scope prefix resolves canonically in WorkspaceJail.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(ws.join("frontend"), ws.join("fe_link")).unwrap();
        let sym_jail = WorkspaceJail::new(
            &ws,
            LivePolicy::new(ExecutionPolicy::default_coding()),
            None,
            None,
        )
        .unwrap()
        .with_write_scope(Some(vec![PathBuf::from("fe_link")]));
        assert!(matches!(
            sym_jail.authorize_path("fe_link/app.ts", PathAccessMode::Write),
            PathAccessVerdict::Allowed(_)
        ));
        assert!(matches!(
            sym_jail.authorize_path("backend/lib.rs", PathAccessMode::Write),
            PathAccessVerdict::DeniedHard { .. }
        ));

        // 7. Symlink pointing to workspace root (`.`) or protected `.git` must fail-closed
        //    in both `WorkspaceJail::with_write_scope` and `resolve_and_validate_edit_scope`.
        std::os::unix::fs::symlink(&ws, ws.join("root_link")).unwrap();
        fs::create_dir_all(ws.join(".git")).unwrap();
        std::os::unix::fs::symlink(ws.join(".git"), ws.join("git_link")).unwrap();
        let root_link_jail = WorkspaceJail::new(
            &ws,
            LivePolicy::new(ExecutionPolicy::default_coding()),
            None,
            None,
        )
        .unwrap()
        .with_write_scope(Some(vec![PathBuf::from("root_link")]));
        assert!(matches!(
            root_link_jail.authorize_path("frontend/app.ts", PathAccessMode::Write),
            PathAccessVerdict::DeniedHard { .. }
        ));
        assert!(matches!(
            root_link_jail.authorize_path("backend/lib.rs", PathAccessMode::Write),
            PathAccessVerdict::DeniedHard { .. }
        ));
        assert!(
            crate::tools::builtin::delegate::resolve_and_validate_edit_scope(
                &["root_link".to_owned()],
                &ws,
            )
            .is_err()
        );
        assert!(
            crate::tools::builtin::delegate::resolve_and_validate_edit_scope(
                &["git_link".to_owned()],
                &ws,
            )
            .is_err()
        );
    }
}

#[test]
fn subagent_review_fixes_grace_native_tools_thinking_git_subdir_and_err_cache() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::{
        diff_workspace_snapshots, resolve_subagent_model, take_workspace_snapshot,
        CoreSubagentRunner,
    };
    use crate::domain::{ToolCall, ToolChoice};
    use crate::rpc::pb;
    use crate::store::{Store, SubagentConfig};
    use crate::tools::{SubagentMode, SubagentRequest, SubagentRunner};

    let ws = temp_ws("subagent_review_fixes");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/a.rs"), "pub fn a() {}\n").unwrap();

    // 1. Grace Synthesis Turn with `native_tools == true`:
    //    must keep `tools` non-empty and set `tool_choice == ToolChoice::None`.
    struct NativeToolsGraceBackend {
        saw_synth_tools_non_empty: Arc<Mutex<bool>>,
        saw_synth_tool_choice_none: Arc<Mutex<bool>>,
        fail_synthesis: bool,
        calls: usize,
    }
    impl AgentBackend for NativeToolsGraceBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!("native_tools uses ask_structured")
        }
        fn ask_structured(
            &mut self,
            req: &AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<AgentStepResponse, String> {
            self.calls += 1;
            if self.calls == 1 {
                assert_eq!(req.tool_choice, ToolChoice::Auto);
                assert!(!req.tools.is_empty());
                Ok(AgentStepResponse {
                    text: "```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/a.rs\"}}]}\n```".into(),
                    tool_calls: vec![ToolCall {
                        kind: Default::default(),
                        id: "tc_1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "src/a.rs"}),
                    }],
                    ..Default::default()
                })
            } else {
                *self.saw_synth_tools_non_empty.lock().unwrap() = !req.tools.is_empty();
                *self.saw_synth_tool_choice_none.lock().unwrap() =
                    req.tool_choice == ToolChoice::None;
                if self.fail_synthesis {
                    Err("provider 500".into())
                } else {
                    Ok(AgentStepResponse {
                        text: "Native synthesis complete.".into(),
                        ..Default::default()
                    })
                }
            }
        }
    }

    let saw_tools = Arc::new(Mutex::new(false));
    let saw_none = Arc::new(Mutex::new(false));
    let mut agent_cfg = cfg(&ws);
    agent_cfg.max_steps = 1;
    agent_cfg.synthesize_on_stop = true;
    let mut agent = CodingAgent::new(
        NativeToolsGraceBackend {
            saw_synth_tools_non_empty: Arc::clone(&saw_tools),
            saw_synth_tool_choice_none: Arc::clone(&saw_none),
            fail_synthesis: false,
            calls: 0,
        },
        agent_cfg.clone(),
    );
    let res = agent.run("inspect", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::MaxSteps);
    assert!(
        *saw_tools.lock().unwrap(),
        "grace synthesis must keep tools non-empty for native_tools"
    );
    assert!(
        *saw_none.lock().unwrap(),
        "grace synthesis must pass ToolChoice::None for native_tools"
    );
    assert_eq!(res.final_response, "Native synthesis complete.");

    // Grace synthesis `Err` branch must strip raw tool_calls JSON from `last_response`.
    let mut agent_err = CodingAgent::new(
        NativeToolsGraceBackend {
            saw_synth_tools_non_empty: Arc::new(Mutex::new(false)),
            saw_synth_tool_choice_none: Arc::new(Mutex::new(false)),
            fail_synthesis: true,
            calls: 0,
        },
        agent_cfg,
    );
    let res_err = agent_err.run("inspect", &RunControl::default()).unwrap();
    assert!(
        !res_err.final_response.contains("\"tool_calls\""),
        "failed grace synthesis must strip raw tool_calls JSON: {}",
        res_err.final_response
    );

    // 2. `resolve_subagent_model` must not leak parent/saved thinking when switching models.
    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    store
        .put(
            "ui",
            "model_selection",
            "other-acct",
            &serde_json::json!({"model": "pro-model", "thinking": "high"}),
        )
        .unwrap();
    let parent_sel = pb::ModelSelection {
        account_id: "claude-api".into(),
        model: Some("claude-opus-4-6".into()),
        thinking: Some("high".into()),
    };
    let mut routes = SubagentConfig::default();
    routes.set_mode_route(
        SubagentMode::Explore,
        Some("claude-api".into()),
        Some("claude-haiku-4-5".into()),
        None,
    );
    let resolved_same_acct =
        resolve_subagent_model(&store, Some(&parent_sel), &routes, SubagentMode::Explore);
    assert_eq!(
        resolved_same_acct.model.as_deref(),
        Some("claude-haiku-4-5")
    );
    assert_eq!(
        resolved_same_acct.thinking, None,
        "switching model on same account must not inherit parent thinking"
    );

    routes.set_mode_route(
        SubagentMode::Review,
        Some("other-acct".into()),
        Some("fast-model".into()),
        None,
    );
    let resolved_other_acct =
        resolve_subagent_model(&store, Some(&parent_sel), &routes, SubagentMode::Review);
    assert_eq!(resolved_other_acct.model.as_deref(), Some("fast-model"));
    assert_eq!(
        resolved_other_acct.thinking, None,
        "switching model on another account must not inherit saved_model thinking"
    );

    // 3. Git subdirectory workspace snapshot strips `--show-prefix`, ignores sibling dirs,
    //    and captures both old and new paths on `git mv`.
    let repo = temp_ws("subagent_git_subdir");
    let subpkg = repo.join("crates/tui");
    let sibling = repo.join("crates/other");
    fs::create_dir_all(&subpkg).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(subpkg.join("old.rs"), "pub fn old() {}\n").unwrap();
    fs::write(sibling.join("sib.rs"), "pub fn sib() {}\n").unwrap();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init", "-q"]);
    run_git(&["add", "."]);
    run_git(&["commit", "-q", "-m", "init"]);

    let before = take_workspace_snapshot(&subpkg);
    // Modify sibling outside workspace (must be ignored) and rename inside workspace.
    fs::write(sibling.join("sib.rs"), "pub fn sib_changed() {}\n").unwrap();
    run_git(&["mv", "crates/tui/old.rs", "crates/tui/new.rs"]);
    let after = take_workspace_snapshot(&subpkg);
    let diff = diff_workspace_snapshots(&before, &after);
    assert!(
        diff.contains(&"old.rs".to_owned()) && diff.contains(&"new.rs".to_owned()),
        "git subdir rename must report workspace-relative old and new paths: {diff:?}"
    );
    assert!(
        !diff
            .iter()
            .any(|p| p.contains("sib.rs") || p.starts_with("crates/")),
        "git subdir diff must not include sibling paths or repo-root prefixes: {diff:?}"
    );

    // 4. Failed `edit` subagent still invokes `on_files_changed` so parent `read_cache` invalidates.
    struct MutateThenFailBackend {
        target: PathBuf,
    }
    impl AgentBackend for MutateThenFailBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            fs::write(&self.target, "dirty before failure\n").unwrap();
            Err("backend blew up after write".into())
        }
    }

    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "err-cache-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let target_file = ws.join("src/a.rs");
    let runner_err = CoreSubagentRunner {
        store,
        gate,
        session_bus: bus,
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(MutateThenFailBackend {
                target: target_file.clone(),
            }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };
    let notified = Arc::new(Mutex::new(Vec::<String>::new()));
    let notified_cb = Arc::clone(&notified);
    let err_res = runner_err.run_with_change_sink(
        SubagentRequest {
            task: "edit then fail".into(),
            label: "FailEdit".into(),
            mode: SubagentMode::Edit,
            max_steps: 4,
            scope: None,
            parent_call_id: Some("s3_c0".into()),
        },
        &CancelToken::default(),
        &move |files| {
            notified_cb.lock().unwrap().extend(files.iter().cloned());
        },
    );
    assert!(err_res.is_err());
    assert!(
        notified.lock().unwrap().contains(&"src/a.rs".to_owned()),
        "failed edit subagent must still notify parent cache of mutated files: {:?}",
        *notified.lock().unwrap()
    );
}

#[test]
fn subagent_wall_clock_timeout_returns_partial_findings_without_cancelling_parent() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::CoreSubagentRunner;
    use crate::rpc::pb;
    use crate::store::Store;
    use crate::tools::{SubagentMode, SubagentRequest};

    struct SlowStep2Backend {
        calls: usize,
        cancel: Option<CancelToken>,
    }
    impl AgentBackend for SlowStep2Backend {
        fn set_cancel(&mut self, cancel: CancelToken) {
            self.cancel = Some(cancel);
        }

        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.calls += 1;
            if self.calls == 1 {
                Ok(
                    "Found partial clue in src/lib.rs\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/lib.rs\"}}]}\n```"
                        .into(),
                )
            } else {
                // Deterministically wait until the wall-clock watchdog cancels `child_cancel`.
                if let Some(cancel) = &self.cancel {
                    let _ = cancel.sleep_or_cancelled(std::time::Duration::from_secs(5));
                }
                Err("cancelled".into())
            }
        }
    }

    let ws = temp_ws("subagent_timeout_test");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(ws.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();

    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "timeout-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();

    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let runner = CoreSubagentRunner {
        store: store.clone(),
        gate,
        session_bus: Arc::clone(&bus),
        backend_factory: Arc::new(|_spec: &RunBackendSpec| {
            Ok(Box::new(SlowStep2Backend {
                calls: 0,
                cancel: None,
            }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(crate::core::subagent::SubagentRegistry::new()),
    };

    let parent_cancel = CancelToken::new();
    let out = runner
        .run_with_limits(
            SubagentRequest {
                task: "Inspect lib.rs".into(),
                label: "Slow".into(),
                mode: SubagentMode::Explore,
                max_steps: 16,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &parent_cancel,
            crate::store::ResolvedSubagentLimits {
                max_steps: 16,
                idle_timeout_secs: 1,
                grace_timeout_secs: 0,
                stuck_repeat_limit: 4,
                stuck_error_limit: 5,
                retention_secs: 1800,
            },
            &|_| {},
        )
        .unwrap();

    assert!(
        !parent_cancel.is_cancelled(),
        "subagent idle timeout must not cancel parent CancelToken"
    );
    assert!(
        out.summary.contains("status: idle_timeout"),
        "expected idle_timeout status header, got: {}",
        out.summary
    );
    assert!(
        out.summary.contains("Found partial clue in src/lib.rs"),
        "expected partial findings from completed step 1, got: {}",
        out.summary
    );
    assert!(
        !out.summary.contains("\"tool_calls\""),
        "raw tool_calls JSON must be stripped from timeout summary, got: {}",
        out.summary
    );
    let trace = out.trace.expect("subagent trace present");
    assert_eq!(trace.final_status, "idle_timeout");
    assert_eq!(trace.steps_used, 1);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn activity_watchdog_resets_on_progress_ignores_prefill_and_pauses_on_approvals() {
    use crate::core::subagent::ActivityWatchdog;
    let wd = ActivityWatchdog::new();
    std::thread::sleep(std::time::Duration::from_millis(45));
    // Local prefill heartbeat must NOT reset idle timer.
    wd.on_browser_stage("prefill");
    assert!(wd.is_idle(30), "prefill heartbeat must not reset watchdog");

    // Genuine progress resets idle timer.
    wd.touch();
    assert!(!wd.is_idle(50), "touch() must reset idle timer");

    // DOM stage transition resets once, repeated same stage does NOT reset.
    std::thread::sleep(std::time::Duration::from_millis(45));
    wd.on_browser_stage("thinking");
    assert!(!wd.is_idle(40));
    std::thread::sleep(std::time::Duration::from_millis(45));
    wd.on_browser_stage("thinking");
    assert!(
        wd.is_idle(30),
        "duplicate DOM stage must not reset watchdog"
    );

    // Approval pause freezes idle detection and resume touches on exit.
    wd.pause_approval();
    assert!(wd.is_paused());
    assert!(!wd.is_idle(1), "paused approval must never fire idle");
    wd.resume_approval();
    assert!(!wd.is_paused());
    assert!(
        !wd.is_idle(50),
        "resume_approval must touch() when unpaused"
    );

    // Tool execution pause freezes idle detection as well.
    wd.enter_tool_exec();
    assert!(!wd.is_idle(1));
    wd.exit_tool_exec();
    assert!(!wd.is_idle(50));
}

#[test]
fn stuck_detector_stops_on_repeated_calls_and_consecutive_errors_with_grace_synthesis() {
    let ws = temp_ws("stuck_detector_test");
    fs::write(ws.join("a.txt"), "hello\n").unwrap();

    // 1. Repeated identical tool calls -> AgentStatus::Stuck + Grace Synthesis.
    struct RepeatingBackend {
        calls: usize,
        saw_synth_prompt: Arc<Mutex<bool>>,
    }
    impl AgentBackend for RepeatingBackend {
        fn ask_step(
            &mut self,
            prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.calls += 1;
            if prompt.contains("loop appears stuck") {
                *self.saw_synth_prompt.lock().unwrap() = true;
                return Ok("Synthesized after repeat stuck.".into());
            }
            Ok(
                "```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```"
                    .into(),
            )
        }
    }

    let saw_synth = Arc::new(Mutex::new(false));
    let mut c = cfg(&ws);
    c.max_steps = 10;
    c.stuck_repeat_limit = Some(3);
    c.synthesize_on_stop = true;
    c.grace_timeout = std::time::Duration::from_secs(5);
    let mut agent = CodingAgent::new(
        RepeatingBackend {
            calls: 0,
            saw_synth_prompt: Arc::clone(&saw_synth),
        },
        c,
    );
    let res = agent.run("read a.txt", &RunControl::default()).unwrap();
    assert_eq!(res.status, AgentStatus::Stuck);
    assert!(*saw_synth.lock().unwrap());
    assert_eq!(res.final_response, "Synthesized after repeat stuck.");
    assert!(res
        .stop_detail
        .as_deref()
        .is_some_and(|d| d.contains("repeated identical tool calls 3 times")));

    // 2. Consecutive all-failing tool steps -> AgentStatus::Stuck + Grace Synthesis.
    struct FailingCallsBackend {
        calls: usize,
    }
    impl AgentBackend for FailingCallsBackend {
        fn ask_step(
            &mut self,
            prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.calls += 1;
            if prompt.contains("loop appears stuck") {
                return Ok("Synthesized after consecutive errors.".into());
            }
            Ok(format!(
                "```json\n{{\"tool_calls\":[{{\"tool\":\"read_file\",\"args\":{{\"path\":\"missing_{}.txt\"}}}}]}}\n```",
                self.calls
            ))
        }
    }
    let mut c2 = cfg(&ws);
    c2.max_steps = 10;
    c2.stuck_error_limit = Some(2);
    c2.synthesize_on_stop = true;
    c2.grace_timeout = std::time::Duration::from_secs(5);
    let mut agent2 = CodingAgent::new(FailingCallsBackend { calls: 0 }, c2);
    let res2 = agent2.run("read missing", &RunControl::default()).unwrap();
    assert_eq!(res2.status, AgentStatus::Stuck);
    assert_eq!(res2.final_response, "Synthesized after consecutive errors.");
    assert!(res2
        .stop_detail
        .as_deref()
        .is_some_and(|d| d.contains("2 consecutive failing tool steps")));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn idle_timeout_runs_grace_synthesis_and_falls_back_to_observations() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::{CoreSubagentRunner, SubagentRegistry};
    use crate::rpc::pb;
    use crate::store::{ResolvedSubagentLimits, Store};
    use crate::tools::{SubagentMode, SubagentRequest};

    struct IdleThenSynthesizeBackend {
        calls: usize,
        cancel: Option<CancelToken>,
        synth_ok: bool,
    }
    impl AgentBackend for IdleThenSynthesizeBackend {
        fn set_cancel(&mut self, cancel: CancelToken) {
            self.cancel = Some(cancel);
        }
        fn ask_step(
            &mut self,
            prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.calls += 1;
            if prompt.contains("timed out due to inactivity") {
                if self.synth_ok {
                    return Ok("Grace synthesis recovered step 1 findings.".into());
                } else {
                    return Err("synthesis backend error".into());
                }
            }
            if self.calls == 1 {
                // Tool-call only response (no prose) so fallback must extract observations!
                Ok(
                    "```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/lib.rs\"}}]}\n```"
                        .into(),
                )
            } else {
                if let Some(c) = &self.cancel {
                    let _ = c.sleep_or_cancelled(std::time::Duration::from_secs(5));
                }
                Err("step idle cancelled".into())
            }
        }
    }

    let ws = temp_ws("idle_grace_test");
    fs::create_dir_all(ws.join("src")).unwrap();
    fs::write(
        ws.join("src/lib.rs"),
        "pub fn secret_clue() -> u32 { 42 }\n",
    )
    .unwrap();
    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "idle-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));

    let make_runner = |synth_ok: bool| CoreSubagentRunner {
        store: store.clone(),
        gate: Arc::clone(&gate),
        session_bus: Arc::clone(&bus),
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(IdleThenSynthesizeBackend {
                calls: 0,
                cancel: None,
                synth_ok,
            }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace: workspace.clone(),
        session: session.clone(),
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir.clone()),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id.clone(),
        subagent_registry: Arc::new(SubagentRegistry::new()),
    };

    let limits = ResolvedSubagentLimits {
        max_steps: 10,
        idle_timeout_secs: 1,
        grace_timeout_secs: 5,
        stuck_repeat_limit: 4,
        stuck_error_limit: 5,
        retention_secs: 1800,
    };

    // Case A: IdleTimeout -> Grace Synthesis succeeds.
    let out_ok = make_runner(true)
        .run_with_limits(
            SubagentRequest {
                task: "Read lib.rs".into(),
                label: "IdleSynthOk".into(),
                mode: SubagentMode::Explore,
                max_steps: 10,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &CancelToken::new(),
            limits,
            &|_| {},
        )
        .unwrap();
    assert!(out_ok.summary.contains("status: idle_timeout"));
    assert!(out_ok
        .summary
        .contains("Grace synthesis recovered step 1 findings."));
    assert!(out_ok.summary.contains("resume_agent(agent_id="));

    // Case B: IdleTimeout -> Grace Synthesis fails -> observation fallback preserves read_file output.
    let out_fb = make_runner(false)
        .run_with_limits(
            SubagentRequest {
                task: "Read lib.rs".into(),
                label: "IdleSynthFail".into(),
                mode: SubagentMode::Explore,
                max_steps: 10,
                scope: None,
                parent_call_id: Some("s1_c1".into()),
            },
            &CancelToken::new(),
            limits,
            &|_| {},
        )
        .unwrap();
    assert!(out_fb.summary.contains("status: idle_timeout"));
    assert!(
        out_fb.summary.contains("secret_clue"),
        "observation fallback must preserve read_file output: {}",
        out_fb.summary
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn resume_agent_preserves_state_enforces_mode_scope_concurrency_session_and_retention() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::{
        CoreSubagentRunner, SubagentRegistry, MAX_SAVED_SUBAGENTS_PER_SESSION,
    };
    use crate::rpc::pb;
    use crate::store::Store;
    use crate::tools::{ResumeSubagentRequest, SubagentMode, SubagentRequest, SubagentRunner};

    // Native-tools backend that verifies resumed calls receive prior msg_history in compacted_messages.
    struct ResumableNativeBackend {
        saw_prior_history: Arc<Mutex<bool>>,
    }
    impl AgentBackend for ResumableNativeBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn ask_structured(
            &mut self,
            req: &crate::agent::backend::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::backend::AgentStepResponse, String> {
            if let Some(hist) = &req.compacted_messages {
                let has_prev = hist.iter().any(|m| {
                    m.blocks.iter().any(|b| match b {
                        crate::domain::Block::Text { text } => text.contains("initial-answer-42"),
                        _ => false,
                    })
                });
                if has_prev {
                    *self.saw_prior_history.lock().unwrap() = true;
                }
                return Ok(crate::agent::backend::AgentStepResponse {
                    text: "resumed-answer-99".into(),
                    ..Default::default()
                });
            }
            Ok(crate::agent::backend::AgentStepResponse {
                text: "initial-answer-42".into(),
                ..Default::default()
            })
        }
    }

    let ws = temp_ws("resume_agent_test");
    let home_dir = ws.join(".volvox_home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "resume-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session_a = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let session_b = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session_a.id, "user", &pb::InputOrigin::default())
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let registry = Arc::new(SubagentRegistry::new());
    let saw_prior = Arc::new(Mutex::new(false));
    let saw_prior_c = Arc::clone(&saw_prior);

    let runner_a = CoreSubagentRunner {
        store: store.clone(),
        gate: Arc::clone(&gate),
        session_bus: Arc::clone(&bus),
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(ResumableNativeBackend {
                saw_prior_history: Arc::clone(&saw_prior_c),
            }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace: workspace.clone(),
        session: session_a.clone(),
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir.clone()),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id.clone(),
        subagent_registry: Arc::clone(&registry),
    };

    // 1. Initial spawn returns deterministic meta header with subagent_id and saves state.
    let out1 = runner_a
        .run(
            SubagentRequest {
                task: "First task".into(),
                label: "ExploreWorker".into(),
                mode: SubagentMode::Explore,
                max_steps: 24,
                scope: None,
                parent_call_id: Some("s1_c0".into()),
            },
            &CancelToken::new(),
        )
        .unwrap();
    let sub_id = out1.trace.as_ref().unwrap().subagent_id.clone();
    assert!(out1.summary.starts_with(&format!(
        "[subagent_id: {sub_id} | mode: explore | status: completed"
    )));
    assert_eq!(
        runner_a.inspect_saved(&sub_id).map(|m| m.mode),
        Some(SubagentMode::Explore)
    );

    // 2. Resume in same session restores msg_history and inherits mode.
    let out2 = runner_a
        .resume_with_change_sink(
            ResumeSubagentRequest {
                agent_id: sub_id.clone(),
                task: "Follow-up task".into(),
                parent_call_id: Some("s2_c0".into()),
            },
            &CancelToken::new(),
            &|_| {},
        )
        .unwrap();
    assert!(
        *saw_prior.lock().unwrap(),
        "resume_agent must inject prior msg_history via compacted_messages"
    );
    assert!(out2.summary.contains("resumed-answer-99"));

    // 3. Cross-session resume MUST be rejected.
    let runner_b = CoreSubagentRunner {
        session: session_b,
        ..runner_a
    };
    let cross_err = runner_b
        .resume_with_change_sink(
            ResumeSubagentRequest {
                agent_id: sub_id.clone(),
                task: "Steal session A worker".into(),
                parent_call_id: None,
            },
            &CancelToken::new(),
            &|_| {},
        )
        .unwrap_err();
    assert!(cross_err.to_string().contains("not found"));

    // 4. Concurrent resume on same ID is blocked while in_flight.
    let _lease = registry
        .acquire_for_resume(&session_a.id, &sub_id, 1800)
        .unwrap();
    let dup_err = registry
        .acquire_for_resume(&session_a.id, &sub_id, 1800)
        .unwrap_err();
    assert!(dup_err.to_string().contains("already running"));
    registry.release_after_resume(&session_a.id, &sub_id, None, 1800);

    // 5. Retention expiration & LRU eviction (MAX_SAVED_SUBAGENTS_PER_SESSION = 16).
    registry.set_last_used_for_test(
        &session_a.id,
        &sub_id,
        std::time::Instant::now() - std::time::Duration::from_secs(120),
    );
    let exp_err = registry
        .acquire_for_resume(&session_a.id, &sub_id, 60)
        .unwrap_err();
    assert!(exp_err.to_string().contains("not found or expired"));

    for i in 0..(MAX_SAVED_SUBAGENTS_PER_SESSION + 4) {
        registry.save(
            crate::core::subagent::SavedSubagent {
                subagent_id: format!("sub_lru_{i}"),
                parent_session_id: session_a.id.clone(),
                mode: SubagentMode::Explore,
                label: format!("w{i}"),
                scope: None,
                model_selection: pb::ModelSelection::default(),
                resume_state: Default::default(),
                total_steps: 1,
                last_used: std::time::Instant::now(),
                retention_secs: 1800,
                in_flight: false,
            },
            1800,
        );
    }
    assert_eq!(
        registry.len_for_session(&session_a.id),
        MAX_SAVED_SUBAGENTS_PER_SESSION
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn resume_agent_approval_auto_approves_readonly_and_fail_closes_mutating_or_unknown() {
    use crate::agent::approval::{LivePolicy, PermissionDecision};
    use crate::agent::sandbox::ExecutionPolicy;
    use crate::tools::SubagentMode;

    let policy = ExecutionPolicy::default_coding();
    let shared = LivePolicy::new(policy);
    shared.set_subagent_lookup(Some(Arc::new(|id: &str| match id {
        "sub_explore" => Some(SubagentMode::Explore),
        "sub_review" => Some(SubagentMode::Review),
        "sub_verify" => Some(SubagentMode::Verify),
        "sub_edit" => Some(SubagentMode::Edit),
        _ => None,
    })));

    let mk = |agent_id: &str| ToolCallRequest {
        call_id: None,
        tool: "resume_agent".into(),
        args: serde_json::json!({"agent_id": agent_id, "task": "continue"}),
    };
    let plan = shared.evaluate_batch(&[
        mk("sub_explore"),
        mk("sub_review"),
        mk("sub_verify"),
        mk("sub_edit"),
        mk("sub_unknown"),
    ]);
    assert_eq!(plan.decisions[0], PermissionDecision::Allow);
    assert_eq!(plan.decisions[1], PermissionDecision::Allow);
    assert_eq!(plan.decisions[2], PermissionDecision::Ask);
    assert_eq!(plan.decisions[3], PermissionDecision::Ask);
    assert_eq!(plan.decisions[4], PermissionDecision::Ask);
}

#[test]
fn grace_synthesis_user_cancel_returns_cancelled_without_final_state() {
    use crate::agent::CancelToken;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CancelDuringSynthBackend {
        calls: AtomicUsize,
        parent_cancel: CancelToken,
        step_cancel: Mutex<CancelToken>,
    }
    impl AgentBackend for CancelDuringSynthBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn set_cancel(&mut self, cancel: CancelToken) {
            *self.step_cancel.lock().unwrap() = cancel;
        }
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_structured(
            &mut self,
            req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(crate::agent::AgentStepResponse {
                    text: String::new(),
                    tool_calls: vec![crate::domain::ToolCall {
                        id: "c1".into(),
                        kind: crate::domain::ToolKind::Function,
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "a.txt"}),
                    }],
                    ..Default::default()
                })
            } else {
                assert_eq!(req.tool_choice, crate::domain::ToolChoice::None);
                // Simulate user pressing Esc during Grace Synthesis.
                self.parent_cancel.cancel();
                Err("cancelled".into())
            }
        }
    }

    let ws = temp_ws("grace-user-cancel");
    fs::write(ws.join("a.txt"), "hello").unwrap();
    let parent_cancel = CancelToken::new();
    let backend = CancelDuringSynthBackend {
        calls: AtomicUsize::new(0),
        parent_cancel: parent_cancel.clone(),
        step_cancel: Mutex::new(CancelToken::new()),
    };
    let mut config = cfg(&ws);
    config.max_steps = 1;
    config.synthesize_on_stop = true;
    config.grace_timeout = Duration::from_secs(5);
    let mut agent = CodingAgent::new(backend, config);
    let control = RunControl {
        cancel: parent_cancel,
        ..RunControl::default()
    };
    let res = agent.run("inspect a.txt", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Cancelled);
    assert!(
        res.final_state.is_none(),
        "user-cancelled grace synthesis must not return resumable final_state"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_transcript_backend_resume_preserves_state() {
    let ws = temp_ws("web-resume");
    fs::write(ws.join("hello.txt"), "hello web").unwrap();

    // Run 1: Web/transcript backend (supports_native_tools() == false) produces final_state.transcript.
    struct WebRun1Backend(usize);
    impl AgentBackend for WebRun1Backend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.0 += 1;
            if self.0 == 1 {
                Ok(r#"```json
{"tool_calls":[{"tool":"read_file","args":{"path":"hello.txt"}}]}
```"#
                    .into())
            } else {
                Ok("First web answer with hello web".into())
            }
        }
    }
    let mut c1 = cfg(&ws);
    c1.max_steps = 4;
    let mut agent1 = CodingAgent::new(WebRun1Backend(0), c1);
    let res1 = agent1
        .run("Read hello.txt", &RunControl::default())
        .unwrap();
    assert_eq!(res1.status, AgentStatus::Completed);
    let saved = res1
        .final_state
        .expect("web backend must snapshot transcript in final_state");
    assert!(saved.transcript.is_some());

    // Run 2: Resume with saved initial_state; verify prompt includes prior transcript and [RESUME_TASK].
    let captured_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_c = Arc::clone(&captured_prompts);
    struct CaptureWebBackend {
        prompts: Arc<Mutex<Vec<String>>>,
    }
    impl AgentBackend for CaptureWebBackend {
        fn ask_step(
            &mut self,
            prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            self.prompts.lock().unwrap().push(prompt.to_owned());
            Ok("Resumed web answer".into())
        }
    }
    let mut c2 = cfg(&ws);
    c2.max_steps = 4;
    c2.initial_state = Some(saved);
    let mut agent2 = CodingAgent::new(
        CaptureWebBackend {
            prompts: captured_c,
        },
        c2,
    );
    let res2 = agent2
        .run("Summarize what you read", &RunControl::default())
        .unwrap();
    assert_eq!(res2.status, AgentStatus::Completed);
    assert_eq!(res2.final_response, "Resumed web answer");
    let prompts = captured_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("First web answer with hello web"));
    assert!(prompts[0].contains("[RESUME_TASK]"));
    assert!(prompts[0].contains("Summarize what you read"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn subagent_registry_expired_entry_hides_from_inspect_and_mode_for() {
    use crate::core::subagent::{SavedSubagent, SubagentRegistry};
    use crate::rpc::pb;
    use crate::tools::SubagentMode;

    let registry = SubagentRegistry::new();
    registry.save(
        SavedSubagent {
            subagent_id: "sub_exp".into(),
            parent_session_id: "ses_1".into(),
            mode: SubagentMode::Explore,
            label: "explorer".into(),
            scope: None,
            model_selection: pb::ModelSelection::default(),
            resume_state: Default::default(),
            total_steps: 2,
            last_used: std::time::Instant::now(),
            retention_secs: 60,
            in_flight: false,
        },
        60,
    );
    assert_eq!(
        registry.mode_for("ses_1", "sub_exp"),
        Some(SubagentMode::Explore)
    );
    assert!(registry.inspect("ses_1", "sub_exp").is_some());

    registry.set_last_used_for_test(
        "ses_1",
        "sub_exp",
        std::time::Instant::now() - Duration::from_secs(120),
    );
    assert_eq!(
        registry.mode_for("ses_1", "sub_exp"),
        None,
        "expired entry must fail-closed in mode_for"
    );
    assert!(
        registry.inspect("ses_1", "sub_exp").is_none(),
        "expired entry must not be visible in inspect"
    );
}

#[test]
fn activity_watchdog_generating_and_step_reset_and_live_stream_survival() {
    use crate::core::subagent::ActivityWatchdog;

    let wd = ActivityWatchdog::new();
    std::thread::sleep(Duration::from_millis(25));
    assert!(wd.is_idle(20));

    // "generating" must refresh activity repeatedly.
    wd.on_browser_stage("generating");
    assert!(!wd.is_idle(20));
    std::thread::sleep(Duration::from_millis(25));
    assert!(wd.is_idle(20));
    wd.on_browser_stage("generating");
    assert!(!wd.is_idle(20));

    // "thinking" triggers on transition, ignores duplicate within same step, then triggers again after reset_dom_stage.
    wd.on_browser_stage("thinking");
    std::thread::sleep(Duration::from_millis(25));
    assert!(wd.is_idle(20));
    wd.on_browser_stage("thinking");
    assert!(
        wd.is_idle(20),
        "duplicate thinking in same step must not reset"
    );
    wd.reset_dom_stage();
    wd.on_browser_stage("thinking");
    assert!(
        !wd.is_idle(20),
        "thinking after StepStarted reset must refresh"
    );
}

#[test]
fn subagent_watchdog_survives_past_idle_timeout_when_stream_alive_and_thoughts_arrive() {
    use crate::agent::sandbox::{ExecutionPolicy, LivePolicy};
    use crate::agent::CancelToken;
    use crate::core::event_bus::{GlobalEventBus, SessionEventBus};
    use crate::core::interaction_gate::InteractionGate;
    use crate::core::orchestrator::RunBackendSpec;
    use crate::core::subagent::{CoreSubagentRunner, SubagentRegistry};
    use crate::rpc::pb;
    use crate::store::{ResolvedSubagentLimits, Store};
    use crate::tools::{SubagentMode, SubagentRequest};

    struct SlowStreamingBackend {
        cancel: Mutex<CancelToken>,
        sink: crate::agent::EventSink,
    }
    impl AgentBackend for SlowStreamingBackend {
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn set_cancel(&mut self, cancel: CancelToken) {
            *self.cancel.lock().unwrap() = cancel;
        }
        fn set_events(&mut self, events: crate::agent::EventSink) {
            self.sink = events;
        }
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_structured(
            &mut self,
            _req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            // Exceed idle_timeout_secs (1s) total wall time while emitting genuine progress every 350ms.
            for i in 0..4 {
                std::thread::sleep(Duration::from_millis(350));
                if self.cancel.lock().unwrap().is_cancelled() {
                    return Err("idle cancelled prematurely".into());
                }
                if i % 2 == 0 {
                    self.sink.emit(AgentEvent::StreamAlive);
                } else {
                    self.sink.emit(AgentEvent::ThoughtDelta {
                        step: 1,
                        block_index: 0,
                        text: "thinking...".into(),
                    });
                }
            }
            Ok(crate::agent::AgentStepResponse {
                text: "survived-past-idle-timeout".into(),
                ..Default::default()
            })
        }
    }

    let ws = temp_ws("wd-live-survive");
    let home_dir = ws.join("home");
    fs::create_dir_all(&home_dir).unwrap();
    let store = Store::open(&home_dir).unwrap();
    let workspace = store
        .create_workspace(pb::CreateWorkspaceRequest {
            name: "wd-ws".into(),
            kind: pb::WorkspaceKind::Coding as i32,
            ..Default::default()
        })
        .unwrap();
    let session = store
        .create_session(
            pb::CreateSessionRequest {
                workspace_id: workspace.id.clone(),
                ..Default::default()
            },
            None,
            None,
        )
        .unwrap();
    let run = store
        .create_run(&session.id, "user", &pb::InputOrigin::default())
        .unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let _rt_guard = rt.enter();
    let bus = Arc::new(SessionEventBus::new(store.clone()));
    let global_bus = Arc::new(GlobalEventBus::new());
    let gate = Arc::new(InteractionGate::new(
        store.clone(),
        Arc::clone(&bus),
        global_bus,
    ));
    let runner = CoreSubagentRunner {
        store,
        gate,
        session_bus: bus,
        backend_factory: Arc::new(move |_spec: &RunBackendSpec| {
            Ok(Box::new(SlowStreamingBackend {
                cancel: Mutex::new(CancelToken::new()),
                sink: crate::agent::EventSink::default(),
            }))
        }),
        bridges: None,
        runtime: rt.handle().clone(),
        workspace,
        session,
        profile: pb::AgentProfile::default(),
        parent_model: None,
        parent_policy: LivePolicy::new(ExecutionPolicy::default_coding()),
        workspace_root: ws.clone(),
        volvoxcode_home: Some(home_dir),
        session_tmp_dir: None,
        proxy_uds_path: None,
        proxy_tcp_port: None,
        live_proxy: None,
        environment: None,
        run_id: run.id,
        subagent_registry: Arc::new(SubagentRegistry::new()),
    };

    let limits = ResolvedSubagentLimits {
        max_steps: 4,
        idle_timeout_secs: 1,
        grace_timeout_secs: 5,
        stuck_repeat_limit: 3,
        stuck_error_limit: 3,
        retention_secs: 1800,
    };
    let out = runner
        .run_with_limits(
            SubagentRequest {
                task: "slow stream".into(),
                label: "SlowWorker".into(),
                mode: SubagentMode::Explore,
                max_steps: 4,
                scope: None,
                parent_call_id: None,
            },
            &CancelToken::new(),
            limits,
            &|_| {},
        )
        .unwrap();
    assert!(out.summary.contains("status: completed"));
    assert!(out.summary.contains("survived-past-idle-timeout"));
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn native_to_non_native_resume_preserves_findings_and_injects_tools_protocol() {
    let ws = temp_ws("resume-native-to-web");
    fs::write(ws.join("alpha.txt"), "ALPHA_SECRET_42").unwrap();

    // Run 1: Native tool backend (`supports_native_tools() == true`) reads alpha.txt and summarizes.
    struct NativeRun1Backend(usize);
    impl AgentBackend for NativeRun1Backend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn ask_structured(
            &mut self,
            _req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            self.0 += 1;
            if self.0 == 1 {
                Ok(crate::agent::AgentStepResponse {
                    text: "Checking alpha.txt".into(),
                    tool_calls: vec![crate::domain::ToolCall {
                        id: "call_native_read_1".into(),
                        kind: crate::domain::ToolKind::Function,
                        name: "read_file".into(),
                        arguments: json!({"path": "alpha.txt"}),
                    }],
                    ..Default::default()
                })
            } else {
                Ok(crate::agent::AgentStepResponse {
                    text: "Run 1 found ALPHA_SECRET_42 in alpha.txt.".into(),
                    ..Default::default()
                })
            }
        }
    }

    let mut c1 = cfg(&ws);
    c1.max_steps = 4;
    let mut agent1 = CodingAgent::new(NativeRun1Backend(0), c1);
    let res1 = agent1
        .run("Inspect alpha.txt", &RunControl::default())
        .unwrap();
    assert_eq!(res1.status, AgentStatus::Completed);
    let saved = res1
        .final_state
        .expect("native run must snapshot final_state");
    assert!(saved.msg_history.is_some());

    // Run 2: Resume on a non-native backend (`supports_native_tools() == false`).
    let (web_backend, captured_prompts) = MockBackend::replies(vec!["Web resumed ok".into()]);
    let mut c2 = cfg(&ws);
    c2.max_steps = 4;
    c2.initial_state = Some(saved);
    let mut agent2 = CodingAgent::new(web_backend, c2);
    let res2 = agent2
        .run("Verify the secret value", &RunControl::default())
        .unwrap();
    assert_eq!(res2.status, AgentStatus::Completed);

    let prompts = captured_prompts.lock().unwrap();
    assert_eq!(prompts.len(), 1);
    let p = &prompts[0];
    assert!(
        p.contains("[PRIOR_CONVERSATION]"),
        "missing prior conversation block: {p}"
    );
    assert!(
        p.contains("ALPHA_SECRET_42"),
        "missing prior tool result finding: {p}"
    );
    assert!(p.contains("read_file"), "missing prior tool call: {p}");
    assert!(p.contains("[TOOLS]"), "missing [TOOLS] declarations: {p}");
    assert!(
        p.contains("Tool Protocol:"),
        "missing text-mode tool protocol: {p}"
    );
    assert!(
        p.contains("[RESUME_TASK]\nVerify the secret value"),
        "missing [RESUME_TASK]: {p}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn non_native_to_native_resume_preserves_prior_transcript_and_system_prompt() {
    let ws = temp_ws("resume-web-to-native");
    fs::write(ws.join("beta.txt"), "BETA_TOKEN_99").unwrap();

    // Run 1: Non-native backend (`supports_native_tools() == false`).
    let (web_backend, _) = MockBackend::replies(vec![
        tool_block("read_file", json!({"path": "beta.txt"})),
        "Run 1 web discovered BETA_TOKEN_99.".into(),
    ]);
    let mut c1 = cfg(&ws);
    c1.max_steps = 4;
    let mut agent1 = CodingAgent::new(web_backend, c1);
    let res1 = agent1.run("Read beta.txt", &RunControl::default()).unwrap();
    assert_eq!(res1.status, AgentStatus::Completed);
    let saved = res1
        .final_state
        .expect("non-native run must snapshot final_state");
    assert!(saved.msg_history.is_none());
    assert!(saved.transcript.is_some());

    // Run 2: Resume on a native backend (`supports_native_tools() == true`).
    let captured_reqs = Arc::new(Mutex::new(Vec::<crate::agent::AgentStepRequest>::new()));
    struct CaptureNativeBackend {
        reqs: Arc<Mutex<Vec<crate::agent::AgentStepRequest>>>,
    }
    impl AgentBackend for CaptureNativeBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn ask_structured(
            &mut self,
            req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            self.reqs.lock().unwrap().push(req.clone());
            Ok(crate::agent::AgentStepResponse {
                text: "Native resumed with context".into(),
                ..Default::default()
            })
        }
    }

    let mut c2 = cfg(&ws);
    c2.max_steps = 4;
    c2.initial_state = Some(saved);
    let mut agent2 = CodingAgent::new(
        CaptureNativeBackend {
            reqs: Arc::clone(&captured_reqs),
        },
        c2,
    );
    let res2 = agent2
        .run("Confirm beta token", &RunControl::default())
        .unwrap();
    assert_eq!(res2.status, AgentStatus::Completed);

    let reqs = captured_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let msgs = reqs[0]
        .compacted_messages
        .as_ref()
        .expect("cross-transport native resume must send full compacted_messages on step 1");
    assert!(!reqs[0].tools.is_empty(), "native tools must be declared");
    assert_eq!(reqs[0].tool_choice, crate::domain::ToolChoice::Auto);
    assert_eq!(msgs[0].role, crate::domain::Role::System);
    assert_eq!(
        msgs.len(),
        2,
        "Non-native -> Native resume must combine prior context and [RESUME_TASK] into a single User message (no consecutive Role::User): {msgs:?}"
    );
    assert_eq!(msgs[1].role, crate::domain::Role::User);
    let sys_text = match &msgs[0].blocks[0] {
        crate::domain::Block::Text { text } => text.as_str(),
        _ => "",
    };
    assert!(
        sys_text.contains("spawn_agent with mode=\"explore\"/\"review\""),
        "native system prompt must guide parallel subagent batching: {sys_text}"
    );
    let joined_user_texts: String = msgs[1..]
        .iter()
        .filter(|m| m.role == crate::domain::Role::User)
        .flat_map(|m| m.blocks.iter())
        .filter_map(|b| match b {
            crate::domain::Block::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n---\n");
    assert!(
        joined_user_texts.contains("BETA_TOKEN_99"),
        "native resume must carry Run 1 transcript context: {joined_user_texts}"
    );
    assert!(
        joined_user_texts.contains("[RESUME_TASK]\nConfirm beta token"),
        "native resume must carry follow-up task: {joined_user_texts}"
    );
    assert!(
        !joined_user_texts.contains("Tool Protocol:"),
        "native resume should strip conflicting web Tool Protocol preamble: {joined_user_texts}"
    );
    assert!(
        !joined_user_texts.contains("Next: output a ```json code block"),
        "native resume should strip conflicting text-mode tool footer: {joined_user_texts}"
    );
    // Verify `[RESUME_TASK]` stays pinned in prefix[1] even when later turns trigger compaction.
    let mut resume_hist = res2
        .final_state
        .expect("completed native run must produce final_state")
        .msg_history
        .expect("native run must persist msg_history");
    for i in 0..8 {
        resume_hist.push(crate::domain::Message::user(format!("follow-up {i}")));
        resume_hist.push(crate::domain::Message {
            role: crate::domain::Role::Assistant,
            blocks: vec![crate::domain::Block::Text {
                text: "z".repeat(400),
            }],
        });
    }
    assert!(resume_hist.compact(1_200));
    let pinned_user = match &resume_hist.messages()[1].blocks[0] {
        crate::domain::Block::Text { text } => text.as_str(),
        _ => "",
    };
    assert!(
        pinned_user.contains("[RESUME_TASK]\nConfirm beta token"),
        "[RESUME_TASK] must stay pinned in initial user message during compaction: {pinned_user}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn chat_agent_resumes_initial_state_in_structured_mode_without_prior_history() {
    let ws = temp_ws("chat-structured-resume");

    struct CaptureStructuredChatBackend {
        reqs: Arc<Mutex<Vec<crate::agent::AgentStepRequest>>>,
    }
    impl AgentBackend for CaptureStructuredChatBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!("structured chat must use ask_structured")
        }
        fn ask_structured(
            &mut self,
            req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            self.reqs.lock().unwrap().push(req.clone());
            Ok(crate::agent::AgentStepResponse {
                text: "Resumed chat reply".into(),
                ..Default::default()
            })
        }
    }

    let mut saved_hist = crate::agent::transcript::MessageHistory::new(
        None,
        crate::domain::Message::user("Earlier chat question"),
    );
    saved_hist.push(crate::domain::Message {
        role: crate::domain::Role::Assistant,
        blocks: vec![crate::domain::Block::Text {
            text: "Earlier chat answer".into(),
        }],
    });

    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut config = cfg(&ws);
    config.prior_history.clear();
    config.extra_instructions.clear();
    config.initial_state = Some(crate::agent::events::AgentResumeState {
        msg_history: Some(saved_hist),
        transcript: None,
    });

    let mut agent = CodingAgent::with_registry(
        CaptureStructuredChatBackend {
            reqs: Arc::clone(&captured),
        },
        crate::tools::ToolRegistry::new(),
        config,
    );
    let res = agent
        .run("Follow-up chat question", &RunControl::default())
        .unwrap();
    assert_eq!(res.status, AgentStatus::Completed);

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].tools.is_empty(), "chat agent declares no tools");
    let compacted = reqs[0]
        .compacted_messages
        .as_ref()
        .expect("chat agent resuming initial_state must send structured compacted_messages");
    assert_eq!(compacted.len(), 3);
    assert_eq!(compacted[0].role, crate::domain::Role::User);
    assert_eq!(compacted[1].role, crate::domain::Role::Assistant);
    assert_eq!(compacted[2].role, crate::domain::Role::User);
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn native_selective_approval_by_position_ignores_mismatched_call_ids() {
    let ws = temp_ws("native-pos-approval");
    fs::write(ws.join("keep.txt"), "before").unwrap();
    fs::write(ws.join("skip.txt"), "before").unwrap();

    struct TwoEditNativeBackend(usize);
    impl AgentBackend for TwoEditNativeBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }
        fn ask_step(
            &mut self,
            _prompt: &str,
            _is_first_step: bool,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!()
        }
        fn ask_structured(
            &mut self,
            _req: &crate::agent::AgentStepRequest,
            _on_chunk: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            self.0 += 1;
            if self.0 == 1 {
                Ok(crate::agent::AgentStepResponse {
                    text: String::new(),
                    tool_calls: vec![
                        crate::domain::ToolCall {
                            id: "call_provider_native_0".into(),
                            kind: crate::domain::ToolKind::Function,
                            name: "write_file".into(),
                            arguments: json!({"path": "keep.txt", "content": "APPROVED"}),
                        },
                        crate::domain::ToolCall {
                            id: "toolu_provider_native_1".into(),
                            kind: crate::domain::ToolKind::Function,
                            name: "write_file".into(),
                            arguments: json!({"path": "skip.txt", "content": "DENIED"}),
                        },
                    ],
                    ..Default::default()
                })
            } else {
                Ok(crate::agent::AgentStepResponse {
                    text: "Done".into(),
                    ..Default::default()
                })
            }
        }
    }

    let config = cfg(&ws);
    config.policy.mutate_root(|p| {
        p.approval.auto_approve_packs = vec![crate::core::model::PACK_FS_READ.into()];
    });
    let gate = ToolApprovalGate::default();
    let gate_cb = gate.clone();
    let events = EventSink::new(move |ev| {
        if let AgentEvent::ToolApprovalRequested { id, calls, .. } = ev {
            assert_eq!(calls.len(), 2);
            // Approve position 0 and deny position 1 via position-indexed ApprovalOutcome
            // (matching how subagent approval bridge resolves parent-prefixed IDs).
            gate_cb.resolve_outcome_with(
                &id,
                ApprovalOutcome {
                    default_approved: false,
                    per_position: vec![true, false],
                },
                || {},
            );
        }
    });
    let control = RunControl {
        approvals: gate,
        events,
        ..RunControl::default()
    };
    let mut agent = CodingAgent::new(TwoEditNativeBackend(0), config);
    let res = agent.run("Update both files", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(fs::read_to_string(ws.join("keep.txt")).unwrap(), "APPROVED");
    assert_eq!(fs::read_to_string(ws.join("skip.txt")).unwrap(), "before");
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn post_wait_defense_in_depth_blocks_newly_denied_call_even_when_user_approves() {
    let ws = temp_ws("post_wait_defense");
    let (mock, prompts) = MockBackend::replies(vec![
        format!(
            "```json\n{}\n```",
            json!({
                "tool_calls": [
                    {"tool": "write_file", "args": {"path": "allowed.txt", "content": "ok"}},
                    {"tool": "run_shell", "args": {"command": "echo should-not-run"}}
                ]
            })
        ),
        "done".into(),
    ]);
    let c = cfg(&ws);
    // Both write_file and run_shell prompt for Y/N initially.
    c.policy.mutate_root(|p| {
        p.approval.auto_approve_packs = vec![crate::core::model::PACK_FS_READ.into()];
    });
    let live_policy = c.policy.clone();
    let mut agent = CodingAgent::new(mock, c);

    let gate = ToolApprovalGate::default();
    let gate_cb = gate.clone();
    let started_tools = Arc::new(Mutex::new(Vec::<String>::new()));
    let started_ref = Arc::clone(&started_tools);
    let control = RunControl {
        approvals: gate,
        events: EventSink::new(move |ev| match ev {
            AgentEvent::ToolApprovalRequested { id, .. } => {
                // Simulate mid-wait tightening (`/permissions -shell`) right before user clicks Y.
                live_policy.mutate_root(|p| {
                    p.set_pack(crate::core::model::PACK_SHELL, false);
                });
                assert!(gate_cb.resolve(&id, true));
            }
            AgentEvent::ToolStarted { tool, .. } => {
                started_ref.lock().unwrap().push(tool);
            }
            _ => {}
        }),
        ..RunControl::default()
    };

    let res = agent.run("Test post-wait defense", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    // write_file ran, run_shell was NEVER started!
    assert_eq!(
        *started_tools.lock().unwrap(),
        vec!["write_file".to_string()]
    );
    assert_eq!(fs::read_to_string(ws.join("allowed.txt")).unwrap(), "ok");
    assert!(
        prompts.lock().unwrap()[1].contains("denied by updated policy"),
        "expected post-wait denial observation, got: {}",
        prompts.lock().unwrap()[1]
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_initial_prompt_default_coding_fits_budget_and_separates_builtin_tools() {
    let ws = temp_ws("web_prompt_budget");
    let mut web_cfg = cfg(&ws);
    web_cfg.is_web_provider = true;
    // Match real `default_coding` profile instructions from `core::model::builtin_profiles()`.
    let coding_profile = crate::core::model::builtin_profiles()
        .into_iter()
        .find(|p| p.id == "coding")
        .expect("builtin coding profile");
    web_cfg
        .extra_instructions
        .push(("profile:coding".into(), coding_profile.system_instructions));

    let (mock, _) = MockBackend::replies(vec![]);
    let agent = CodingAgent::new(mock, web_cfg);
    let rendered = agent.build_initial_prompt("Check files");
    let char_len = rendered.chars().count();
    assert!(
        char_len <= 6_500,
        "default_coding web initial prompt should stay <= 6500 chars for comfortable inline headroom (got {char_len} chars):\n{rendered}"
    );
    assert!(!rendered.contains("You do not have native function-calling tools"));
    assert!(rendered.contains("google:search"));
    assert!(rendered.contains("web_fetch"));
    assert!(rendered.contains("browser_fetch"));
    assert!(rendered.contains("Do NOT invoke built-in chat/server web search"));
    assert!(crate::agent::transcript::WEB_TEXT_TOOL_NEXT_FOOTER.contains("web_fetch/browser_fetch"));

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_tool_hint_advises_user_without_forcing_extra_turn() {
    let ws = temp_ws("web_tool_hint_advisory");

    let refusal = "Sorry, `web_fetch` is not available here; only `google:search` exists.";
    let (mock, prompts) = MockBackend::replies(vec![refusal.into()]);
    let mut web_cfg = cfg(&ws);
    web_cfg.is_web_provider = true;
    let mut agent = CodingAgent::new(mock, web_cfg);

    let warnings = Arc::new(Mutex::new(Vec::<String>::new()));
    let warnings_ref = Arc::clone(&warnings);
    let control = RunControl::with_events(EventSink::new(move |ev| {
        if let AgentEvent::Warning { message } = ev {
            warnings_ref.lock().unwrap().push(message);
        }
    }));

    let res = agent.run("Fetch https://example.com", &control).unwrap();
    // Completes immediately in 1 step — never auto-sends a hidden follow-up turn.
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.final_response, refusal);
    assert_eq!(res.steps.len(), 1);
    assert_eq!(prompts.lock().unwrap().len(), 1);

    let hint = res
        .user_hint
        .as_deref()
        .expect("expected advisory user_hint");
    assert!(hint.contains("`web_fetch` / `google:search`"));
    assert!(hint.contains("tool_calls"));
    assert_eq!(warnings.lock().unwrap().as_slice(), &[hint.to_owned()]);

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_tool_hint_stays_silent_on_post_tool_summaries_reports_and_non_web_providers() {
    let ws = temp_ws("web_tool_hint_silent");
    fs::write(ws.join("note.txt"), "OK").unwrap();

    // 1. After executing a tool, mentioning its name in the final summary emits NO hint.
    let (tool_mock, _) = MockBackend::replies(vec![
        r#"```json
{"tool_calls": [{"tool": "read_file", "args": {"path": "note.txt"}}]}
```"#
            .into(),
        "I inspected `note.txt` with `read_file` and confirmed it contains OK.".into(),
    ]);
    let mut tool_cfg = cfg(&ws);
    tool_cfg.is_web_provider = true;
    let mut tool_agent = CodingAgent::new(tool_mock, tool_cfg);
    let tool_res = tool_agent
        .run("Read note.txt", &RunControl::default())
        .unwrap();
    assert_eq!(tool_res.status, AgentStatus::Completed);
    assert!(
        tool_res.user_hint.is_none(),
        "normal post-tool summary must not emit a hint: {:?}",
        tool_res.user_hint
    );

    // 2. Structured Markdown report mentioning google:search & web_fetch emits NO hint.
    let report = "## Plan Review\n\n- `google:search` and `web_fetch` separation is clean.";
    let (web_mock, web_prompts) = MockBackend::replies(vec![report.into()]);
    let mut web_cfg = cfg(&ws);
    web_cfg.is_web_provider = true;
    let mut web_agent = CodingAgent::new(web_mock, web_cfg);
    let res = web_agent
        .run("Review this plan", &RunControl::default())
        .unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.steps.len(), 1);
    assert_eq!(web_prompts.lock().unwrap().len(), 1);
    assert!(res.user_hint.is_none());

    // 3. Non-web provider never emits web tool hint.
    let refusal = "Only `google:search` is available; `web_fetch` is missing.";
    let (non_web_mock, _) = MockBackend::replies(vec![refusal.into()]);
    let mut non_web_cfg = cfg(&ws);
    non_web_cfg.is_web_provider = false;
    let mut non_web_agent = CodingAgent::new(non_web_mock, non_web_cfg);
    let res2 = non_web_agent
        .run("Fetch URL", &RunControl::default())
        .unwrap();
    assert!(res2.user_hint.is_none());

    // 4. Chat-only web agent (empty tool registry) never emits web tool hint.
    let (chat_mock, _) = MockBackend::replies(vec![refusal.into()]);
    let mut chat_cfg = cfg(&ws);
    chat_cfg.is_web_provider = true;
    let mut chat_agent = CodingAgent::with_registry(chat_mock, ToolRegistry::new(), chat_cfg);
    let res3 = chat_agent
        .run("Chat question", &RunControl::default())
        .unwrap();
    assert!(res3.user_hint.is_none());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn custom_template_placeholder_ordering_omission_and_duplication() {
    use crate::agent::prompts::{DetachedSections, InstructionBlock, LoadedPrompts, PromptContext};
    use crate::agent::transcript::Transcript;
    use std::path::{Path, PathBuf};

    let make_ctx = |user_task: &'static str| PromptContext {
        workspace_root: Path::new("/ws"),
        ast_note: "",
        shell_note: "",
        subagent_note: "",
        max_calls: 8,
        tools_block: "- read_file(path: str) — Read",
        user_task,
        is_web_provider: true,
    };

    // 1. Custom template placing `{{prior_conversation}}` AFTER `{{user_task}}`.
    let reversed = LoadedPrompts {
        system_template: Some(
            "Intro\n{{tool_protocol}}\n[TOOLS]\n{{tools}}\n[USER_TASK]\n{{user_task}}\n\n{{prior_conversation}}"
                .into(),
        ),
        instruction_blocks: vec![InstructionBlock {
            source: "AGENTS.md".into(),
            path: PathBuf::from("/ws/AGENTS.md"),
            content: "Project rule".into(),
        }],
        ..Default::default()
    };
    let doc_rev = reversed.build_initial_prompt(
        &make_ctx("Fix bug"),
        Some("User: hi\nAssistant: hello".into()),
    );
    let inline_rev = doc_rev.render_inline();
    let task_pos = inline_rev.find("Fix bug").expect("user task present");
    let prior_pos = inline_rev
        .find("[PRIOR_CONVERSATION]\nUser: hi")
        .expect("prior conversation present");
    let instr_pos = inline_rev
        .find("[PROJECT_INSTRUCTIONS source=\"AGENTS.md\"]")
        .expect("omitted instructions placeholder appended at end");
    assert!(
        task_pos < prior_pos,
        "prior_conversation after user_task must preserve template order"
    );
    assert!(
        prior_pos < instr_pos,
        "omitted {{injected_instructions}} appends instructions after template segments"
    );
    // Cross-transport Transcript::render_prior_context still preserves both task and trailing prior.
    let prior_ctx = Transcript::new(inline_rev).render_prior_context(4_096);
    assert!(prior_ctx.contains("Fix bug"));
    assert!(prior_ctx.contains("User: hi"));

    // 2. Omitting `{{prior_conversation}}` inserts it directly before `[USER_TASK]\n`.
    let omitted_prior = LoadedPrompts {
        system_template: Some(
            "Intro\n{{tool_protocol}}\n[TOOLS]\n{{tools}}\n\n[USER_TASK]\n{{user_task}}".into(),
        ),
        ..Default::default()
    };
    let doc_omitted =
        omitted_prior.build_initial_prompt(&make_ctx("Inspect"), Some("User: earlier".into()));
    let inline_omitted = doc_omitted.render_inline();
    assert!(
        inline_omitted.contains(
            "[PRIOR_CONVERSATION]\nUser: earlier\n[/PRIOR_CONVERSATION]\n\n[USER_TASK]\nInspect"
        ),
        "omitted prior placeholder should auto-insert before [USER_TASK]:\n{inline_omitted}"
    );

    // 2b. Omitting `{{prior_conversation}}` in an inline-prefix template (`Task: {{user_task}}`)
    //     still starts `[PRIOR_CONVERSATION]` on its own line.
    let inline_prefix = LoadedPrompts {
        system_template: Some(
            "Intro\n{{tool_protocol}}\n[TOOLS]\n{{tools}}\nTask: {{user_task}}".into(),
        ),
        ..Default::default()
    };
    let inline_prefix_out = inline_prefix
        .build_initial_prompt(&make_ctx("Inspect"), Some("User: earlier".into()))
        .render_inline();
    assert!(
        inline_prefix_out.contains("Task: \n[PRIOR_CONVERSATION]\nUser: earlier"),
        "inline-prefix template should place [PRIOR_CONVERSATION] on a new line:\n{inline_prefix_out}"
    );

    // 3. Duplicate placeholders render inline at each site, replace both when detached, and
    //    write each detached section only once in the context attachment.
    let dup = LoadedPrompts {
        system_template: Some(
            "Header\n{{tool_protocol}}\n[TOOLS]\n{{tools}}\nA: {{prior_conversation}}Task1: {{user_task}}\nB: {{prior_conversation}}Task2: {{user_task}}"
                .into(),
        ),
        ..Default::default()
    };
    let doc_dup = dup.build_initial_prompt(&make_ctx("Do work"), Some("Prior line".into()));
    let inline_dup = doc_dup.render_inline();
    assert_eq!(inline_dup.matches("Do work").count(), 2);
    assert_eq!(inline_dup.matches("Prior line").count(), 2);

    let detached = DetachedSections {
        attachment_name: "volvoxcode-context-deadbeef.txt",
        detach_prior_conversation: true,
        detached_instruction_indices: std::collections::BTreeSet::new(),
        detach_user_task: true,
    };
    let with_placeholders = doc_dup.render_with_detachments(&detached);
    assert_eq!(
        with_placeholders
            .matches("[PRIOR_CONVERSATION — attached in volvoxcode-context-deadbeef.txt")
            .count(),
        2
    );
    assert_eq!(
        with_placeholders
            .matches("Read the full [USER_TASK] section in the attached file volvoxcode-context-deadbeef.txt")
            .count(),
        2
    );
    let context_body = doc_dup.render_detached_context(&detached);
    assert_eq!(context_body.matches("Prior line").count(), 1);
    assert_eq!(context_body.matches("Do work").count(), 1);
}

#[test]
fn step1_initial_prompt_preserved_across_retries_and_includes_pre_step1_steering() {
    let ws = temp_ws("step1_retry_steering");
    fs::write(ws.join("data.txt"), "hello").unwrap();

    #[derive(Clone)]
    struct RecordedReq {
        step: usize,
        fallback_prompt: String,
        initial_prompt: Option<crate::agent::InitialPrompt>,
    }

    struct RetryInspectBackend {
        calls: Arc<Mutex<Vec<RecordedReq>>>,
        step1_attempts: usize,
    }

    impl AgentBackend for RetryInspectBackend {
        fn retry_safe(&self) -> bool {
            true
        }

        fn ask_step(
            &mut self,
            _: &str,
            _: bool,
            _: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!("CodingAgent uses ask_structured")
        }

        fn ask_structured(
            &mut self,
            req: &crate::agent::AgentStepRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            self.calls.lock().unwrap().push(RecordedReq {
                step: req.step,
                fallback_prompt: req.fallback_prompt.clone(),
                initial_prompt: req.initial_prompt.clone(),
            });
            if req.step == 1 {
                self.step1_attempts += 1;
                if self.step1_attempts == 1 {
                    return Err("transient network glitch".into());
                }
                return Ok(crate::agent::AgentStepResponse {
                    text: r#"```json
{"tool_calls": [{"tool": "read_file", "args": {"path": "data.txt"}}]}
```"#
                        .into(),
                    ..Default::default()
                });
            }
            Ok(crate::agent::AgentStepResponse {
                text: "Read complete.".into(),
                ..Default::default()
            })
        }
    }

    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend = RetryInspectBackend {
        calls: Arc::clone(&calls),
        step1_attempts: 0,
    };
    let mut web_cfg = cfg(&ws);
    web_cfg.is_web_provider = true;
    web_cfg.step_retries = 2;

    let control = RunControl::default();
    control.inbox.push("also verify line count");

    let mut agent = CodingAgent::new(backend, web_cfg);
    let res = agent.run("Read data.txt", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.final_response, "Read complete.");

    let recorded = calls.lock().unwrap();
    // 2 attempts for step 1 + 1 attempt for step 2.
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].step, 1);
    assert_eq!(recorded[1].step, 1);
    assert_eq!(recorded[2].step, 2);

    // Both step 1 attempts carry the exact same structured InitialPrompt including pre-step-1 steering.
    let doc_attempt_1 = recorded[0]
        .initial_prompt
        .as_ref()
        .expect("attempt 1 must carry InitialPrompt");
    let doc_attempt_2 = recorded[1]
        .initial_prompt
        .as_ref()
        .expect("retry attempt 2 must preserve InitialPrompt");
    assert_eq!(doc_attempt_1, doc_attempt_2);
    assert_eq!(
        doc_attempt_1.steering_messages,
        vec!["[USER_MESSAGE]\nalso verify line count".to_string()]
    );
    assert_eq!(doc_attempt_1.render_inline(), recorded[0].fallback_prompt);
    assert_eq!(doc_attempt_2.render_inline(), recorded[1].fallback_prompt);

    // Step 2 must not attach InitialPrompt again.
    assert!(recorded[2].initial_prompt.is_none());

    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn coding_agent_records_step_finish_reason() {
    let ws = temp_ws("finish_reason");
    fs::write(ws.join("data.txt"), "ok").unwrap();

    struct FinishReasonBackend;
    impl AgentBackend for FinishReasonBackend {
        fn supports_native_tools(&mut self) -> bool {
            true
        }

        fn ask_step(
            &mut self,
            _: &str,
            _: bool,
            _: &mut dyn FnMut(&str),
        ) -> Result<String, String> {
            unreachable!("native_tools uses ask_structured")
        }

        fn ask_structured(
            &mut self,
            req: &crate::agent::AgentStepRequest,
            _: &mut dyn FnMut(&str),
        ) -> Result<crate::agent::AgentStepResponse, String> {
            if req.step == 1 {
                return Ok(crate::agent::AgentStepResponse {
                    tool_calls: vec![crate::domain::ToolCall {
                        kind: crate::domain::ToolKind::Function,
                        id: "c1".into(),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "data.txt"}),
                    }],
                    finish_reason: Some("tool_calls".into()),
                    ..Default::default()
                });
            }
            Ok(crate::agent::AgentStepResponse {
                text: "cut off".into(),
                finish_reason: Some("length".into()),
                ..Default::default()
            })
        }
    }

    let control = RunControl::default();
    let mut agent = CodingAgent::new(FinishReasonBackend, cfg(&ws));
    let res = agent.run("Read data.txt", &control).unwrap();
    assert_eq!(res.status, AgentStatus::Completed);
    assert_eq!(res.steps.len(), 2);
    assert_eq!(res.steps[0].finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(res.steps[1].finish_reason.as_deref(), Some("length"));

    let _ = fs::remove_dir_all(&ws);
}
