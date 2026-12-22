use super::*;

#[test]
fn resume_bulk_web_delete_works_without_local_entries_and_menu_cancel_preserves_selection() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("/account clear-history".into());
    state.submit(&mut tx);
    assert!(state.is_history_clear_open());
    assert!(
        rx.try_recv().is_err(),
        "opening confirmation cannot delete history"
    );
    state.history_clear_key(
        event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut tx,
    );
    apply(
        &mut state,
        Update::Conversations(vec![summary(
            "one",
            "completed",
            "Saved",
            crate::domain::SessionMode::Chat,
        )]),
    );
    state.clear_resume_web_history();
    assert!(state.is_history_clear_open());
    state.history_clear_key(
        event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
        &mut tx,
    );
    assert_eq!(state.resume_overlay().unwrap().entries.len(), 1);
    assert!(rx.try_recv().is_err());
    state.clear_resume_web_history();
    for ch in "DELETE".chars() {
        state.history_clear_key(
            event::KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
            &mut tx,
        );
    }
    state.history_clear_key(
        event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
        &mut tx,
    );
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()),
        (
            RpcTag::ClearWebHistory { .. },
            RpcRequest::ClearWebHistory(_)
        )
    ));
    assert!(!state.has_overlay());
}

#[test]
fn resume_conversation_delete_uses_deleting_activity_and_hint() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(4);
    apply(
        &mut state,
        Update::Conversations(vec![summary(
            "conv-del",
            "completed",
            "Delete me",
            crate::domain::SessionMode::Chat,
        )]),
    );
    overlay_key(&mut state, KeyCode::Char('d'), &mut tx);
    overlay_key(&mut state, KeyCode::Char('d'), &mut tx);
    assert_eq!(state.activity, Activity::Deleting);
    assert!(state.busy());
    assert!(state.needs_animation());
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::DeleteConversation(id, _) if id == "conv-del"
    ));

    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 24).unwrap();
    let hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let hint_text = state.frame.renderer.grid_row_text(hint_y);
    assert!(
        hint_text.contains("deleting..."),
        "expected deleting... hint while deleting conversation, got: {hint_text:?}"
    );
}

#[test]
fn tab_complete_mention_formats_bracketed_git_and_handles_smart_space_and_closing_bracket() {
    let dir = tempfile::tempdir().unwrap();
    let run_out = |args: &[&str]| -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    };
    run_out(&["init"]);
    run_out(&["config", "user.name", "test"]);
    run_out(&["config", "user.email", "test@example.com"]);
    std::fs::write(dir.path().join("f.txt"), "1\n").unwrap();
    run_out(&["add", "f.txt"]);
    run_out(&["commit", "-m", "first"]);
    let sha1 = run_out(&["rev-parse", "--short", "HEAD"]);

    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        ..Default::default()
    });
    let (mut tx, _rx) = mpsc::sync_channel(8);

    // `@git:first` tab-completes synchronously to `@[git:<sha1>] `.
    state.composer.editor.set("@git:first".into());
    state.refresh_mention(&mut tx);
    assert!(state.tab_complete_mention(&mut tx));
    assert_eq!(state.composer.editor.text, format!("@[git:{sha1}] "));

    // When followed by existing `]` and space, absorbs `]` (no `]]`) and avoids duplicate space.
    state.composer.editor.set("@[f.t] next".into());
    state.composer.editor.cursor = "@[f.t".len();
    state.refresh_mention(&mut tx);
    assert!(state.tab_complete_mention(&mut tx));
    assert_eq!(state.composer.editor.text, "@[f.txt] next");
}

#[test]
fn debug_command_toggles_levels_persists_and_logs_live_activity() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, _) = mpsc::sync_channel(4);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.debug.dir = Some(dir.path().to_path_buf());
    assert_eq!(state.debug.level, 0);
    assert!(!state.status_text(120).contains("DBG:"));
    assert!(state.debug.path.is_none());

    // Opening `/debug` with no arguments opens level selector menu.
    state.composer.editor.set("/debug".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.picker().unwrap().items.len(), 3);
    state.picker_mut().unwrap().selected = 1;
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert_eq!(state.debug.level, 1);
    assert!(state.status_text(120).contains("DBG:1(info)"));
    assert_eq!(state.session.preferences.as_ref().unwrap().debug_level(), 1);
    let log_path = state
        .debug
        .path
        .clone()
        .expect("temp debug log file created when debug > 0");
    assert!(log_path.starts_with(dir.path()));
    assert!(log_path.exists());
    assert!(state.logs().contains("Debug log:"));

    // `/debug 2` / `/debug trace` enables level 2, `/debug invalid` shows usage.
    state.composer.editor.set("/debug invalid".into());
    assert!(!state.submit(&mut tx));
    assert!(state.logs().contains("Usage: /debug"));
    state.composer.editor.set("/debug trace".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.debug.level, 2);
    assert!(state.status_text(120).contains("DBG:2(trace)"));

    // Live browser stages & tool completion events are surfaced clearly.
    apply(
        &mut state,
        Update::Started {
            id: "job-dbg".into(),
            conversation_id: "job-dbg".into(),
        },
    );
    apply(
        &mut state,
        ev_stage(
            1,
            "job-dbg",
            "waiting_stream",
            "sent 420c to Gemini Web (sess-1)",
        ),
    );
    assert_eq!(state.activity, Activity::Stage("waiting".into()));
    assert!(state
        .logs()
        .contains("[waiting_stream] sent 420c to Gemini Web"));

    apply(&mut state, ev_text_delta(2, "job-dbg", "hello"));
    assert_eq!(state.activity, Activity::Streaming(5));
    assert!(state.logs().contains("receiving response stream"));

    apply(
        &mut state,
        ev_assistant_msg(
            3,
            "job-dbg",
            "Inspecting\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"src/main.rs\"}}]}\n```",
        ),
    );
    assert!(state.logs().contains("[response]"));
    assert!(state.logs().contains("[response_raw]"));

    apply(
        &mut state,
        ev_tool_started(
            4,
            "job-dbg",
            1,
            0,
            "read_file",
            json!({"path": "src/main.rs", "start_line": 1}),
        ),
    );
    assert_eq!(state.activity, Activity::Tool("read_file".into()));
    assert!(state.logs().contains("[tool_args] read_file"));
    assert!(state.logs().contains("\"start_line\": 1"));

    let long_output = format!("head {} tail", "x".repeat(300));
    apply(
        &mut state,
        ev_tool_finished(5, "job-dbg", 1, 0, true, &long_output, 18),
    );
    assert!(state.logs().contains("[tool_done] read_file · ok · 18ms"));
    assert!(state.logs().contains("tail"));

    // Turning `/debug off` hides DBG badge again, saves/closes the temp log, and persists level 0.
    state.composer.editor.set("/debug off".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.debug.level, 0);
    assert!(!state.status_text(120).contains("DBG:"));
    assert_eq!(state.session.preferences.as_ref().unwrap().debug_level(), 0);
    assert!(state.debug.path.is_none());
    assert!(state.logs().contains("Debug log saved:"));

    let saved = std::fs::read_to_string(&log_path).unwrap();
    assert!(saved.contains("=== volvoxcode debug log ==="));
    assert!(saved.contains("[waiting_stream] sent 420c to Gemini Web"));
    assert!(saved.contains("[response]"));
    assert!(saved.contains("[response_raw]"));
    assert!(saved.contains("[tool_args]"));
    assert!(saved.contains("[tool_done]"));
    assert!(saved.contains("tail"));
    assert!(saved.contains("[debug_off] debug log closed"));
}

#[test]
fn prompt_entry_highlights_bracketed_mentions_with_spaces_and_nested_brackets() {
    let entry =
        Entry::prompt("inspect @[bare.rs] and @[double spaced.rs] and @[app/[id]/page.tsx]");
    let lines = entry.render(120);
    let spans: Vec<_> = lines.into_iter().flatten().collect();
    for expected in ["@[bare.rs]", "@[double spaced.rs]", "@[app/[id]/page.tsx]"] {
        assert!(
            spans
                .iter()
                .any(|span| span.text == expected && span.face.code && span.face.bold),
            "expected code-bold mention span for {expected}, got {:?}",
            spans
        );
    }
}

#[test]
fn chat_mode_is_default_and_mode_command_switches_to_agent_yolo_with_full_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.load_model_preference();
    assert!(!state.session.options.agent);
    assert!(!state.session.options.yolo);
    state.log_startup_banner();
    assert!(!state.logs().contains("Mode: Chat"));
    assert!(state.status_text(120).contains(" · CHAT · "));

    // 1. Default policy is default_coding().
    //    Open `/permissions`, toggle `shell`, `browser`, `subagent` OFF, and save.
    use crate::agent::sandbox::ExecutionPolicy;
    use crate::core::model::{PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_SHELL};
    assert_eq!(
        state.session.options.effective_policy(),
        ExecutionPolicy::default_coding()
    );
    let (mut tx, rx) = mpsc::sync_channel(4);
    state.composer.editor.set("/permissions".into());
    state.submit(&mut tx);
    let labels = state.permissions_overlay().unwrap().row_labels();
    assert_eq!(labels.len(), 5);
    assert!(labels[0].starts_with("[x] use  [x] auto   read"));
    assert!(labels[1].starts_with("[x] use  [ ] auto   edit"));
    assert!(labels[2].starts_with("[x] use  [ ] auto   shell"));
    overlay_key(&mut state, KeyCode::Down, &mut tx); // move to `edit` (index 1)
    overlay_key(&mut state, KeyCode::Down, &mut tx); // move to `shell` (index 2)
    overlay_key(&mut state, KeyCode::Char(' '), &mut tx); // toggle `shell` OFF
    assert!(state.permissions_overlay().unwrap().row_labels()[2]
        .starts_with("[ ] use  [-] auto   shell"));
    overlay_key(&mut state, KeyCode::Down, &mut tx); // move to `browser` (index 3)
    overlay_key(&mut state, KeyCode::Char(' '), &mut tx); // toggle `browser` OFF
    overlay_key(&mut state, KeyCode::Down, &mut tx); // move to `subagent` (index 4)
    overlay_key(&mut state, KeyCode::Char(' '), &mut tx); // toggle `subagent` OFF
    overlay_key(&mut state, KeyCode::Enter, &mut tx); // Enter saves policy
    assert!(state.session.options.no_shell);
    let mut expected_saved = ExecutionPolicy::default_coding();
    expected_saved.set_pack(PACK_SHELL, false);
    expected_saved.set_pack(PACK_BROWSER, false);
    expected_saved.set_pack(PACK_DELEGATE, false);
    assert_eq!(state.session.options.effective_policy(), expected_saved);

    // 2. Restart in `vxc --agent` mode: saved /permissions is respected!
    let mut agent_state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        agent: true,
        yolo: false,
        ..Default::default()
    });
    agent_state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    agent_state.load_model_preference();
    assert!(agent_state.session.options.agent);
    assert!(!agent_state.session.options.yolo);
    assert!(
        agent_state.session.options.no_shell,
        "vxc --agent must respect saved /permissions (no_shell = true)"
    );
    assert_eq!(
        agent_state.session.options.effective_policy(),
        expected_saved
    );
    assert!(agent_state.status_text(120).contains(" · AGENT · "));
    agent_state
        .composer
        .editor
        .set("inspect files without shell".into());
    agent_state.submit(&mut tx);
    let Command::Start(agent_req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start command");
    };
    assert!(!agent_req.chat_only);
    assert!(
        agent_req.no_shell,
        "run_shell must be disabled under --agent when /permissions disabled shell"
    );
    assert_eq!(agent_req.policy_override, Some(expected_saved.clone()));

    // 3. Open interactive /mode menu and select Agent (--yolo) -> yolo policy enabled.
    state.composer.editor.set("/mode".into());
    state.submit(&mut tx);
    let menu = state.picker_mut().expect("/mode menu opened");
    assert_eq!(menu.selected, 0);
    menu.selected = 2; // Agent (--yolo)
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert!(state.session.options.agent);
    assert!(state.session.options.yolo);
    assert!(
        !state.session.options.no_shell,
        "--yolo enables all permissions"
    );
    assert!(state.session.options.effective_policy().is_yolo());
    assert!(state.status_text(120).contains(" · YOLO · "));

    state.composer.editor.set("run agent task".into());
    state.submit(&mut tx);
    let Command::Start(req2, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start command");
    };
    assert!(!req2.chat_only);
    assert!(!req2.no_shell);
    assert!(req2.policy_override.as_ref().is_some_and(|p| p.is_yolo()));
    state.turn.active = None;
    state.turn.pending = None;
    state.activity = Activity::Idle;

    // 4. Direct `/mode agent` switches from YOLO to standard Agent mode and restores saved policy.
    state.composer.editor.set("/mode agent".into());
    state.submit(&mut tx);
    assert!(state.session.options.agent);
    assert!(!state.session.options.yolo);
    assert!(state.session.options.no_shell);
    assert_eq!(state.session.options.effective_policy(), expected_saved);
    assert!(state.status_text(120).contains(" · AGENT · "));

    // 5. Shorthand `/permissions readonly` resets back to safe read-only default.
    state.composer.editor.set("/permissions readonly".into());
    state.submit(&mut tx);
    assert_eq!(
        state.session.options.effective_policy(),
        ExecutionPolicy::read_only()
    );
    assert!(!state
        .session
        .options
        .effective_policy()
        .has_pack(PACK_FS_EDIT));

    // 6. Direct `/mode chat` toggles back to Chat mode.
    state.composer.editor.set("/mode chat".into());
    state.submit(&mut tx);
    assert!(!state.session.options.agent);
    assert!(!state.session.options.yolo);
    assert!(state.status_text(120).contains(" · CHAT · "));
}

#[test]
fn temp_mode_toggles_persists_across_restarts_renders_status_badge_and_respects_cli_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.load_model_preference();

    // 1. Default is non-temp without TEMP badge on status bar.
    assert!(!state.session.options.temporary);
    assert!(state.status_text(120).contains(" · CHAT · "));
    assert!(!state.status_text(120).contains("TEMP"));

    // 2. Open `/temp` interactive menu and select Temp (index 1).
    state.composer.editor.set("/temp".into());
    assert!(!state.submit(&mut tx));
    let menu = state.picker_mut().expect("/temp menu opened");
    assert_eq!(menu.selected, 0);
    assert_eq!(menu.items.len(), 2);
    menu.selected = 1;
    overlay_key(&mut state, KeyCode::Enter, &mut tx);

    assert!(state.session.options.temporary);
    assert!(state.session.preferences.as_ref().unwrap().temporary());
    assert!(state.logs().contains("Temp chat: ON"));
    assert!(state.status_text(120).contains(" · CHAT · TEMP · "));
    assert!(state
        .status_spans(120)
        .iter()
        .any(|(text, face)| text == "TEMP" && *face == markdown::Face::CODE_BOLD));

    // 3. `/status` reports Temp chat: on.
    state.composer.editor.set("/status".into());
    assert!(!state.submit(&mut tx));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::StatusReport,
            ..
        }
    ));
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::WebHistoryStatus { .. },
            ..
        }
    ));
    assert!(state
        .logs()
        .contains("on (anonymous · no server chat history saved)"));

    // 4. Submitting a turn propagates `SessionMode::Temporary` in `AgentRequest`.
    state.composer.editor.set("anonymous prompt".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start command");
    };
    assert!(req.is_temporary());
    assert!(req.chat_only);
    state.turn.active = None;
    state.turn.pending = None;
    state.activity = Activity::Idle;

    // 5. Combine with Agent / YOLO modes and verify footer at 80 cols does not overflow.
    state.composer.editor.set("/mode agent".into());
    assert!(!state.submit(&mut tx));
    assert!(state.status_text(120).contains(" · AGENT · TEMP · "));
    state.composer.editor.set("/mode yolo".into());
    assert!(!state.submit(&mut tx));
    assert!(state.status_text(120).contains(" · YOLO · TEMP · "));
    let mut frame80 = Vec::new();
    state.render_frame(&mut frame80, 80, 26).unwrap();
    let frame80_str = String::from_utf8(frame80).unwrap();
    let footer_pos = frame80_str
        .find("\x1b[26;1H")
        .expect("footer ESC[26;1H cursor position");
    let footer = &frame80_str[footer_pos..];
    assert!(footer.contains("TEMP"));
    let mut in_escape = false;
    let mut printable = String::new();
    for ch in footer.chars() {
        if ch == '\x1b' {
            in_escape = true;
        } else if in_escape {
            if ch.is_ascii_alphabetic() {
                in_escape = false;
            }
        } else {
            printable.push(ch);
        }
    }
    assert!(
        unicode_width::UnicodeWidthStr::width(printable.as_str()) < 80,
        "80-col footer with TEMP must stay < 80 columns"
    );

    // 6. `/mode` remains strictly for chat/agent/yolo (no Temp option); `/mode temp` prints
    //    usage without mutating temporary mode, while `/temp` toggles it without changing agent/yolo.
    state.session.conversation_id = Some("existing-conv".into());
    state.session.conversation_temporary = Some(false);
    state.composer.editor.set("/mode".into());
    assert!(!state.submit(&mut tx));
    let mode_menu = state.picker().expect("/mode menu opened");
    assert_eq!(mode_menu.title, "Mode · current: agent (--yolo)");
    assert_eq!(mode_menu.items.len(), 3);
    assert!(mode_menu
        .items
        .iter()
        .all(|choice| !choice.label.contains("Temp")));
    overlay_key(&mut state, KeyCode::Esc, &mut tx);

    state.composer.editor.set("/mode temp".into());
    assert!(!state.submit(&mut tx));
    assert!(state.session.options.temporary);
    assert!(state.logs().contains("Usage: /mode [chat|agent|yolo]"));

    // 7. `/temp off` and `/temp on` (with normal parent warning) update state cleanly; unknown args show usage.
    state.composer.editor.set("/temp off".into());
    assert!(!state.submit(&mut tx));
    assert!(!state.session.options.temporary);
    assert!(state.session.options.agent && state.session.options.yolo);
    assert!(!state.session.preferences.as_ref().unwrap().temporary());

    state.composer.editor.set("/temp on".into());
    assert!(!state.submit(&mut tx));
    assert!(state.session.options.temporary);
    assert!(state
        .logs()
        .contains("local context instead of continuing the server chat"));

    state.composer.editor.set("/temp toggle".into());
    assert!(!state.submit(&mut tx));
    assert!(state.session.options.temporary);
    assert!(state.logs().contains("Usage: /temp [on|off]"));

    // Without preferences storage, confirmation omits misleading "persisted for future sessions".
    // Running `/temp on` during a normal first turn warns about local context, whereas running
    // `/temp on` when already in a temporary conversation omits the server-continuation warning.
    let mut ephemeral_state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    ephemeral_state.turn.active = Some("first-running-turn".into());
    ephemeral_state.session.conversation_temporary = Some(false);
    ephemeral_state.composer.editor.set("/temp on".into());
    assert!(!ephemeral_state.submit(&mut tx));
    let eph_logs = ephemeral_state.logs();
    assert!(eph_logs.contains("Temp chat: ON (anonymous · no server history saved)"));
    assert!(!eph_logs.contains("persisted for future sessions"));
    assert_eq!(
        eph_logs
            .matches("local context instead of continuing the server chat")
            .count(),
        1,
        "active first turn without parent should warn about follow-up local context"
    );
    ephemeral_state.session.conversation_temporary = Some(true);
    ephemeral_state.composer.editor.set("/temp on".into());
    assert!(!ephemeral_state.submit(&mut tx));
    assert_eq!(
        ephemeral_state
            .logs()
            .matches("local context instead of continuing the server chat")
            .count(),
        1,
        "already-temporary conversation should not emit misleading server-continuation notice"
    );

    // 8. Simulated restart restores `temporary: true` from Preferences without marking CLI override.
    let mut relaunched = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    relaunched.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    relaunched.load_model_preference();
    assert!(relaunched.session.options.temporary);
    assert!(!relaunched.session.options.overrides.contains("temporary"));
    assert!(relaunched.status_text(120).contains(" · CHAT · TEMP · "));
    relaunched.log_startup_banner();
    assert!(!relaunched
        .logs()
        .contains("Temp (anonymous, no server history)"));

    // 9. Explicit `--temp` CLI flag enables temporary mode without mutating saved `false` pref.
    let normal_prefs = Preferences::open(dir.path()).unwrap();
    normal_prefs.set_temporary(false).unwrap();
    let temp_opts = PromptOptions::parse(&["--temp".into()]).unwrap();
    let mut overridden = State::new(temp_opts);
    overridden.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    overridden.load_model_preference();
    assert!(overridden.session.options.temporary);
    assert!(overridden.session.options.overrides.contains("temporary"));
    assert!(!overridden.session.preferences.as_ref().unwrap().temporary());
    assert!(overridden.status_text(120).contains(" · CHAT · TEMP · "));
}

#[test]
fn exit_conversation_message_tracks_actual_conversation_state_and_grpc_temp_mode() {
    let (mut tx, rx) = mpsc::sync_channel(4);

    // 1. Run a normal conversation, then toggle `/temp on` before exiting without sending
    //    another turn -> exit message reflects that the saved conversation IS normal/server-stored.
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    state.composer.editor.set("normal question".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start");
    };
    assert!(!req.is_temporary());
    apply(&mut state, Update::Accepted(0));
    apply(
        &mut state,
        Update::Started {
            id: "job-normal".into(),
            conversation_id: "job-normal".into(),
        },
    );
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "job-normal".into(),
            state: "completed".into(),
            temporary: Some(false),
            final_response: "ok".into(),
            ..Default::default()
        }),
    );
    state.composer.editor.set("/temp on".into());
    assert!(!state.submit(&mut tx));
    assert!(state.session.options.temporary);
    let msg = crate::tui::input_loop::exit_conversation_message("job-normal", &state);
    assert_eq!(msg, "Session saved. Continue with: vxc --resume job-normal");

    // 2. Run `/new` then send a temporary turn, toggle `/temp off` right before exit ->
    //    exit message accurately states it was a temporary conversation (not stored on server).
    state.composer.editor.set("/new".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.session.conversation_temporary, None);
    state.composer.editor.set("/temp on".into());
    assert!(!state.submit(&mut tx));
    state.composer.editor.set("temp question".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(req2, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start");
    };
    assert!(req2.is_temporary());
    apply(&mut state, Update::Accepted(0));
    apply(
        &mut state,
        Update::Started {
            id: "job-temp".into(),
            conversation_id: "job-temp".into(),
        },
    );
    state.composer.editor.set("/temp off".into());
    assert!(!state.submit(&mut tx));
    let msg_active_temp = crate::tui::input_loop::exit_conversation_message("job-temp", &state);
    assert_eq!(
        msg_active_temp,
        "Local conversation saved (temporary mode: not stored on provider server). Continue with: vxc --resume job-temp"
    );

    // 3. gRPC remote session with temporary mode includes the temporary note too.
    apply(
        &mut state,
        Update::Status(pb::HostStatus {
            provider_connection: Some(pb::ProviderConnection {
                transport: "grpc".into(),
                connected: true,
                ..Default::default()
            }),
            ..Default::default()
        }),
    );
    let msg_grpc_temp = crate::tui::input_loop::exit_conversation_message("job-temp", &state);
    assert_eq!(
        msg_grpc_temp,
        "Session saved (temporary mode: not stored on provider server). Continue with: vxc connect --resume job-temp"
    );
}

#[test]
fn resume_normal_job_and_finished_pending_fallback_stay_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);

    let mut base_opts = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    };
    let normal_req = base_opts.agent_request("earlier normal task".into(), None);
    let normal_job = json!({
        "id": "job-normal",
        "state": "completed",
        "request": normal_req,
        "result": {"final_response": "normal answer"}
    });
    base_opts.temporary = true;
    let temp_req = base_opts.agent_request("earlier temp task".into(), None);
    let temp_job = json!({
        "id": "job-temp",
        "state": "completed",
        "request": temp_req,
        "result": {"final_response": "temp answer"}
    });

    // 1. In-session `/temp on` (without restart) + resuming normal job preserves `temporary: true`
    //    and logs the local-context explanation.
    let mut live_state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    live_state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    live_state.composer.editor.set("/temp on".into());
    assert!(!live_state.submit(&mut tx));
    apply(
        &mut live_state,
        Update::Loaded(conversation(normal_job.clone())),
    );
    assert!(live_state.session.options.temporary);
    assert_eq!(live_state.session.conversation_temporary, Some(false));
    assert!(live_state
        .logs()
        .contains("Temp chat remains ON: next turn starts a new temporary chat with local context instead of continuing the server chat"));

    // 2. Post-restart (fresh State loading saved Preferences without `overrides`) + resuming the same
    //    normal job behaves identically.
    let mut restarted_state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    restarted_state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    restarted_state.load_model_preference();
    assert!(restarted_state.session.options.temporary);
    apply(
        &mut restarted_state,
        Update::Loaded(conversation(normal_job.clone())),
    );
    assert!(restarted_state.session.options.temporary);
    assert_eq!(restarted_state.session.conversation_temporary, Some(false));

    // 3. Running `/new` or deleting the active `[temp]` conversation while saved `/temp off`
    //    restores the saved `false` default, and `[temp]` resume tags and explains the switch.
    live_state.composer.editor.set("/temp off".into());
    assert!(!live_state.submit(&mut tx));
    assert!(!live_state.session.preferences.as_ref().unwrap().temporary());
    apply(
        &mut live_state,
        Update::Loaded(conversation(temp_job.clone())),
    );
    assert!(live_state.session.options.temporary);
    assert!(live_state.logs().contains("Resumed job-temp [temp]"));
    assert!(live_state
        .logs()
        .contains("Temp chat turned ON for this resumed temporary conversation"));
    live_state.composer.editor.set("/new".into());
    assert!(!live_state.submit(&mut tx));
    assert!(!live_state.session.options.temporary);

    // Deleting the active `[temp]` parent restores saved `false`, whereas deleting another ID does not.
    apply(
        &mut live_state,
        Update::Loaded(conversation(temp_job.clone())),
    );
    assert!(live_state.session.options.temporary);
    apply(
        &mut live_state,
        Update::ConversationDeleted("other-job".into()),
    );
    assert!(live_state.session.options.temporary);
    apply(
        &mut live_state,
        Update::ConversationDeleted("job-temp".into()),
    );
    assert!(!live_state.session.options.temporary);
    assert_eq!(live_state.session.conversation_temporary, None);
    assert_eq!(live_state.session.pending_temporary, None);

    // 4. Starting TUI with `--temp`, interactively running `/temp off`, then resuming a `[temp]`
    //    job clears the CLI override so `[temp]` inheritance still protects temporary chats.
    let cli_temp_opts = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        overrides: ["temporary".to_owned()].into_iter().collect(),
        temporary: true,
        ..Default::default()
    };
    let mut started_with_cli_temp = State::new(cli_temp_opts);
    started_with_cli_temp.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    started_with_cli_temp
        .composer
        .editor
        .set("/temp off".into());
    assert!(!started_with_cli_temp.submit(&mut tx));
    assert!(!started_with_cli_temp.session.options.temporary);
    assert!(!started_with_cli_temp
        .session
        .options
        .overrides
        .contains("temporary"));
    apply(
        &mut started_with_cli_temp,
        Update::Loaded(conversation(temp_job)),
    );
    assert!(started_with_cli_temp.session.options.temporary);

    // 5. `Update::Finished` without preceding `Update::Started` or `request.temporary` falls back
    //    to `pending_temporary` and clears it.
    live_state.composer.editor.set("/temp on".into());
    assert!(!live_state.submit(&mut tx));
    live_state
        .composer
        .editor
        .set("turn without started update".into());
    assert!(!live_state.submit(&mut tx));
    let Command::Start(started_req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start");
    };
    assert!(started_req.is_temporary());
    assert_eq!(live_state.session.pending_temporary, Some(true));
    apply(&mut live_state, Update::Accepted(0));
    apply(
        &mut live_state,
        Update::Finished(TurnFinished {
            id: "job-direct-finish".into(),
            state: "completed".into(),
            final_response: "done".into(),
            ..Default::default()
        }),
    );
    assert_eq!(live_state.session.conversation_temporary, Some(true));
    assert_eq!(live_state.session.pending_temporary, None);
}

#[test]
fn consecutive_resume_temp_then_normal_does_not_sticky_temporary_state() {
    let dir = tempfile::tempdir().unwrap();
    let (_tx, _rx) = mpsc::sync_channel::<Command>(8);

    // Create a normal job and a [temp] job.
    let mut base_opts = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    };
    let normal_req = base_opts.agent_request("normal task".into(), None);
    let normal_job = json!({
        "id": "job-normal",
        "state": "completed",
        "request": normal_req,
        "result": {"final_response": "normal answer"}
    });
    base_opts.temporary = true;
    let temp_req = base_opts.agent_request("temp task".into(), None);
    let temp_job = json!({
        "id": "job-temp",
        "state": "completed",
        "request": temp_req,
        "result": {"final_response": "temp answer"}
    });

    // Scenario: saved pref is `/temp off`, no `--temp` CLI flag.
    // 1. /resume [temp] job → temporary turns ON (inheriting from job).
    // 2. /resume normal job → temporary should revert to saved false (not sticky true).
    let prefs = Preferences::open(dir.path()).unwrap();
    prefs.set_temporary(false).unwrap();

    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.load_model_preference();
    assert!(!state.session.options.temporary);

    // Resume [temp] job.
    apply(&mut state, Update::Loaded(conversation(temp_job.clone())));
    assert!(
        state.session.options.temporary,
        "must inherit temporary from [temp] job"
    );
    assert_eq!(state.session.conversation_temporary, Some(true));

    // Now resume normal job WITHOUT /new in between.
    apply(&mut state, Update::Loaded(conversation(normal_job.clone())));
    assert!(
        !state.session.options.temporary,
        "consecutive /resume of a normal job must not be sticky-temporary"
    );
    assert_eq!(state.session.conversation_temporary, Some(false));
    assert!(
        !state.logs().contains("Temp chat remains ON"),
        "should not show temp-remains notice when pref is off and job is normal"
    );

    // Verify: saved `/temp on` + resume [temp] + resume normal → temporary stays ON (pref-based).
    prefs.set_temporary(true).unwrap();
    let mut state2 = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state2.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state2.load_model_preference();
    assert!(state2.session.options.temporary);

    apply(&mut state2, Update::Loaded(conversation(temp_job)));
    assert!(state2.session.options.temporary);

    apply(&mut state2, Update::Loaded(conversation(normal_job)));
    assert!(
        state2.session.options.temporary,
        "saved /temp on must keep temporary true even when resuming normal job"
    );
    assert!(state2.logs().contains("Temp chat remains ON"));

    // Verify: `--temp` CLI flag + resume normal → temporary stays ON (CLI override).
    prefs.set_temporary(false).unwrap();
    let mut state3 = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        temporary: true,
        overrides: ["temporary".to_owned()].into_iter().collect(),
        ..Default::default()
    });
    state3.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state3.load_model_preference();
    // --temp override keeps temporary=true despite pref=false
    assert!(state3.session.options.temporary);

    let normal_req2 = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    }
    .agent_request("another normal".into(), None);
    let normal_job2 = json!({
        "id": "job-normal-2",
        "state": "completed",
        "request": normal_req2,
        "result": {"final_response": "ok"}
    });
    apply(&mut state3, Update::Loaded(conversation(normal_job2)));
    assert!(
        state3.session.options.temporary,
        "--temp CLI flag must keep temporary true when resuming normal job"
    );
}

#[test]
fn inspector_live_feed_and_bottom_space_expansion_fill_viewport() {
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "run-tall".into(),
            conversation_id: "conv-tall".into(),
        },
    );
    state.push_entry("› Run checks", Entry::prompt("Run checks"));
    apply(
        &mut state,
        ev_tool_started(1, "run-tall", 1, 0, "read_file", json!({"path": "a.rs"})),
    );
    apply(
        &mut state,
        ev_tool_finished(2, "run-tall", 1, 0, true, "fn alpha() {}", 5),
    );
    apply(
        &mut state,
        ev_tool_started(
            3,
            "run-tall",
            2,
            0,
            "edit_file",
            json!({"path": "a.rs", "old_text": "alpha", "new_text": "beta"}),
        ),
    );

    // On a tall 45-row terminal with only a short prompt above, the active inline block
    // expands to fill the empty bottom space instead of stopping at a cramped 12 rows.
    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 45).unwrap();
    let painted = *state.frame.blocks.last().unwrap();
    let insp_rect = painted.inspector.expect("inline inspector meta").rect;
    assert!(
        insp_rect.h >= 35,
        "active inline block should fill empty bottom viewport space, got {} rows",
        insp_rect.h
    );
    let rendered = state.frame.renderer.grid_text();
    assert!(rendered.contains("Live Feed"));
    assert!(rendered.contains("fn alpha() {}"));
    assert!(rendered.contains("- alpha"));
    assert!(rendered.contains("+ beta"));
    assert!(rendered.contains("[● Follow]"));

    // Clicking `[● Follow]` pins current tool (switches to single-tool mode + `[▶ Follow]`).
    let badge_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::InspectorBadge(
            painted.block_id,
            crate::tui::inspector::InspectorBadgeAction::ToggleFollow,
        ))
        .expect("clickable Follow toggle");
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: badge_rect.x,
            row: badge_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    let block_id = painted.block_id;
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    let mut pinned_out = Vec::new();
    state.render_frame(&mut pinned_out, 120, 45).unwrap();
    let pinned_str = state.frame.renderer.grid_text();
    assert!(pinned_str.contains("[▶ Follow]"));
    assert!(
        !pinned_str.contains("fn alpha() {}"),
        "single-tool view on tool #2 must show only tool #2 without tool #1 noise"
    );

    // After the turn finishes (`after_turn == Fit`), sealed block shrinks to its compact height.
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-tall".into(),
            state: "completed".into(),
            final_response: "All done".into(),
            files_changed: vec!["a.rs".into()],
            ..Default::default()
        }),
    );
    let mut done_out = Vec::new();
    state.render_frame(&mut done_out, 120, 45).unwrap();
    let sealed_rect = state
        .frame
        .blocks
        .last()
        .unwrap()
        .inspector
        .expect("sealed inline meta")
        .rect;
    assert!(
        sealed_rect.h <= 5,
        "sealed block with Fit policy should shrink to natural height, got {} rows",
        sealed_rect.h
    );
}

#[test]
fn inspector_resume_cjk_divider_alignment_and_menu_preview_revert() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = crate::tui::preferences::Preferences::open(dir.path()).unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        ..Default::default()
    });
    state.session.preferences =
        Some(crate::tui::preferences::Preferences::open(dir.path()).unwrap());
    let (mut tx, _rx) = mpsc::sync_channel(16);

    let text_part = |s: &str| pb::ContentPart {
        kind: Some(pb::content_part::Kind::Text(s.into())),
    };
    let session = pb::Session {
        id: "conv-resume-insp".into(),
        workspace_id: "ws_1".into(),
        title: "Resume inspector".into(),
        status: pb::SessionStatus::Idle as i32,
        isolation: pb::SessionIsolation::SharedDir as i32,
        profile_id: "coding".into(),
        model: Some(pb::ModelSelection {
            account_id: "default".into(),
            model: None,
            thinking: None,
        }),
        policy_override: Some(crate::agent::sandbox::ExecutionPolicy::yolo().to_proto()),
        active_run_id: None,
        worktree_path: None,
        worktree_branch: None,
        last_seq: 9,
        pending_interactions: 0,
        created_at_ms: 1,
        updated_at_ms: 30,
        temporary: false,
    };
    let items = vec![
        // Turn 1: recent full step with CJK path + ANSI output
        pb::TimelineItem {
            id: "ti-1".into(),
            session_id: "conv-resume-insp".into(),
            seq: 1,
            run_id: Some("t1".into()),
            created_at_ms: 1,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("First turn")],
                steered: false,
            })),
        },
        pb::TimelineItem {
            id: "ti-2".into(),
            session_id: "conv-resume-insp".into(),
            seq: 2,
            run_id: Some("t1".into()),
            created_at_ms: 5,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "run_shell".into(),
                    args_json: json!({"command": "echo 한글"}).to_string(),
                    ok: true,
                    output: "\x1b[31m한글결과\x1b[0m\n".into(),
                    artifacts: vec![],
                    elapsed_ms: 12,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        },
        pb::TimelineItem {
            id: "ti-3".into(),
            session_id: "conv-resume-insp".into(),
            seq: 3,
            run_id: Some("t1".into()),
            created_at_ms: 10,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![text_part("First done")],
                    model: None,
                    usage: None,
                    timing: None,
                    files_changed: vec!["문서/테스트.rs".into()],
                },
            )),
        },
        // Turn 2: cancelled turn -> ToolStatus::Cancelled
        pb::TimelineItem {
            id: "ti-4".into(),
            session_id: "conv-resume-insp".into(),
            seq: 4,
            run_id: Some("t2".into()),
            created_at_ms: 11,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("Cancelled turn")],
                steered: false,
            })),
        },
        pb::TimelineItem {
            id: "ti-5".into(),
            session_id: "conv-resume-insp".into(),
            seq: 5,
            run_id: Some("t2".into()),
            created_at_ms: 15,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "write_file".into(),
                    args_json: json!({"path": "aborted.txt", "content": "nope"}).to_string(),
                    ok: false,
                    output: String::new(),
                    artifacts: vec![],
                    elapsed_ms: 0,
                    pruned: false,
                    cancelled: true,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        },
        pb::TimelineItem {
            id: "ti-6".into(),
            session_id: "conv-resume-insp".into(),
            seq: 6,
            run_id: Some("t2".into()),
            created_at_ms: 20,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![text_part("")],
                    model: None,
                    usage: None,
                    timing: None,
                    files_changed: vec![],
                },
            )),
        },
        // Turn 3: retention-pruned turn (pruned == true)
        pb::TimelineItem {
            id: "ti-7".into(),
            session_id: "conv-resume-insp".into(),
            seq: 7,
            run_id: Some("t3".into()),
            created_at_ms: 21,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("Old pruned turn")],
                steered: false,
            })),
        },
        pb::TimelineItem {
            id: "ti-8".into(),
            session_id: "conv-resume-insp".into(),
            seq: 8,
            run_id: Some("t3".into()),
            created_at_ms: 25,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "edit_file".into(),
                    args_json: json!({"path": "legacy.rs"}).to_string(),
                    ok: true,
                    output: String::new(),
                    artifacts: vec![],
                    elapsed_ms: 25,
                    pruned: true,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        },
        pb::TimelineItem {
            id: "ti-9".into(),
            session_id: "conv-resume-insp".into(),
            seq: 9,
            run_id: Some("t3".into()),
            created_at_ms: 30,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![text_part("Old summary")],
                    model: None,
                    usage: None,
                    timing: None,
                    files_changed: vec![],
                },
            )),
        },
    ];
    let restored = crate::session_restore::reconstruct_session(
        session,
        items,
        dir.path().into(),
        "default",
        false,
    );

    state.load(restored);
    let mut out = Vec::new();
    state.render_frame(&mut out, 110, 26).unwrap();
    let rendered = String::from_utf8(out).unwrap();
    assert!(rendered.contains("Details pruned after retention"));
    assert!(
        !rendered.contains("\x1b[31m한글결과"),
        "raw ANSI escapes must be cleaned before rendering"
    );

    // Verify cancelled item status on turn 2's block.
    let has_cancelled = (1..=3).any(|raw| {
        state
            .tool_blocks
            .get(crate::tui::inspector::BlockId(raw))
            .is_some_and(|b| {
                b.items.iter().any(|i| {
                    i.as_tool().is_some_and(|t| t.tool == "write_file")
                        && i.status() == crate::tui::inspector::ToolStatus::Cancelled
                })
            })
    });
    assert!(
        has_cancelled,
        "cancelled turn missing observation must restore as ToolStatus::Cancelled"
    );

    // Verify `/inspector` command args + interactive menu live preview & Esc revert + Enter save.
    state.composer.editor.set("/inspector side".into());
    state.submit(&mut tx);
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Side
    );
    assert_eq!(
        prefs.inspector_config().mode,
        crate::tui::layout::InspectorMode::Side
    );

    state.composer.editor.set("/inspector".into());
    state.submit(&mut tx);
    assert!(state.inspector_overlay().is_some());
    // Shift mode right (Side -> Off) for live preview, then Esc reverts to Side.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Off
    );
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Side
    );
    assert_eq!(
        prefs.inspector_config().mode,
        crate::tui::layout::InspectorMode::Side
    );

    // Open menu again, shift right (Side -> Off), press Enter -> saved!
    state.composer.editor.set("/inspector".into());
    state.submit(&mut tx);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Off
    );
    assert_eq!(
        prefs.inspector_config().mode,
        crate::tui::layout::InspectorMode::Off
    );
}

#[test]
fn side_mode_first_tool_activation_preserves_scroll_anchor_and_unread_badge() {
    let mut state = State::new(PromptOptions::default());
    state.layout.inspector.mode = crate::tui::layout::InspectorMode::Side;
    for i in 1..=40 {
        state.log(&format!(
            "conversation entry {i:02} with plenty of prose text"
        ));
    }

    // Before any tool block exists, Side mode keeps 100% full transcript width.
    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 24).unwrap();
    let layout_before = state.frame.layout().unwrap().clone();
    assert!(layout_before
        .pane(crate::tui::layout::PaneId::Inspector)
        .is_none());
    assert_eq!(
        layout_before
            .pane(crate::tui::layout::PaneId::Transcript)
            .unwrap()
            .w,
        120
    );

    // User scrolls up in the conversation.
    state.scroll_transcript(true, 10, 120, 24);
    state.render_frame(&mut out, 120, 24).unwrap();
    assert_eq!(state.scroll.offset, 10);
    assert!(!state.scroll.has_unread_below);

    // First tool call activates Side split (width 120 -> transcript_left < 120) cleanly.
    apply(
        &mut state,
        Update::Started {
            id: "run-side-transition".into(),
            conversation_id: "conv-side".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-side-transition",
            1,
            0,
            "read_file",
            json!({"path": "src/main.rs"}),
        ),
    );
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let layout_after = state.frame.layout().unwrap().clone();
    assert!(layout_after
        .pane(crate::tui::layout::PaneId::Inspector)
        .is_some());
    assert!(
        layout_after
            .pane(crate::tui::layout::PaneId::Transcript)
            .unwrap()
            .w
            < 120
    );
    assert!(
        state.scroll.offset > 0,
        "scroll position must remain scrolled up across Side split activation"
    );
    assert!(
        state.scroll.has_unread_below,
        "new tool arrival must mark unread below across width change"
    );
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);
}

#[test]
fn shift_tab_toggles_chat_and_agent_only_and_preserves_draft_and_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = Preferences::open(dir.path()).unwrap();
    let mut init_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
    init_pol.set_pack(crate::core::model::PACK_BROWSER, false);
    init_pol.set_pack(crate::core::model::PACK_DELEGATE, false);
    prefs.set_execution_policy(init_pol).unwrap();

    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.load_model_preference();
    let (mut tx, rx) = mpsc::sync_channel(8);

    let backtab = event::Event::Key(event::KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    let shift_tab = event::Event::Key(event::KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT));
    let repeat_backtab = event::Event::Key(event::KeyEvent::new_with_kind(
        KeyCode::BackTab,
        KeyModifiers::SHIFT,
        event::KeyEventKind::Repeat,
    ));

    // 1. Default CHAT -> Shift+Tab -> AGENT -> Shift+Tab -> CHAT (never YOLO), keeping draft intact.
    assert!(!state.session.options.agent);
    assert!(!state.session.options.yolo);
    assert!(!state.session.yolo_toggle_armed);
    state.composer.editor.set("keep this draft".into());
    let logs_before = state.logs();

    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent);
    assert!(!state.session.options.yolo);
    assert!(state.status_text(120).contains(" · AGENT · "));
    assert_eq!(state.composer.editor.text, "keep this draft");
    assert_eq!(
        state.logs(),
        logs_before,
        "Shift+Tab must not spam the transcript"
    );

    // Repeat events must not rapid-flip the mode.
    crate::tui::input_loop::handle_input(&mut state, repeat_backtab, &mut tx).unwrap();
    assert!(state.session.options.agent && !state.session.options.yolo);

    // Ctrl+Shift+Tab / Alt+Shift+Tab are ignored.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(
            KeyCode::BackTab,
            KeyModifiers::SHIFT | KeyModifiers::CONTROL,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(state.session.options.agent);

    // Kitty-style KeyCode::Tab + SHIFT also toggles back to CHAT.
    crate::tui::input_loop::handle_input(&mut state, shift_tab.clone(), &mut tx).unwrap();
    assert!(!state.session.options.agent);
    assert!(!state.session.options.yolo);
    assert!(state.status_text(120).contains(" · CHAT · "));
    assert_eq!(state.composer.editor.text, "keep this draft");

    // 2. Active tool block is not sealed when toggling mode mid-turn.
    apply(
        &mut state,
        Update::Started {
            id: "run-toggle".into(),
            conversation_id: "conv-toggle".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(1, "run-toggle", 1, 0, "read_file", json!({"path": "a.rs"})),
    );
    assert!(state.tool_blocks.active_block().is_some());
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent && !state.session.options.yolo);
    assert!(
        state.tool_blocks.active_block().is_some(),
        "Shift+Tab must not prematurely seal an active tool block"
    );
    // Mid-turn mode toggle emits a live UpdateSession RPC for the active session.
    let (sync_tag, sync_req) = unwrap_rpc(rx.try_recv().unwrap());
    assert!(matches!(
        sync_tag,
        RpcTag::SyncSessionPolicy { ref session_id, .. } if session_id == "conv-toggle"
    ));
    assert!(matches!(
        sync_req,
        RpcRequest::UpdateSession(pb::UpdateSessionRequest { ref id, .. }) if id == "conv-toggle"
    ));
    state.turn.active = None;
    state.activity = Activity::Idle;

    // 3. Modals (open menu, history clear confirmation, inspector zoom) do not toggle mode;
    //    menus use Shift+Tab to move selection upward.
    state.overlay = Some(Overlay::Picker(SimpleMenu::new(
        "Test menu",
        vec![
            SimpleMenuItem {
                label: "first".into(),
                value: PickerAction::Temporary(false),
            },
            SimpleMenuItem {
                label: "second".into(),
                value: PickerAction::Temporary(true),
            },
        ],
        1,
    )));
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert_eq!(state.picker().unwrap().selected, 0);
    assert!(state.session.options.agent);
    overlay_key(&mut state, KeyCode::Esc, &mut tx);

    state.open_history_clear();
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent);
    state.overlay = None;

    state.layout.zoomed_pane = Some(crate::tui::layout::PaneId::Inspector);
    state.focus = crate::tui::reducer::FocusTarget::Pane(crate::tui::layout::PaneId::Inspector);
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent);
    state.exit_zoom();

    // 4. `--agent --no-shell` preserves CLI `--no-shell` across AGENT <-> CHAT toggles.
    let opts = PromptOptions::parse(&[
        "-C".into(),
        dir.path().display().to_string(),
        "--agent".into(),
        "--no-shell".into(),
    ])
    .unwrap();
    let mut no_shell_state = State::new(opts);
    no_shell_state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    no_shell_state.load_model_preference();
    assert!(no_shell_state.session.options.agent);
    assert!(!no_shell_state.session.options.yolo);
    assert!(no_shell_state.session.options.no_shell);
    assert!(!no_shell_state
        .session
        .options
        .effective_policy()
        .has_pack(crate::core::model::PACK_SHELL));

    crate::tui::input_loop::handle_input(&mut no_shell_state, backtab.clone(), &mut tx).unwrap();
    assert!(!no_shell_state.session.options.agent);
    crate::tui::input_loop::handle_input(&mut no_shell_state, shift_tab, &mut tx).unwrap();
    assert!(no_shell_state.session.options.agent);
    assert!(!no_shell_state.session.options.yolo);
    assert!(no_shell_state.session.options.no_shell);
    assert!(!no_shell_state
        .session
        .options
        .effective_policy()
        .has_pack(crate::core::model::PACK_SHELL));
    assert!(rx.try_recv().is_err());
}

#[test]
fn shift_tab_toggles_chat_and_yolo_only_when_explicitly_opted_in() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);
    let backtab = event::Event::Key(event::KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));

    // 1. Explicit CLI `--yolo` arms CHAT <-> YOLO toggle.
    let yolo_opts = PromptOptions::parse(&[
        "-C".into(),
        dir.path().display().to_string(),
        "--yolo".into(),
    ])
    .unwrap();
    let mut cli_yolo = State::new(yolo_opts);
    cli_yolo.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    cli_yolo.load_model_preference();
    assert!(cli_yolo.session.options.agent && cli_yolo.session.options.yolo);
    assert!(cli_yolo.session.yolo_toggle_armed);

    crate::tui::input_loop::handle_input(&mut cli_yolo, backtab.clone(), &mut tx).unwrap();
    assert!(!cli_yolo.session.options.agent && !cli_yolo.session.options.yolo);
    assert!(cli_yolo.status_text(120).contains(" · CHAT · "));
    cli_yolo.composer.editor.set("quick chat".into());
    cli_yolo.submit(&mut tx);
    let Command::Start(chat_req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start");
    };
    assert!(chat_req.chat_only);
    assert!(chat_req.policy_override.is_none());
    cli_yolo.turn.active = None;
    cli_yolo.turn.pending = None;
    cli_yolo.activity = Activity::Idle;

    crate::tui::input_loop::handle_input(&mut cli_yolo, backtab.clone(), &mut tx).unwrap();
    assert!(cli_yolo.session.options.agent && cli_yolo.session.options.yolo);
    assert!(cli_yolo.status_text(120).contains(" · YOLO · "));
    assert!(cli_yolo.session.options.effective_policy().is_yolo());
    cli_yolo.composer.editor.set("back to yolo".into());
    cli_yolo.submit(&mut tx);
    let Command::Start(yolo_req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Start");
    };
    assert!(!yolo_req.chat_only);
    assert!(yolo_req
        .policy_override
        .as_ref()
        .is_some_and(|p| p.is_yolo()));
    cli_yolo.turn.active = None;
    cli_yolo.turn.pending = None;
    cli_yolo.activity = Activity::Idle;

    // Explicit `/mode agent` disarms YOLO and resets to default policy when no saved prefs exist.
    cli_yolo.composer.editor.set("/mode agent".into());
    cli_yolo.submit(&mut tx);
    assert!(cli_yolo.session.options.agent && !cli_yolo.session.options.yolo);
    assert!(!cli_yolo.session.yolo_toggle_armed);
    assert_eq!(
        cli_yolo.session.options.effective_policy(),
        crate::agent::sandbox::ExecutionPolicy::default_coding()
    );
    crate::tui::input_loop::handle_input(&mut cli_yolo, backtab.clone(), &mut tx).unwrap();
    assert!(!cli_yolo.session.options.agent);
    crate::tui::input_loop::handle_input(&mut cli_yolo, backtab.clone(), &mut tx).unwrap();
    assert!(cli_yolo.session.options.agent && !cli_yolo.session.options.yolo);
    assert!(cli_yolo.status_text(120).contains(" · AGENT · "));

    // 2. Explicit `--yolo --no-shell` does NOT arm YOLO toggle (CLI already disabled yolo).
    let yolo_no_shell = PromptOptions::parse(&[
        "-C".into(),
        dir.path().display().to_string(),
        "--yolo".into(),
        "--no-shell".into(),
    ])
    .unwrap();
    let mut constrained = State::new(yolo_no_shell);
    assert!(constrained.session.options.agent && !constrained.session.options.yolo);
    assert!(!constrained.session.yolo_toggle_armed);
    crate::tui::input_loop::handle_input(&mut constrained, backtab.clone(), &mut tx).unwrap();
    assert!(!constrained.session.options.agent);
    crate::tui::input_loop::handle_input(&mut constrained, backtab.clone(), &mut tx).unwrap();
    assert!(constrained.session.options.agent && !constrained.session.options.yolo);

    // 3. Explicit `/mode yolo` (and `/mode` menu) arms CHAT <-> YOLO; restricting `/permissions` disarms it.
    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    state.load_model_preference();
    state.composer.editor.set("/mode yolo".into());
    state.submit(&mut tx);
    assert!(
        state.session.options.agent
            && state.session.options.yolo
            && state.session.yolo_toggle_armed
    );

    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(!state.session.options.agent && !state.session.options.yolo);
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent && state.session.options.yolo);

    // Toggle to CHAT, then restrict `/permissions readonly` -> disarms YOLO!
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(!state.session.options.agent);
    state.composer.editor.set("/permissions readonly".into());
    state.submit(&mut tx);
    assert!(!state.session.yolo_toggle_armed);
    crate::tui::input_loop::handle_input(&mut state, backtab.clone(), &mut tx).unwrap();
    assert!(state.session.options.agent && !state.session.options.yolo);
    assert_eq!(
        state.session.options.effective_policy(),
        crate::agent::sandbox::ExecutionPolicy::read_only()
    );

    // 4. Implicit `/resume` of a prior YOLO conversation does NOT arm YOLO toggle:
    //    Shift+Tab leaves YOLO -> CHAT -> safe AGENT (with saved policy restored).
    let prefs = Preferences::open(dir.path()).unwrap();
    let mut saved_edit = crate::agent::sandbox::ExecutionPolicy::default_coding();
    saved_edit.set_pack(crate::core::model::PACK_SHELL, false);
    saved_edit.set_pack(crate::core::model::PACK_BROWSER, false);
    saved_edit.set_pack(crate::core::model::PACK_DELEGATE, false);
    prefs.set_execution_policy(saved_edit.clone()).unwrap();

    let mut resumed = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    resumed.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    resumed.load_model_preference();

    let yolo_session = pb::Session {
        id: "conv-yolo".into(),
        workspace_id: "ws_1".into(),
        title: "old yolo task".into(),
        status: pb::SessionStatus::Idle as i32,
        isolation: pb::SessionIsolation::SharedDir as i32,
        profile_id: "coding".into(),
        model: Some(pb::ModelSelection {
            account_id: "default".into(),
            model: None,
            thinking: None,
        }),
        policy_override: Some(crate::agent::sandbox::ExecutionPolicy::yolo().to_proto()),
        active_run_id: None,
        worktree_path: None,
        worktree_branch: None,
        last_seq: 2,
        pending_interactions: 0,
        created_at_ms: 1,
        updated_at_ms: 2,
        temporary: false,
    };
    let yolo_restored = crate::session_restore::RestoredSession {
        session: yolo_session,
        workspace: dir.path().into(),
        account_id: "default".into(),
        last_seq: 2,
        truncated: false,
        turns: vec![crate::session_restore::RestoredTurn {
            run_id: Some("turn-yolo".into()),
            state: "completed".into(),
            prompt: "old yolo task".into(),
            steered_prompts: Vec::new(),
            activities: Vec::new(),
            final_response: "done".into(),
            files_changed: Vec::new(),
            model: None,
            usage: None,
            error: None,
            created_at_ms: 1,
        }],
    };
    apply(&mut resumed, Update::Loaded(Box::new(yolo_restored)));
    assert!(resumed.session.options.agent && resumed.session.options.yolo);
    assert!(
        !resumed.session.yolo_toggle_armed,
        "resuming a YOLO conversation must not implicitly arm Shift+Tab YOLO toggle"
    );

    crate::tui::input_loop::handle_input(&mut resumed, backtab.clone(), &mut tx).unwrap();
    assert!(!resumed.session.options.agent && !resumed.session.options.yolo);
    crate::tui::input_loop::handle_input(&mut resumed, backtab, &mut tx).unwrap();
    assert!(resumed.session.options.agent && !resumed.session.options.yolo);
    assert_eq!(resumed.session.options.effective_policy(), saved_edit);

    // 5. Resuming a YOLO session followed directly by a normal session (`policy_override: None`)
    //    must reset policy to saved/default and never leak YOLO.
    let mut yolo_then_normal = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    yolo_then_normal.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    yolo_then_normal.load_model_preference();
    let yolo_again = crate::session_restore::RestoredSession {
        session: pb::Session {
            id: "conv-yolo-2".into(),
            workspace_id: "ws_1".into(),
            title: "yolo".into(),
            status: pb::SessionStatus::Idle as i32,
            isolation: pb::SessionIsolation::SharedDir as i32,
            profile_id: "coding".into(),
            model: Some(pb::ModelSelection {
                account_id: "default".into(),
                model: None,
                thinking: None,
            }),
            policy_override: Some(crate::agent::sandbox::ExecutionPolicy::yolo().to_proto()),
            active_run_id: None,
            worktree_path: None,
            worktree_branch: None,
            last_seq: 2,
            pending_interactions: 0,
            created_at_ms: 1,
            updated_at_ms: 2,
            temporary: false,
        },
        workspace: dir.path().into(),
        account_id: "default".into(),
        last_seq: 2,
        truncated: false,
        turns: vec![],
    };
    apply(&mut yolo_then_normal, Update::Loaded(Box::new(yolo_again)));
    assert!(yolo_then_normal.session.options.yolo);
    assert!(yolo_then_normal
        .session
        .options
        .effective_policy()
        .is_yolo());

    let normal_session = crate::session_restore::RestoredSession {
        session: pb::Session {
            id: "conv-normal".into(),
            workspace_id: "ws_1".into(),
            title: "normal".into(),
            status: pb::SessionStatus::Idle as i32,
            isolation: pb::SessionIsolation::SharedDir as i32,
            profile_id: "coding".into(),
            model: Some(pb::ModelSelection {
                account_id: "default".into(),
                model: None,
                thinking: None,
            }),
            policy_override: None,
            active_run_id: None,
            worktree_path: None,
            worktree_branch: None,
            last_seq: 2,
            pending_interactions: 0,
            created_at_ms: 3,
            updated_at_ms: 4,
            temporary: false,
        },
        workspace: dir.path().into(),
        account_id: "default".into(),
        last_seq: 2,
        truncated: false,
        turns: vec![],
    };
    apply(
        &mut yolo_then_normal,
        Update::Loaded(Box::new(normal_session)),
    );
    assert!(!yolo_then_normal.session.options.yolo);
    assert!(!yolo_then_normal
        .session
        .options
        .effective_policy()
        .is_yolo());
    assert_eq!(
        yolo_then_normal.session.options.effective_policy(),
        saved_edit
    );
}

#[test]
fn footer_shows_peer_workspace_ascii_alerts_next_to_daemon_and_filters_self() {
    let mut state = State::new(PromptOptions {
        workspace: std::path::PathBuf::from("/tmp/k/a"),
        ..PromptOptions::default()
    });
    use crate::tui::reducer::{WorkspaceAlert, WorkspaceAlertKind};
    state.daemon.status = Some(pb::HostStatus {
        provider_connection: Some(pb::ProviderConnection {
            transport: "local".into(),
            connected: true,
            ..Default::default()
        }),
        accounts: vec![pb_account("acc", "gemini-web", "ready")],
        ..Default::default()
    });
    state.daemon.peer_alerts = vec![
        WorkspaceAlert {
            workspace: "/tmp/k/a".into(),
            kind: WorkspaceAlertKind::Approval,
        },
        WorkspaceAlert {
            workspace: "/tmp/b".into(),
            kind: WorkspaceAlertKind::Approval,
        },
        WorkspaceAlert {
            workspace: "/tmp/k/c".into(),
            kind: WorkspaceAlertKind::Failed,
        },
        WorkspaceAlert {
            workspace: "/tmp/k/d".into(),
            kind: WorkspaceAlertKind::Completed,
        },
    ];

    let bar = state.status_text(120);
    assert!(!bar.contains("?a"), "own workspace must be excluded: {bar}");
    assert!(
        bar.contains("?b !c +1  local"),
        "expected peer ASCII alerts right next to daemon badge, got: {bar}"
    );

    // Duplicate basenames disambiguate with parent dir; completed shows `*`.
    state.daemon.peer_alerts = vec![
        WorkspaceAlert {
            workspace: "/tmp/k/app".into(),
            kind: WorkspaceAlertKind::Approval,
        },
        WorkspaceAlert {
            workspace: "/tmp/work/app".into(),
            kind: WorkspaceAlertKind::Completed,
        },
    ];
    let dup_bar = state.status_text(120);
    assert!(
        dup_bar.contains("?k/app *work/app  local"),
        "expected disambiguated basenames with `*` for completed, got: {dup_bar}"
    );
}

#[test]
fn vim_menu_keys_permissions_auto_toggle_and_pace_default_high() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, _rx) = mpsc::sync_channel(8);
    let key = |code| event::Event::Key(event::KeyEvent::new(code, KeyModifiers::NONE));

    // 1. Default pace is Os on Linux (index 3, isolated Xvfb) and High elsewhere (index 2).
    #[cfg(target_os = "linux")]
    let (expected_pace, expected_idx) = (crate::gemini::HumanPace::Os, 3usize);
    #[cfg(not(target_os = "linux"))]
    let (expected_pace, expected_idx) = (crate::gemini::HumanPace::High, 2usize);
    assert_eq!(crate::gemini::HumanPace::default(), expected_pace);
    state.composer.editor.set("/pace".into());
    state.submit(&mut tx);
    assert_eq!(state.picker().unwrap().selected, expected_idx);
    // Vim 'k' moves up, 'j' moves down.
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char('k')), &mut tx).unwrap();
    assert_eq!(state.picker().unwrap().selected, expected_idx - 1);
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char('j')), &mut tx).unwrap();
    assert_eq!(state.picker().unwrap().selected, expected_idx);
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Esc), &mut tx).unwrap();

    // 2. /permissions: j/k moves, Space toggles use, 'a'/l toggles auto-approve.
    state.composer.editor.set("/permissions".into());
    state.submit(&mut tx);
    // Move to `edit` (index 1) with 'j'.
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char('j')), &mut tx).unwrap();
    assert_eq!(state.permissions_overlay().unwrap().selected, 1);
    // Toggle edit auto-approve ON with 'a'.
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char('a')), &mut tx).unwrap();
    assert!(state.permissions_overlay().unwrap().row_labels()[1]
        .starts_with("[x] use  [x] auto   edit"));
    // Toggle edit use OFF with Space -> shows [-] auto.
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char(' ')), &mut tx).unwrap();
    assert!(state.permissions_overlay().unwrap().row_labels()[1]
        .starts_with("[ ] use  [-] auto   edit"));
    // Toggle auto ON with 'l' while use is OFF -> re-enables both use and auto!
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Char('l')), &mut tx).unwrap();
    assert!(state.permissions_overlay().unwrap().row_labels()[1]
        .starts_with("[x] use  [x] auto   edit"));
    // Save with Enter.
    crate::tui::input_loop::handle_input(&mut state, key(KeyCode::Enter), &mut tx).unwrap();
    assert!(state
        .session
        .options
        .effective_policy()
        .has_pack(crate::core::model::PACK_FS_EDIT));
    assert!(state
        .session
        .options
        .effective_policy()
        .is_pack_auto_approved(crate::core::model::PACK_FS_EDIT));
}

#[test]
fn tui_shell_rules_always_key_click_persistence_and_permissions_subcommands() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = Preferences::open(dir.path()).unwrap();
    let mut init_shell_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
    init_shell_pol.approval.shell_rules.deny = vec!["git push".into()];
    prefs.set_execution_policy(init_shell_pol).unwrap();

    // 1. TUI load_model_preference in --yolo mode must preserve saved shell_rules.deny.
    let yolo_opts = PromptOptions {
        agent: true,
        yolo: true,
        ..Default::default()
    };
    let mut yolo_state = State::new(yolo_opts);
    yolo_state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    yolo_state.load_model_preference();
    assert_eq!(
        yolo_state
            .session
            .options
            .effective_policy()
            .approval
            .shell_rules
            .deny,
        vec!["git push".to_owned()]
    );

    // 2. /permissions subcommands and preset transitions preserve shell_rules.
    let mut state = State::new(PromptOptions::default());
    state.session.preferences = Some(prefs);
    state.load_model_preference();
    let (mut tx, rx) = mpsc::sync_channel(8);

    state
        .composer
        .editor
        .set("/permissions allow git status".into());
    state.submit(&mut tx);
    assert_eq!(
        state.session.options.policy.approval.shell_rules.allow,
        vec!["git status".to_owned()]
    );

    state.composer.editor.set("/permissions readonly".into());
    state.submit(&mut tx);
    assert_eq!(
        state.session.options.policy.approval.shell_rules.deny,
        vec!["git push".to_owned()]
    );
    assert_eq!(
        state.session.options.policy.approval.shell_rules.allow,
        vec!["git status".to_owned()]
    );

    state.composer.editor.set("/permissions rules".into());
    state.submit(&mut tx);
    assert!(state.logs().contains("git status") && state.logs().contains("git push"));

    // 3. start_process and blacklisted commands (find) do NOT offer [A] Always.
    state.turn.active = Some("agent-a".into());
    apply(
        &mut state,
        ev_approval(
            1,
            "ap-no-always",
            1,
            None,
            &[
                ("start_process", json!({"command": "cargo test"})),
                ("run_shell", json!({"command": "find . -name '*.rs'"})),
            ],
        ),
    );
    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 24).unwrap();
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ApprovalAlways)
        .is_none());
    // Pressing 'a' does not approve when no rememberable prefixes exist.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(rx.try_recv().is_err());
    state.composer.editor.set(String::new());
    state.respond_tool_approval(false, &mut tx);
    let _ = rx.try_recv().unwrap();

    // 4. Homogeneous shell batch [run_shell("cargo test --lib")] offers [A] Always (cargo test)
    //    and clicking [A] persists "cargo test" + sends AllowSession with PolicyGrant.shell_allow.
    apply(
        &mut state,
        ev_approval(
            2,
            "ap-shell",
            2,
            None,
            &[("run_shell", json!({"command": "cargo test --lib"}))],
        ),
    );
    out.clear();
    state.render_frame(&mut out, 100, 24).unwrap();
    let always_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ApprovalAlways)
        .expect("[A] Always hitbox must be present");
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: always_rect.x + 1,
            row: always_rect.y,
            modifiers: KeyModifiers::NONE,
        }),
        &mut tx,
    )
    .unwrap();
    match unwrap_rpc(rx.try_recv().unwrap()).1 {
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) => {
            assert_eq!(interaction_id, "ap-shell");
            assert_eq!(d.action, pb::ApprovalAction::AllowSession as i32);
            assert_eq!(
                d.grant.as_ref().map(|g| g.shell_allow.clone()),
                Some(vec!["cargo test".to_owned()])
            );
        }
        _ => panic!("expected Respond AllowSession with PolicyGrant.shell_allow"),
    }
    assert!(state
        .session
        .options
        .policy
        .approval
        .shell_rules
        .allow
        .contains(&"cargo test".to_owned()));
    let reloaded = Preferences::open(dir.path())
        .unwrap()
        .execution_policy()
        .unwrap();
    assert!(reloaded
        .approval
        .shell_rules
        .allow
        .contains(&"cargo test".to_owned()));

    // 5. Missing pattern on `/permissions allow` prints exact subcommand usage.
    state.composer.editor.set("/permissions allow".into());
    state.submit(&mut tx);
    assert!(state.logs().contains("Usage: /permissions allow <pattern>"));

    // 6. Updating shell_rules under --yolo does NOT overwrite persisted capability settings.
    let cap_dir = tempfile::tempdir().unwrap();
    let cap_prefs = Preferences::open(cap_dir.path()).unwrap();
    let mut cap_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
    cap_pol.set_pack(crate::core::model::PACK_FS_EDIT, false);
    cap_pol.set_pack(crate::core::model::PACK_SHELL, false);
    cap_pol.approval.shell_rules.deny = vec!["git push".into()];
    cap_prefs.set_execution_policy(cap_pol).unwrap();
    let yolo_rule_opts = PromptOptions {
        agent: true,
        yolo: true,
        ..Default::default()
    };
    let mut yolo_rule_state = State::new(yolo_rule_opts);
    yolo_rule_state.session.preferences = Some(cap_prefs);
    yolo_rule_state.load_model_preference();
    yolo_rule_state
        .composer
        .editor
        .set("/permissions allow cargo check".into());
    yolo_rule_state.submit(&mut tx);
    let after_yolo_save = Preferences::open(cap_dir.path())
        .unwrap()
        .execution_policy()
        .unwrap();
    assert!(
        !after_yolo_save.has_pack(crate::core::model::PACK_FS_EDIT),
        "saved edit capability must not be overwritten by --yolo"
    );
    assert!(
        !after_yolo_save.has_pack(crate::core::model::PACK_SHELL),
        "saved shell capability must not be overwritten by --yolo"
    );
    assert!(after_yolo_save
        .approval
        .shell_rules
        .allow
        .contains(&"cargo check".to_owned()));
}

#[test]
fn sandbox_net_presets_sync_shell_and_web_fetch_modes() {
    use crate::agent::sandbox::NetworkMode;

    let (mut tx, _rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        agent: true,
        ..Default::default()
    });

    state.composer.editor.set("/sandbox net public".into());
    state.submit(&mut tx);
    let public_pol = state.session.options.effective_policy();
    assert_eq!(
        public_pol.sandbox.network.shell_mode,
        NetworkMode::AllowPublic
    );
    assert_eq!(
        public_pol.sandbox.network.web_fetch_mode,
        NetworkMode::AllowPublic
    );

    state.composer.editor.set("/sandbox net allowlist".into());
    state.submit(&mut tx);
    let allowlist_pol = state.session.options.effective_policy();
    assert_eq!(
        allowlist_pol.sandbox.network.shell_mode,
        NetworkMode::Allowlist
    );
    assert_eq!(
        allowlist_pol.sandbox.network.web_fetch_mode,
        NetworkMode::Allowlist
    );

    state.composer.editor.set("/sandbox net off".into());
    state.submit(&mut tx);
    let off_pol = state.session.options.effective_policy();
    assert_eq!(off_pol.sandbox.network.shell_mode, NetworkMode::Off);
    assert_eq!(
        off_pol.sandbox.network.web_fetch_mode,
        NetworkMode::Allowlist
    );

    // Under `strict` (`web_fetch_mode = Off`), `/sandbox net off` must NOT raise `web_fetch_mode` to Allowlist.
    state.composer.editor.set("/sandbox strict".into());
    state.submit(&mut tx);
    assert_eq!(
        state
            .session
            .options
            .effective_policy()
            .sandbox
            .network
            .web_fetch_mode,
        NetworkMode::Off
    );
    state.composer.editor.set("/sandbox net off".into());
    state.submit(&mut tx);
    assert_eq!(
        state
            .session
            .options
            .effective_policy()
            .sandbox
            .network
            .web_fetch_mode,
        NetworkMode::Off
    );
}

#[test]
fn mid_turn_chat_switch_does_not_overwrite_active_agent_run_and_stale_sync_err_does_not_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        agent: true,
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    apply(
        &mut state,
        Update::Started {
            id: "run-seq".into(),
            conversation_id: "conv-seq".into(),
        },
    );

    // 1. Mid-turn `/mode chat` applies on next turn only — must NOT emit UpdateSession mid-run,
    //    and subsequent `/sandbox` or `/permissions` while chat is queued must not push Chat either.
    state.composer.editor.set("/mode chat".into());
    state.submit(&mut tx);
    assert!(!state.session.options.agent);
    assert!(rx.try_recv().is_err());

    state.composer.editor.set("/sandbox net public".into());
    state.submit(&mut tx);
    assert!(rx.try_recv().is_err());

    // 2. Back to agent + `/permissions deny rm -rf` emits SyncSessionPolicy with ShellRules disk rollback.
    state.composer.editor.set("/mode agent".into());
    state.submit(&mut tx);
    let (tag_agent, _) = unwrap_rpc(rx.try_recv().unwrap());

    state.composer.editor.set("/permissions deny rm -rf".into());
    state.submit(&mut tx);
    let (tag_deny, _) = unwrap_rpc(rx.try_recv().unwrap());
    assert!(state
        .session
        .options
        .policy
        .approval
        .shell_rules
        .deny
        .contains(&"rm -rf".to_owned()));

    // 3. Stale out-of-order rejection for earlier `tag_agent` must NOT roll back newer `rm -rf` rule.
    apply(
        &mut state,
        Update::Rpc {
            tag: tag_agent,
            result: Err("stale error".into()),
        },
    );
    assert!(state
        .session
        .options
        .policy
        .approval
        .shell_rules
        .deny
        .contains(&"rm -rf".to_owned()));

    // 4. Latest `tag_deny` rejection rolls back both memory AND persisted disk preferences.
    apply(
        &mut state,
        Update::Rpc {
            tag: tag_deny,
            result: Err("permission denied".into()),
        },
    );
    assert!(!state
        .session
        .options
        .policy
        .approval
        .shell_rules
        .deny
        .contains(&"rm -rf".to_owned()));
    let saved_after_rollback = Preferences::open(dir.path())
        .unwrap()
        .execution_policy()
        .unwrap();
    assert!(!saved_after_rollback
        .approval
        .shell_rules
        .deny
        .contains(&"rm -rf".to_owned()));
}

#[test]
fn mid_turn_yolo_syncs_session_policy_and_warns_with_rollback_on_daemon_rejection() {
    let (mut tx, rx) = mpsc::sync_channel(8);
    let mut state = State::new(PromptOptions {
        agent: true,
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Started {
            id: "run-live".into(),
            conversation_id: "conv-live".into(),
        },
    );

    state.composer.editor.set("/mode yolo".into());
    state.submit(&mut tx);
    assert!(state.session.options.yolo);
    assert!(state.logs().contains("applied to the active turn"));

    let (tag, req) = unwrap_rpc(rx.try_recv().unwrap());
    let RpcRequest::UpdateSession(update_req) = req else {
        panic!("expected UpdateSession RPC");
    };
    assert_eq!(update_req.id, "conv-live");
    assert!(crate::agent::sandbox::ExecutionPolicy::from_proto(
        update_req.policy_override.as_ref().unwrap()
    )
    .is_yolo());

    // Simulate remote daemon rejecting non-LOCAL_OWNER --yolo escalation.
    apply(
        &mut state,
        Update::Rpc {
            tag,
            result: Err(
                "UpdateSession(policy_override) is restricted to local IPC (LOCAL_OWNER)".into(),
            ),
        },
    );
    assert!(
        !state.session.options.yolo,
        "rejected UpdateSession must roll back local yolo state"
    );
    assert!(
        !state.session.yolo_toggle_armed,
        "rejected UpdateSession must disarm yolo toggle"
    );
    assert!(
        state
            .logs()
            .contains("rejected by daemon: UpdateSession(policy_override) is restricted to local IPC (LOCAL_OWNER)"),
        "TUI must surface warning when daemon rejects policy update"
    );
}

#[test]
fn permissions_modal_four_state_display_isolated_toggle_and_session_updated_sync() {
    use crate::agent::sandbox::ExecutionPolicy;
    use crate::core::model::{PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_SHELL};
    use crate::tui::features::policy::{pack_auto_state, PackAutoState, PermissionsOverlay};

    // 1. auto_in_sandbox() displays shell and browser honestly as Partial `[~]`.
    let auto_pol = ExecutionPolicy::auto_in_sandbox();
    assert_eq!(
        pack_auto_state(&auto_pol, PACK_FS_READ),
        PackAutoState::Full
    );
    assert_eq!(
        pack_auto_state(&auto_pol, PACK_FS_EDIT),
        PackAutoState::Full
    );
    assert_eq!(
        pack_auto_state(&auto_pol, PACK_SHELL),
        PackAutoState::Partial
    );
    assert_eq!(
        pack_auto_state(&auto_pol, PACK_BROWSER),
        PackAutoState::Partial
    );
    assert_eq!(
        pack_auto_state(&auto_pol, PACK_DELEGATE),
        PackAutoState::Full
    );

    let mut overlay = PermissionsOverlay::new(auto_pol, 3); // row 3 = browser
    let labels_before = overlay.row_labels();
    assert!(
        labels_before[2].contains("[~] auto"),
        "{}",
        labels_before[2]
    );
    assert!(
        labels_before[3].contains("[~] auto"),
        "{}",
        labels_before[3]
    );
    assert!(labels_before[3].contains("auto: web_fetch, browser_fetch; ask: browser_control"));

    // 2. Toggling browser [~] -> [x] -> [ ] has ZERO side effects on shell ([~] preserved!).
    overlay.toggle_auto();
    assert_eq!(
        pack_auto_state(&overlay.policy, PACK_BROWSER),
        PackAutoState::Full
    );
    assert_eq!(
        pack_auto_state(&overlay.policy, PACK_SHELL),
        PackAutoState::Partial,
        "toggling browser must not mutate shell's partial auto state"
    );
    overlay.toggle_auto();
    assert_eq!(
        pack_auto_state(&overlay.policy, PACK_BROWSER),
        PackAutoState::Manual
    );
    assert_eq!(
        pack_auto_state(&overlay.policy, PACK_SHELL),
        PackAutoState::Partial
    );

    // 3. SessionUpdated event syncs TUI in-memory session policy so /permissions reflects it.
    let mut state = State::new(PromptOptions {
        agent: true,
        ..Default::default()
    });
    apply(
        &mut state,
        Update::Started {
            id: "run-sync".into(),
            conversation_id: "ses-sync".into(),
        },
    );
    let mut updated_pol = ExecutionPolicy::default_coding();
    updated_pol.set_tool_auto_approved("web_fetch", true);
    updated_pol.set_tool_auto_approved("browser_fetch", true);
    apply(
        &mut state,
        ev(
            1,
            pb::session_event::Payload::SessionUpdated(pb::Session {
                id: "ses-sync".into(),
                policy_override: Some(updated_pol.to_proto()),
                ..Default::default()
            }),
        ),
    );
    assert_eq!(
        pack_auto_state(&state.session.options.policy, PACK_BROWSER),
        PackAutoState::Partial
    );

    // 4. InteractionResolved updates Activity::AwaitingApproval.has_always for remaining queue item.
    apply(
        &mut state,
        ev_approval(
            2,
            "ap-1",
            1,
            None,
            &[("browser_fetch", json!({"url": "https://example.com"}))],
        ),
    );
    apply(
        &mut state,
        ev_approval(
            3,
            "ap-2",
            1,
            None,
            &[
                (
                    "edit_file",
                    json!({"path": "a.rs", "old_text": "a", "new_text": "b"}),
                ),
                ("run_shell", json!({"command": "echo hi"})),
            ],
        ),
    );
    assert_eq!(
        state.activity,
        Activity::AwaitingApproval { has_always: true }
    );
    apply(
        &mut state,
        ev(
            4,
            pb::session_event::Payload::InteractionResolved(pb::Interaction {
                id: "ap-1".into(),
                resolution: Some(pb::InteractionResolution {
                    resolved_by: Some(pb::InputOrigin {
                        channel_id: "system:policy".into(),
                        actor_id: "policy_update".into(),
                        actor_name: "Policy Update".into(),
                        external_message_id: None,
                    }),
                    resolved_at_ms: 1,
                    decision: Some(pb::interaction_resolution::Decision::ToolApproval(
                        pb::ToolApprovalDecision {
                            action: pb::ApprovalAction::AllowOnce as i32,
                            ..Default::default()
                        },
                    )),
                }),
                ..Default::default()
            }),
        ),
    );
    // Front is now ap-2 (heterogeneous mix -> always_allow = None -> has_always = false).
    assert_eq!(
        state.activity,
        Activity::AwaitingApproval { has_always: false }
    );

    // 5. Regression #7: pack_auto_state & row_labels reflect deny_tools even when pack is auto-approved,
    // and toggle_auto cleanly turns off pack auto-approval instead of getting stuck in Partial.
    let mut denied_pol = ExecutionPolicy::default_coding();
    denied_pol.set_pack_auto_approved(PACK_BROWSER, true);
    denied_pol.set_tool_denied("browser_control", true);
    assert_eq!(
        pack_auto_state(&denied_pol, PACK_BROWSER),
        PackAutoState::Partial
    );
    let mut ov_deny = PermissionsOverlay::new(denied_pol, 0);
    let browser_row = ov_deny
        .row_labels()
        .into_iter()
        .find(|r| r.contains("browser"))
        .expect("browser row");
    assert!(browser_row.contains("[~] auto"), "got: {browser_row}");
    assert!(
        browser_row.contains("deny: browser_control"),
        "got: {browser_row}"
    );
    let browser_idx = ov_deny
        .row_labels()
        .iter()
        .position(|r| r.contains("browser"))
        .unwrap();
    ov_deny.selected = browser_idx;
    ov_deny.toggle_auto();
    assert!(
        !ov_deny.policy.is_pack_auto_approved(PACK_BROWSER),
        "toggling auto on pack-auto+deny Partial row must turn pack auto off"
    );

    // 6. Regression #4: in-flight SyncSessionPolicy blocks stale SessionUpdated, and settled
    // SessionUpdated synchronizes no_shell and yolo flags alongside policy.
    state.session.pending_policy_syncs = 1;
    let mut stale_pol = ExecutionPolicy::default_coding();
    stale_pol.set_pack(PACK_SHELL, false);
    apply(
        &mut state,
        ev(
            5,
            pb::session_event::Payload::SessionUpdated(pb::Session {
                id: "ses-sync".into(),
                policy_override: Some(stale_pol.to_proto()),
                ..Default::default()
            }),
        ),
    );
    assert!(
        state.session.options.policy.has_pack(PACK_SHELL),
        "stale SessionUpdated must be ignored while SyncSessionPolicy is in-flight"
    );

    state.session.pending_policy_syncs = 0;
    state.session.options.yolo = true;
    apply(
        &mut state,
        ev(
            6,
            pb::session_event::Payload::SessionUpdated(pb::Session {
                id: "ses-sync".into(),
                policy_override: Some(stale_pol.to_proto()),
                ..Default::default()
            }),
        ),
    );
    assert!(!state.session.options.policy.has_pack(PACK_SHELL));
    assert!(state.session.options.no_shell);
    assert!(!state.session.options.yolo);

    // 7. Regression #5: mixed InteractionResolved (action: Deny + per_call_actions AllowOnce)
    // transitions activity to Working rather than Thinking(None).
    let mut mixed_per_call = std::collections::HashMap::new();
    mixed_per_call.insert("s1_c0".to_string(), pb::ApprovalAction::AllowOnce as i32);
    mixed_per_call.insert("s1_c1".to_string(), pb::ApprovalAction::Deny as i32);
    apply(
        &mut state,
        ev(
            7,
            pb::session_event::Payload::InteractionResolved(pb::Interaction {
                id: "ap-2".into(),
                resolution: Some(pb::InteractionResolution {
                    resolved_by: Some(pb::InputOrigin {
                        channel_id: "system:policy".into(),
                        actor_id: "policy_update".into(),
                        actor_name: "Policy Update".into(),
                        external_message_id: None,
                    }),
                    resolved_at_ms: 2,
                    decision: Some(pb::interaction_resolution::Decision::ToolApproval(
                        pb::ToolApprovalDecision {
                            action: pb::ApprovalAction::Deny as i32,
                            per_call_actions: mixed_per_call,
                            ..Default::default()
                        },
                    )),
                }),
                ..Default::default()
            }),
        ),
    );
    assert_eq!(state.activity, Activity::Working);
}
