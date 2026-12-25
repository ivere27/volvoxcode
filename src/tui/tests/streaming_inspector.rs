use super::*;

#[test]
fn subagent_dynamic_status_lines_appear_update_and_disappear_on_completion() {
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "master-run".into(),
            conversation_id: "master-run".into(),
        },
    );
    assert_eq!(state.subagent_rows(26), 0);
    assert!(state.subagent_status_lines(100).is_empty());

    // Spawn two concurrent worker sub-agents.
    apply(
        &mut state,
        ev_subagent(
            1,
            "sub-1",
            "Trace auth flow",
            "started",
            "Inspect src/auth.rs",
        ),
    );
    apply(
        &mut state,
        ev_subagent(
            2,
            "sub-2",
            "Run RPC contract",
            "started",
            "Inspect tests/rpc_contract.rs",
        ),
    );
    assert_eq!(state.subagent_rows(26), 2);
    let lines = state.subagent_status_lines(100);
    assert_eq!(lines.len(), 2);
    assert!(
        lines[0].contains("#1 [Trace auth flow]") && lines[0].contains("Inspect src/auth.rs"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains("#2 [Run RPC contract]")
            && lines[1].contains("Inspect tests/rpc_contract.rs"),
        "{}",
        lines[1]
    );

    // Progress updates individual worker line in place.
    apply(
        &mut state,
        ev_subagent(
            3,
            "sub-1",
            "Trace auth flow",
            "step 2",
            "read_file src/auth.rs",
        ),
    );
    let lines = state.subagent_status_lines(100);
    assert!(
        lines[0].contains("#1 [Trace auth flow]") && lines[0].contains("read_file src/auth.rs"),
        "{}",
        lines[0]
    );

    // When worker #1 finishes, its line is removed immediately and only 1 line remains.
    apply(
        &mut state,
        ev_subagent(4, "sub-1", "Trace auth flow", "completed", ""),
    );
    assert_eq!(state.subagent_rows(26), 1);
    let lines = state.subagent_status_lines(100);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].contains("[Run RPC contract]"));

    // When worker #2 finishes, all dynamic sub-agent lines disappear.
    apply(
        &mut state,
        ev_subagent(5, "sub-2", "Run RPC contract", "completed", ""),
    );
    assert_eq!(state.subagent_rows(26), 0);
    assert!(state.subagent_status_lines(100).is_empty());
}

#[test]
fn thinking_stage_updates_phase_and_transient_preview_without_debug_mode() {
    let mut state = State::new(PromptOptions::default());
    assert_eq!(state.debug.level, 0);

    apply(
        &mut state,
        Update::Started {
            id: "job-think".into(),
            conversation_id: "job-think".into(),
        },
    );
    let mut initial_frame = Vec::new();
    state.render_frame(&mut initial_frame, 100, 24).unwrap();
    let initial_rendered = String::from_utf8(initial_frame).unwrap();
    assert!(initial_rendered.contains("working... · Esc: interrupt"));
    assert!(!state.status_text(120).contains("running"));

    apply(
        &mut state,
        ev_stage(
            1,
            "job-think",
            "thinking",
            "Gemini Web thinking (42s): Analyzing build.rs",
        ),
    );
    assert_eq!(state.activity.label(), "thinking (42s): Analyzing build.rs");
    assert_eq!(
        state.turn.thinking_preview,
        "Gemini Web thinking (42s): Analyzing build.rs"
    );
    // Bottom status bar does not duplicate live thinking text.
    assert!(!state.status_text(120).contains("thinking"));
    // Transcript itself stays clean (no duplicate "○ Gemini Web thinking" row).
    let preview_lines: String = state
        .transcript_lines(100)
        .into_iter()
        .flat_map(|line| line.into_iter().map(|s| s.text))
        .collect();
    assert!(!preview_lines.contains("Gemini Web thinking"));

    apply(&mut state, ev_text_delta(2, "job-think", "Answer starts"));
    assert!(state.turn.thinking_preview.is_empty());
    let stream_lines: String = state
        .transcript_lines(100)
        .into_iter()
        .flat_map(|line| line.into_iter().map(|s| s.text))
        .collect();
    assert!(!stream_lines.contains("Gemini Web thinking (42s)"));
    assert!(stream_lines.contains("Answer starts"));
}

#[test]
fn live_thinking_line_appears_above_prompt_in_rendered_frame() {
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "job-live-think".into(),
            conversation_id: "job-live-think".into(),
        },
    );
    apply(
        &mut state,
        ev_stage(
            1,
            "job-live-think",
            "thinking",
            "Gemini Web thinking (7s): Inspecting Cargo dependencies",
        ),
    );
    let mut frame = Vec::new();
    state.render_frame(&mut frame, 100, 24).unwrap();
    let rendered = String::from_utf8(frame).unwrap();
    let matches = rendered
        .matches("thinking (7s): Inspecting Cargo dependencies")
        .count();
    assert_eq!(
        matches, 1,
        "expected thinking text exactly once (above prompt), count={matches}"
    );
    assert!(rendered.contains("thinking (7s): Inspecting Cargo dependencies · Esc: interrupt"));
}

#[test]
fn tool_approval_batch_review_hint_input_scroll_and_repeat_guard() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        agent: true,
        yolo: false,
        ..Default::default()
    };
    opts.policy.set_pack(crate::core::model::PACK_FS_EDIT, true);
    opts.policy.set_pack(crate::core::model::PACK_SHELL, true);
    assert!(opts
        .agent_request("task".into(), None)
        .policy_override
        .as_ref()
        .is_some_and(|p| !p.is_yolo()));
    opts.yolo = true;
    assert!(opts
        .agent_request("task".into(), None)
        .policy_override
        .as_ref()
        .is_some_and(|p| p.is_yolo()));

    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        agent: true,
        yolo: false,
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(16);
    apply(
        &mut state,
        Update::Started {
            id: "agent-ap".into(),
            conversation_id: "conv-ap".into(),
        },
    );

    // 1. Batch tool_approval_requested populates ToolBlock without duplicate transcript dump.
    apply(
        &mut state,
        ev_approval(
            1,
            "ap-1",
            1,
            None,
            &[
                (
                    "edit_file",
                    json!({"path": "src/main.rs", "old_text": "old_line()", "new_text": "new_line()"}),
                ),
                ("run_shell", json!({"command": "cargo check"})),
            ],
        ),
    );
    assert_eq!(state.turn.tool_approvals.len(), 1);
    // Heterogeneous batch [edit_file, run_shell] intentionally disables [A] to prevent ambiguous side effects.
    assert_eq!(
        state.activity,
        Activity::AwaitingApproval { has_always: false }
    );
    assert!(!state.needs_animation());
    assert!(
        !state.logs().contains("Review 2 tool(s)"),
        "legacy duplicate approval dump must not appear in transcript logs"
    );
    let active_block = state.tool_blocks.active_block().expect("active tool block");
    assert_eq!(active_block.items.len(), 2);
    assert_eq!(active_block.items[0].as_tool().unwrap().tool, "edit_file");
    assert_eq!(active_block.items[1].as_tool().unwrap().tool, "run_shell");

    // Wide split (100 cols) renders tool list + continuous right Inspector Live Feed with BOTH pending tools!
    let mut wide_ap = Vec::new();
    state.render_frame(&mut wide_ap, 100, 24).unwrap();
    let wide_str = String::from_utf8(wide_ap).unwrap();
    assert!(wide_str.contains("edit_file"));
    assert!(wide_str.contains("run_shell"));
    assert!(wide_str.contains("approve 2 tools"));
    assert!(wide_str.contains("old_line()") && wide_str.contains("cargo check"));

    // Narrow single-column (< min_split_width) renders safe inline approval preview + Ctrl+O hint.
    let mut narrow_ap = Vec::new();
    state.render_frame(&mut narrow_ap, 80, 24).unwrap();
    let narrow_ap_str = String::from_utf8(narrow_ap).unwrap();
    assert!(narrow_ap_str.contains("- old_line()"));
    assert!(narrow_ap_str.contains("+ new_line()"));
    assert!(narrow_ap_str.contains("$ cargo check"));
    assert!(narrow_ap_str.contains("Ctrl+O: full view"));

    // 2. Queued subagent approval shows queued count in hint bar; rendered frame displays [Y]/[N].
    apply(
        &mut state,
        ev_approval(
            2,
            "ap-2",
            2,
            Some("worker: scan"),
            &[("read_file", json!({"path": "Cargo.toml"}))],
        ),
    );
    assert_eq!(state.turn.tool_approvals.len(), 2);

    let mut frame = Vec::new();
    state.render_frame(&mut frame, 100, 24).unwrap();
    let frame_str = String::from_utf8(frame).unwrap();
    assert!(frame_str.contains("[Y] Approve"));
    assert!(frame_str.contains("[N] Reject"));
    assert!(frame_str.contains("2 tools"));
    assert!(frame_str.contains("(+1 queued)"));

    // 3. KeyEventKind::Repeat on 'y' must neither respond nor insert into editor.
    let repeat_y = event::KeyEvent {
        code: KeyCode::Char('y'),
        modifiers: KeyModifiers::NONE,
        kind: event::KeyEventKind::Repeat,
        state: event::KeyEventState::NONE,
    };
    assert!(!crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(repeat_y),
        &mut tx
    )
    .unwrap());
    assert!(rx.try_recv().is_err());
    assert!(state.composer.editor.text.is_empty());
    assert_eq!(state.turn.tool_approvals.len(), 2);

    // 4. Press 'Y' approves only the front batch ("ap-1"), leaving "ap-2" queued; Press 'n' rejects "ap-2".
    let press_upper_y = event::KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::NONE);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(press_upper_y), &mut tx)
        .unwrap();
    match unwrap_rpc(rx.try_recv().unwrap()).1 {
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) => {
            assert_eq!(interaction_id, "ap-1");
            assert_eq!(d.action, pb::ApprovalAction::AllowOnce as i32);
        }
        _ => panic!("expected Respond AllowOnce for ap-1"),
    }
    assert!(state.composer.editor.text.is_empty());
    assert_eq!(state.turn.tool_approvals.len(), 1);
    // ap-2 is a homogeneous write_file batch -> server offers [A] Session (edit).
    assert_eq!(
        state.activity,
        Activity::AwaitingApproval { has_always: true }
    );

    // Replay of resolved event for ap-1 is suppressed via answered_approvals.
    let logs_before_replay = state.logs();
    apply(&mut state, ev_approval_resolved(3, "ap-1", true));
    assert_eq!(state.logs(), logs_before_replay);

    let press_n = event::KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(press_n), &mut tx).unwrap();
    match unwrap_rpc(rx.try_recv().unwrap()).1 {
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) => {
            assert_eq!(interaction_id, "ap-2");
            assert_eq!(d.action, pb::ApprovalAction::Deny as i32);
        }
        _ => panic!("expected Respond Deny for ap-2"),
    }
    assert!(state.turn.tool_approvals.is_empty());
    assert_eq!(state.activity, Activity::Thinking(None));
    assert_eq!(
        state.tool_blocks.active_block().unwrap().items[2].status(),
        crate::tui::inspector::ToolStatus::Rejected
    );

    // 5. While pending, scrolling up keeps BOTH [Y]/[N] and clickable scroll-bottom button, and Esc cancels.
    for i in 1..=30 {
        state.log(&format!("context line {i}"));
    }
    apply(
        &mut state,
        ev_approval(
            4,
            "ap-3",
            3,
            None,
            &[("write_file", json!({"path": "x.txt", "content": "hi"}))],
        ),
    );
    state.scroll_transcript(true, 8, 100, 20);
    let mut scrolled_frame = Vec::new();
    state.render_frame(&mut scrolled_frame, 100, 20).unwrap();
    let scrolled_str = state.frame.renderer.grid_text();
    assert!(scrolled_str.contains("[Y] Approve"));
    assert!(scrolled_str.contains("[N] Reject"));
    assert!(
        scrolled_str.contains("[ ↓ "),
        "expected scroll button alongside approval hint while scrolled up"
    );
    let btn_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .expect("clickable bottom button must remain active while approval pending");
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: btn_rect.x,
            row: btn_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 0);

    let esc = event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(esc), &mut tx).unwrap();
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()).1,
        RpcRequest::CancelRun(pb::CancelRunRequest { session_id, .. }) if session_id == "agent-ap"
    ));
}

#[test]
fn tool_approval_shortcut_ignored_while_typing_and_duplicate_or_narrow_handled() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        agent: true,
        yolo: false,
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(16);
    apply(
        &mut state,
        Update::Started {
            id: "agent-guard".into(),
            conversation_id: "conv-guard".into(),
        },
    );

    let make_req = || {
        ev_approval(
            1,
            "ap-dup",
            1,
            None,
            &[("run_shell", json!({"command": "cargo test"}))],
        )
    };
    apply(&mut state, make_req());
    let logs_once = state.logs();
    let item_count_once = state.tool_blocks.active_block().unwrap().items.len();
    // Duplicate approval_id must not re-log, enqueue, or duplicate ToolBlock items.
    apply(&mut state, make_req());
    assert_eq!(state.turn.tool_approvals.len(), 1);
    assert_eq!(state.logs(), logs_once);
    assert_eq!(
        state.tool_blocks.active_block().unwrap().items.len(),
        item_count_once
    );

    // Typing 'y' while composer already has draft text must not approve the tool batch.
    state.composer.editor.set("please check ".into());
    let press_y = event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(press_y), &mut tx).unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(state.turn.tool_approvals.len(), 1);
    assert!(state.composer.editor.text.ends_with('y'));

    // Narrow scrolled frame must still show [Y] Approve / [N] Reject instead of hiding behind scroll badge.
    for i in 1..=25 {
        state.log(&format!("line {i}"));
    }
    state.scroll_transcript(true, 6, 36, 16);
    let mut narrow_frame = Vec::new();
    state.render_frame(&mut narrow_frame, 36, 16).unwrap();
    let narrow_str = String::from_utf8(narrow_frame).unwrap();
    assert!(narrow_str.contains("[Y] Approve"));
    assert!(narrow_str.contains("[N] Reject"));
}

#[test]
fn inspector_block_sealing_preserves_multistep_prose_and_merges_consecutive_tools() {
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "run-order".into(),
            conversation_id: "conv-order".into(),
        },
    );
    state.push_entry("› Inspect files", Entry::prompt("Inspect files"));

    // Consecutive tool steps without prose stay merged into ONE ToolBlock.
    apply(
        &mut state,
        ev_tool_started(1, "run-order", 1, 0, "read_file", json!({"path": "a.rs"})),
    );
    apply(
        &mut state,
        ev_tool_finished(2, "run-order", 1, 0, true, "fn a() {}", 5),
    );
    apply(
        &mut state,
        ev_tool_started(
            3,
            "run-order",
            2,
            0,
            "grep_search",
            json!({"pattern": "foo"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(4, "run-order", 2, 0, true, "a.rs:1:foo", 7),
    );
    assert_eq!(state.tool_blocks.active_block().unwrap().items.len(), 2);

    // Mid-turn prose seals block 1 BEFORE pushing prose.
    apply(
        &mut state,
        ev_assistant_msg(5, "run-order", "MID_TURN_PROSE_MARKER"),
    );
    assert!(state.tool_blocks.active_block().is_none());

    // Step 3 starts a fresh block 2 after mid-turn prose.
    apply(
        &mut state,
        ev_tool_started(
            6,
            "run-order",
            3,
            0,
            "edit_file",
            json!({"path": "a.rs", "old_text": "a", "new_text": "b"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(7, "run-order", 3, 0, true, "ok", 9),
    );

    // Final response seals block 2 BEFORE pushing final response.
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-order".into(),
            state: "completed".into(),
            final_response: "FINAL_RESPONSE_MARKER".into(),
            files_changed: vec!["a.rs".into()],
            ..Default::default()
        }),
    );
    assert!(state.tool_blocks.active_block().is_none());

    let lines: Vec<String> = state
        .transcript_lines(120)
        .into_iter()
        .map(|l| l.into_iter().map(|s| s.text).collect::<String>())
        .collect();
    let pos = |needle: &str| {
        lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle} in:\n{}", lines.join("\n")))
    };
    let p_read = pos("read_file");
    let p_grep = pos("grep_search");
    let p_mid = pos("MID_TURN_PROSE_MARKER");
    let p_edit = pos("edit_file");
    let p_final = pos("FINAL_RESPONSE_MARKER");
    assert!(
        p_read < p_grep && p_grep < p_mid && p_mid < p_edit && p_edit < p_final,
        "chronological order violated: read={p_read}, grep={p_grep}, mid={p_mid}, edit={p_edit}, final={p_final}"
    );
}

#[test]
fn inspector_mouse_wheel_click_follow_separation_and_divider_drag_resize() {
    let dir = tempfile::tempdir().unwrap();
    let prefs = crate::tui::preferences::Preferences::open(dir.path()).unwrap();
    let mut state = State::new(PromptOptions::default());
    state.session.preferences =
        Some(crate::tui::preferences::Preferences::open(dir.path()).unwrap());
    for i in 1..=30 {
        state.log(&format!("prior line {i}"));
    }
    apply(
        &mut state,
        Update::Started {
            id: "run-mouse".into(),
            conversation_id: "conv-mouse".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-mouse",
            1,
            0,
            "run_shell",
            json!({"command": "seq 1 40"}),
        ),
    );
    let long_out = (1..=40)
        .map(|i| format!("output-row-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    apply(
        &mut state,
        ev_tool_finished(2, "run-mouse", 1, 0, true, &long_out, 15),
    );
    apply(
        &mut state,
        ev_tool_started(
            3,
            "run-mouse",
            2,
            0,
            "read_file",
            json!({"path": "Cargo.toml"}),
        ),
    );

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 24).unwrap();
    let block_id = state.tool_blocks.focused_id().unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);

    // 1. Click tool #0 in left list -> selected=0, follow_tool=false.
    let item0_row = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::SelectToolItem(block_id, 0))
        .expect("item 0 hitbox")
        .y;
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: item0_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);

    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let painted = *state.frame.blocks.last().unwrap();
    let insp_rect = painted.inspector.expect("inline inspector meta").rect;
    let div_x = painted.divider_x.expect("inline divider x");

    // 2. Right Inspector mouse wheel scrolls ONLY Inspector (scroll_from_bottom > 0, transcript scroll stays 0).
    state.scroll_wheel_at(true, insp_rect.x + 2, insp_rect.y + 2, 120, 24);
    assert!(state.tool_blocks.get(block_id).unwrap().scroll_from_bottom > 0);
    assert_eq!(state.scroll.offset, 0);
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    assert!(state.frame.renderer.grid_text().contains("[▶ Follow "));

    // 3. Scroll Inspector back to bottom (scroll_from_bottom == 0): follow_tool MUST STAY false!
    state.scroll_wheel_at(false, insp_rect.x + 2, insp_rect.y + 2, 120, 24);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);

    // New tool starts -> selection must NOT jump away from tool #0!
    apply(
        &mut state,
        ev_tool_started(
            4,
            "run-mouse",
            3,
            0,
            "find_files",
            json!({"pattern": "*.rs"}),
        ),
    );
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);

    // Clicking `[▶ Follow]` badge jumps straight back to latest tool #2 and re-enables live Follow!
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let badge_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::InspectorBadge(
            block_id,
            crate::tui::inspector::InspectorBadgeAction::ToggleFollow,
        ))
        .expect("clickable Follow badge");
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: badge_rect.x,
            row: badge_rect.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 2);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );

    // 4. Left pane mouse wheel scrolls Transcript without touching Inspector scroll_from_bottom.
    state.scroll_wheel_at(true, 2, insp_rect.y + 1, 120, 24);
    assert!(state.scroll.offset > 0);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );
    state.reset_scroll();
    state.render_frame(&mut out, 120, 24).unwrap();

    // 5. Divider drag resizes width_pct clamped 35..=70 and persists to Preferences on Up.
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: div_x,
            row: insp_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.frame.active_drag.is_some());
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 40, // right side ~ 80/120 = 66%
            row: insp_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.layout.inspector.width_pct >= 60 && state.layout.inspector.width_pct <= 70);
    let dragged_pct = state.layout.inspector.width_pct;
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 40,
            row: insp_rect.y + 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.frame.active_drag.is_none());
    assert_eq!(prefs.inspector_config().width_pct, dragged_pct);
}

#[test]
fn inspector_keyboard_shortcuts_zoom_modal_priority_and_selection_copy() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(16);
    apply(
        &mut state,
        Update::Started {
            id: "run-keys".into(),
            conversation_id: "conv-keys".into(),
        },
    );
    let big_body = (1..=50)
        .map(|i| format!("zoom-body-line-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n");
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-keys",
            1,
            0,
            "read_file",
            json!({"path": "src/lib.rs"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(2, "run-keys", 1, 0, true, &big_body, 10),
    );
    apply(
        &mut state,
        ev_approval(
            3,
            "ap-zoom",
            2,
            None,
            &[("run_shell", json!({"command": "echo hi"}))],
        ),
    );

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 24).unwrap();
    let block_id = state.tool_blocks.focused_id().unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);

    // Pressing `→` while already in Live Feed stays pinned in Live Feed.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);

    // Empty composer `←` from Live Feed steps to the latest (max) tool #1 (follow_tool = false),
    // then another `←` moves to tool #0, and further `←` stays clamped at #0.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert!(state.composer.editor.text.is_empty());

    // Pressing `→` steps to last tool #1 (manual), then `→` enters Live Feed, and repeated `→` stays pinned!
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);

    // Non-empty composer keeps `←`/`→` purely for cursor movement without altering Inspector.
    state.composer.editor.set("draft".into());
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);

    // Alt+Z is removed (does not open zoom); Ctrl+O opens zoom even while composer has draft text!
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('z'), KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_inspector_zoom());
    state.composer.editor.set(String::new());

    // Move back to tool #0 (50 lines): Live Feed -> Left (#1) -> Left (#0),
    // then verify Alt+Up / Alt+PgDn scroll + Alt+L Follow toggle.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    assert!(!state.tool_blocks.get(block_id).unwrap().follow_tool);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);

    state.render_frame(&mut out, 120, 24).unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Up, KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().scroll_from_bottom > 0);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::PageDown, KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );

    // Alt+L resumes Follow -> jumps to latest tool #1; Alt+L again pins manual mode.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('l'), KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);

    // Select tool #0 again (Live Feed -> Left (#1) -> Left (#0)) and verify Alt+I toggles Off <-> Inline without losing manual selection.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Off
    );
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('i'), KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(
        state.layout.inspector.mode,
        crate::tui::layout::InspectorMode::Inline
    );

    // Ctrl+O opens fullscreen Inspector overlay (preserving any draft text in composer).
    state.composer.editor.set("keep draft".into());
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(state.is_inspector_zoom());
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    assert!(String::from_utf8_lossy(&out).contains("Ctrl+O/Esc close"));

    // Inside Ctrl+O overlay: plain char does NOT leak to hidden composer; Up scrolls zoom;
    // `→` switches tool; `f` toggles Follow; `Y` approves pending batch; `Esc` closes WITHOUT cancelling run!
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.composer.editor.text, "keep draft");

    // At width=120 (>= 100), Master-Detail Zoom starts with Tree focus; Tab switches to Detail so Up scrolls.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.inspector_zoom_scroll() > 0);

    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Right, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);

    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);

    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()).1,
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) if interaction_id == "ap-zoom" && d.action == pb::ApprovalAction::AllowOnce as i32
    ));

    // Esc closes overlay WITHOUT cancelling active run and keeps composer draft intact.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_inspector_zoom());
    assert_eq!(state.composer.editor.text, "keep draft");
    assert!(
        rx.try_recv().is_err(),
        "Esc must close overlay before cancelling run"
    );
    state.composer.editor.set(String::new());

    // SelectionTarget::Inspector drag selects Inspector body text (single-tool view on tool #0: Live Feed -> #1 -> #0).
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 1);
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.tool_blocks.get(block_id).unwrap().selected.item, 0);
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let painted = *state.frame.blocks.last().unwrap();
    let meta = painted.inspector.unwrap();
    let rect = meta.rect;
    let body_row = rect.y + meta.header_rows;
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x + 1,
            row: body_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Inspector(InspectorSelectionKind::Inline(
            block_id
        )))
    );
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rect.x + 26,
            row: body_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    let selected_text = state.frame.selection().unwrap().text().unwrap_or_default();
    assert!(
        selected_text.contains("zoom-body-line"),
        "expected Inspector body text, got: {selected_text:?}"
    );
    state.clear_selection();

    // SelectionTarget::Transcript drag preserves right Inspector rendering!
    state.log("selectable transcript text");
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let transcript_rect = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    let text_row = (transcript_rect.y..transcript_rect.bottom())
        .find(|&y| {
            state
                .frame
                .renderer
                .grid_row_text(y)
                .contains("selectable transcript text")
        })
        .expect("selectable transcript row");
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: text_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Transcript)
    );
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 22,
            row: text_row,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state
        .frame
        .selection()
        .and_then(|s| s.text())
        .is_some_and(|t| t.contains("selectable")));
    out.clear();
    state.render_frame(&mut out, 120, 24).unwrap();
    let during_drag = state.frame.renderer.grid_text();
    assert!(
        during_drag.contains("Inspector ·"),
        "left transcript selection drag must preserve right Inspector pane"
    );
}

#[test]
fn needs_animation_stops_when_idle_awaiting_approval_and_resumes_when_running() {
    let mut state = State::new(PromptOptions::default());
    assert!(!state.busy());
    assert!(!state.needs_animation());

    apply(
        &mut state,
        Update::Started {
            id: "run-anim".into(),
            conversation_id: "conv-anim".into(),
        },
    );
    assert!(state.busy());
    assert!(state.needs_animation());

    // Pending approval with no running tools or active stream -> busy() true, needs_animation() false!
    apply(
        &mut state,
        ev_approval(
            1,
            "ap-idle",
            1,
            None,
            &[("run_shell", json!({"command": "ls"}))],
        ),
    );
    assert!(state.busy());
    assert!(!state.needs_animation());
    state.scroll.has_unread_below = true;
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::NewOutput);

    // Once a tool starts running -> needs_animation() resumes!
    apply(
        &mut state,
        ev_tool_started(2, "run-anim", 1, 0, "run_shell", json!({"command": "ls"})),
    );
    assert!(state.needs_animation());
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);
}

#[test]
fn tool_approval_buttons_are_clickable_and_alt_y_n_work_while_drafting() {
    let mut state = State::new(PromptOptions::default());
    let (mut tx, rx) = mpsc::sync_channel(8);
    state.turn.active = Some("run-click".into());
    state.composer.editor.set("typing follow-up prompt".into());
    for (idx, id) in ["ap-1", "ap-2", "ap-3"].into_iter().enumerate() {
        apply(
            &mut state,
            ev_approval(
                idx as u64 + 1,
                id,
                idx + 1,
                None,
                &[("run_shell", json!({"command": "echo hi"}))],
            ),
        );
    }

    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 24).unwrap();
    let approve_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ApprovalApprove)
        .expect("approve hitbox");
    let _always_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ApprovalAlways)
        .expect("always hitbox for echo");
    let reject_rect = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ApprovalReject)
        .expect("reject hitbox");
    let row = approve_rect.y;
    let (ay_start, ay_end) = (approve_rect.x, approve_rect.right());
    let (rn_start, rn_end) = (reject_rect.x, reject_rect.right());
    assert_eq!(reject_rect.y, row);
    assert!(ay_end < rn_start, "gap between Approve and Reject buttons");

    // Clicking the gap between [Y] Approve and [N] Reject does not trigger approval.
    let gap_mouse = event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: ay_end,
        row,
        modifiers: KeyModifiers::NONE,
    };
    assert!(!state.approval_mouse(gap_mouse, &mut tx));
    assert!(rx.try_recv().is_err());

    // Clicking green [Y] Approve approves ap-1 while keeping composer draft intact.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: ay_start + 1,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()).1,
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) if interaction_id == "ap-1" && d.action == pb::ApprovalAction::AllowOnce as i32
    ));
    assert_eq!(state.composer.editor.text, "typing follow-up prompt");

    // Re-render and click red [N] Reject -> rejects ap-2 while keeping draft intact.
    out.clear();
    state.render_frame(&mut out, 100, 24).unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Mouse(event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rn_start + 1,
            row,
            modifiers: KeyModifiers::NONE,
        }),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()).1,
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) if interaction_id == "ap-2" && d.action == pb::ApprovalAction::Deny as i32
    ));
    assert_eq!(state.composer.editor.text, "typing follow-up prompt");

    // Alt+Y approves ap-3 even while draft text is in the composer.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT)),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(
        unwrap_rpc(rx.try_recv().unwrap()).1,
        RpcRequest::Respond(pb::RespondInteractionRequest {
            interaction_id,
            decision: Some(pb::respond_interaction_request::Decision::ToolApproval(d)),
            ..
        }) if interaction_id == "ap-3" && d.action == pb::ApprovalAction::AllowOnce as i32
    ));
    assert_eq!(state.composer.editor.text, "typing follow-up prompt");
    assert!(rn_end > rn_start);
}

#[test]
fn tui_always_approval_shows_full_command_list_without_plus_truncation() {
    let mut state = State::new(PromptOptions {
        agent: true,
        ..Default::default()
    });
    state.turn.active = Some("agent-a".into());
    apply(
        &mut state,
        ev_approval(
            1,
            "ap-multi-cmd",
            1,
            None,
            &[(
                "run_shell",
                json!({"command": "cat Cargo.toml && grep name Cargo.toml || git status"}),
            )],
        ),
    );

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 24).unwrap();
    let hint_rect = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap();
    let hint_text = state.frame.renderer.grid_row_text(hint_rect.y);
    assert!(
        hint_text.contains("[A] Always (cat, grep, git status)"),
        "expected full command list in hint bar, got: {hint_text:?}"
    );
    assert!(
        !hint_text.contains("+2") && !hint_text.contains("+1"),
        "must not hide commands behind +N truncation, got: {hint_text:?}"
    );

    // Even at a narrow width where the single-line hint clips, the inline approval footer
    // wraps and exposes every command prefix without dropping any.
    let transcript_text: String = state
        .transcript_lines(36)
        .iter()
        .flat_map(|line| line.iter().map(|s| s.text.as_str()))
        .collect::<Vec<_>>()
        .join("\n");
    for prefix in ["cat", "grep", "git status"] {
        assert!(
            transcript_text.contains(prefix),
            "expected {prefix:?} in wrapped approval footer, got:\n{transcript_text}"
        );
    }
}

#[test]
fn alt_shift_t_toggles_global_thoughts_display_and_persists() {
    use crate::domain::ThoughtsDisplayMode;
    let dir = tempfile::tempdir().unwrap();
    let prefs = Preferences::open(dir.path()).unwrap();
    let mut state = State::new(PromptOptions::default());
    state.session.preferences = Some(prefs);
    let (mut tx, _rx) = mpsc::sync_channel(8);

    let b = state
        .tool_blocks
        .on_thought_delta(1, 0, "Reasoning line 1", None, true);
    state.tool_blocks.finish_active_thought(Some(50));

    // Alt+t toggles only the latest thought without changing global display mode
    let alt_t = event::KeyEvent::new(KeyCode::Char('t'), KeyModifiers::ALT);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(alt_t), &mut tx).unwrap();
    assert_eq!(state.thoughts_config.display, ThoughtsDisplayMode::Minimal);
    assert_eq!(
        state.tool_blocks.get(b).unwrap().expanded_override,
        Some(true)
    );

    // Alt+Shift+T switches global display mode to Expanded, persists it, and clears per-block override
    let alt_shift_t =
        event::KeyEvent::new(KeyCode::Char('T'), KeyModifiers::ALT | KeyModifiers::SHIFT);
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(alt_shift_t), &mut tx)
        .unwrap();
    assert_eq!(state.thoughts_config.display, ThoughtsDisplayMode::Expanded);
    assert_eq!(state.tool_blocks.get(b).unwrap().expanded_override, None);
    assert_eq!(
        Preferences::open(dir.path())
            .unwrap()
            .thoughts_config()
            .display,
        ThoughtsDisplayMode::Expanded
    );

    // Second Alt+Shift+T toggles back to Minimal and persists
    crate::tui::input_loop::handle_input(&mut state, event::Event::Key(alt_shift_t), &mut tx)
        .unwrap();
    assert_eq!(state.thoughts_config.display, ThoughtsDisplayMode::Minimal);
    assert_eq!(
        Preferences::open(dir.path())
            .unwrap()
            .thoughts_config()
            .display,
        ThoughtsDisplayMode::Minimal
    );
}

#[test]
fn run_tracker_forwards_tool_execution_items_and_run_shell_preserves_full_output_with_bounded_vv_log(
) {
    use crate::tui::worker::stream::RunTracker;

    let mut tracker = RunTracker {
        run_id: Some("run-1".into()),
        start_seq: 1,
        ..Default::default()
    };
    let tool_ev = pb::SessionEvent {
        session_id: "ses-1".into(),
        seq: 2,
        at_ms: 10,
        ephemeral: false,
        payload: Some(pb::session_event::Payload::ItemAdded(pb::TimelineItem {
            id: "ti-tool-1".into(),
            session_id: "ses-1".into(),
            seq: 2,
            run_id: Some("run-1".into()),
            created_at_ms: 10,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "toolu_1".into(),
                    tool_name: "run_shell".into(),
                    args_json: r#"{"command":"seq 1 500"}"#.into(),
                    ok: true,
                    output: "full".into(),
                    artifacts: vec![],
                    elapsed_ms: 5,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    subagent: None,
                    summary: None,
                },
            )),
        })),
    };
    assert_eq!(tracker.observe(&tool_ev), (true, false));

    // Verify full 12,000-char output is preserved after live_chunks release AND -vv log is truncated
    let mut state = State::new(PromptOptions::default());
    state.debug.level = 2;
    apply(
        &mut state,
        Update::Started {
            id: "ses-1".into(),
            conversation_id: "ses-1".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-1",
            1,
            0,
            "run_shell",
            json!({"command": "seq 1 500"}),
        ),
    );
    apply(
        &mut state,
        ev(
            2,
            pb::session_event::Payload::ToolOutputDelta(pb::ToolOutputDelta {
                run_id: "run-1".into(),
                call_id: "s1_c0".into(),
                stream: "stdout".into(),
                text: "streaming chunk\n".into(),
                parent_call_id: None,
            }),
        ),
    );
    let full_output = format!("HEAD_MARKER\n{}TAIL_MARKER", "x".repeat(12_000));
    apply(
        &mut state,
        ev_tool_finished(3, "run-1", 1, 0, true, &full_output, 55),
    );

    let block = state.tool_blocks.focused_block().unwrap();
    let item = block.items[0].as_tool().unwrap();
    assert!(item.live_chunks.is_empty());
    assert_eq!(item.output.as_deref(), Some(full_output.as_str()));
    assert_eq!(
        item.payload_state,
        crate::tui::inspector::PayloadState::Loaded
    );

    // -vv transcript debug block must be truncated (not dumping all 12,000 chars)
    let transcript_plain = state.transcript.plain_text();
    assert!(transcript_plain.contains("HEAD_MARKER"));
    assert!(transcript_plain.contains("truncated in -vv log"));
    assert!(!transcript_plain.contains("TAIL_MARKER"));
}

#[test]
fn lazy_hydration_emits_concurrent_rpc_handles_stale_session_rollback_and_skips_permanent_prune() {
    use crate::rpc::client::{RpcRequest, RpcResponse};
    use crate::session_restore::RestoredActivity;
    use crate::tui::inspector::PayloadState;
    use crate::tui::layout::AfterTurnPolicy;
    use crate::tui::worker::{Command, RpcMode, RpcTag};

    let mut state = State::new(PromptOptions::default());
    state.session.conversation_id = Some("ses-hyd".into());
    state.tool_blocks.set_max_payload_bytes_for_test(200);

    // Restored turn 1: two tools so block starts in Follow mode; will be locally pruned by turn 2.
    let (b1, _) = state
        .tool_blocks
        .build_from_activities(
            &[
                RestoredActivity::Tool {
                    timeline_item_id: "ti-1".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "read_file".into(),
                    args: json!({"path": "a.rs"}),
                    ok: true,
                    cancelled: false,
                    output: "a".repeat(160),
                    elapsed_ms: 5,
                    pruned: false,
                    summary: None,
                    subagent: None,
                },
                RestoredActivity::Tool {
                    timeline_item_id: "ti-2".into(),
                    call_id: "s1_c1".into(),
                    step: 1,
                    index: 1,
                    tool: "read_file".into(),
                    args: json!({"path": "b.rs"}),
                    ok: true,
                    cancelled: false,
                    output: "b".repeat(160),
                    elapsed_ms: 6,
                    pruned: false,
                    summary: None,
                    subagent: None,
                },
            ],
            AfterTurnPolicy::Fit,
            true,
            false,
        )
        .unwrap();

    // Restored turn 2: permanently pruned by server retention -> must NEVER trigger RPC.
    let (b_perm, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-perm".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "edit_file".into(),
                args: json!({"path": "old.rs"}),
                ok: true,
                cancelled: false,
                output: String::new(),
                elapsed_ms: 4,
                pruned: true,
                summary: None,
                subagent: None,
            }],
            AfterTurnPolicy::Fit,
            false,
            false,
        )
        .unwrap();

    // Turn 3 forces b1 to prune locally.
    let (_b3, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-3".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "read_file".into(),
                args: json!({"path": "c.rs"}),
                ok: true,
                cancelled: false,
                output: "c".repeat(180),
                elapsed_ms: 7,
                pruned: false,
                summary: None,
                subagent: None,
            }],
            AfterTurnPolicy::Fit,
            false,
            false,
        )
        .unwrap();

    assert_eq!(
        state.tool_blocks.get(b1).unwrap().items[0]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Pruned
    );

    // 1. PermanentlyPruned block emits NO RPC on focus/zoom.
    let (mut tx, rx) = mpsc::sync_channel(8);
    state.tool_blocks.set_focused(b_perm);
    state.maybe_hydrate_selected_tool(&mut tx);
    assert!(rx.try_recv().is_err());

    // 2. Focus b1 (in Follow mode with 2 items) -> toggle Follow off triggers Concurrent GetTimelineItem
    state.tool_blocks.set_focused(b1);
    state.toggle_inspector_follow(&mut tx);
    let cmd = rx.try_recv().expect("must emit GetTimelineItem RPC");
    let (tag_session, tag_block, tag_idx, tag_item, tag_prev) = match cmd {
        Command::Rpc {
            tag:
                RpcTag::TimelineItemDetail {
                    session_id,
                    block_id,
                    item_idx,
                    item_id,
                    previous_state,
                },
            req,
            mode,
        } => {
            assert_eq!(mode, RpcMode::Concurrent);
            match *req {
                RpcRequest::GetTimelineItem(r) => {
                    assert_eq!(r.session_id, "ses-hyd");
                    assert_eq!(r.item_id, "ti-2");
                }
                other => panic!("unexpected req: {other:?}"),
            }
            (session_id, block_id, item_idx, item_id, previous_state)
        }
        _ => panic!("unexpected command (expected Command::Rpc(GetTimelineItem))"),
    };
    assert_eq!(tag_prev, PayloadState::Pruned);
    assert_eq!(
        state.tool_blocks.get(b1).unwrap().items[1]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Hydrating
    );

    // 3. Stale session response is ignored!
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id: "ses-OTHER".into(),
                block_id: tag_block,
                item_idx: tag_idx,
                item_id: tag_item.clone(),
                previous_state: tag_prev,
            },
            result: Ok(Box::new(RpcResponse::GetTimelineItem(pb::TimelineItem {
                id: tag_item.clone(),
                session_id: "ses-OTHER".into(),
                seq: 1,
                run_id: None,
                created_at_ms: 1,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c1".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"wrong.rs"}"#.into(),
                        ok: true,
                        output: "WRONG".into(),
                        artifacts: vec![],
                        elapsed_ms: 1,
                        pruned: false,
                        cancelled: false,
                        call_index: 1,
                        subagent: None,
                        summary: None,
                    },
                )),
            }))),
        },
    );
    assert_eq!(
        state.tool_blocks.get(b1).unwrap().items[1]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Hydrating
    );

    // 4. RPC failure rolls back cleanly to previous_state (Pruned)
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id: tag_session.clone(),
                block_id: tag_block,
                item_idx: tag_idx,
                item_id: tag_item.clone(),
                previous_state: PayloadState::Pruned,
            },
            result: Err("transient network error".into()),
        },
    );
    assert_eq!(
        state.tool_blocks.get(b1).unwrap().items[1]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Pruned
    );

    // 5. Re-select triggers hydration again; success restores output + args
    state.maybe_hydrate_selected_tool(&mut tx);
    let _ = rx.try_recv().expect("re-hydration RPC");
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id: tag_session,
                block_id: tag_block,
                item_idx: tag_idx,
                item_id: tag_item.clone(),
                previous_state: PayloadState::Pruned,
            },
            result: Ok(Box::new(RpcResponse::GetTimelineItem(pb::TimelineItem {
                id: tag_item,
                session_id: "ses-hyd".into(),
                seq: 2,
                run_id: None,
                created_at_ms: 2,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c1".into(),
                        tool_name: "read_file".into(),
                        args_json: r#"{"path":"b.rs","start_line":10}"#.into(),
                        ok: true,
                        output: "HYDRATED_FULL_OUTPUT".into(),
                        artifacts: vec![],
                        elapsed_ms: 6,
                        pruned: false,
                        cancelled: false,
                        call_index: 1,
                        subagent: None,
                        summary: None,
                    },
                )),
            }))),
        },
    );
    let hydrated = state.tool_blocks.get(b1).unwrap().items[1]
        .as_tool()
        .unwrap();
    assert_eq!(hydrated.payload_state, PayloadState::Loaded);
    assert_eq!(hydrated.output.as_deref(), Some("HYDRATED_FULL_OUTPUT"));
    assert_eq!(hydrated.args["start_line"], 10);
}

#[test]
fn collapsed_pruned_block_hydrates_in_zoom_and_side_modes_and_truncated_rolls_back_and_retries_on_arrow(
) {
    use crate::session_restore::RestoredActivity;
    use crate::tui::inspector::PayloadState;
    use crate::tui::layout::{AfterTurnPolicy, InspectorMode};
    use crate::tui::worker::{Command, RpcMode, RpcTag};

    // 1. Collapsed Pruned block: blocked in Inline, hydrates in Zoom (Ctrl+O) and Side mode.
    let mut state = State::new(PromptOptions::default());
    state.session.conversation_id = Some("ses-col".into());
    state.tool_blocks.set_max_payload_bytes_for_test(200);
    let (b_col, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-col".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "read_file".into(),
                args: json!({"path": "col.rs"}),
                ok: true,
                cancelled: false,
                output: "x".repeat(180),
                elapsed_ms: 5,
                pruned: false,
                summary: None,
                subagent: None,
            }],
            AfterTurnPolicy::Collapse,
            false,
            false,
        )
        .unwrap();
    let (_b_evict, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-evict".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "read_file".into(),
                args: json!({"path": "evict.rs"}),
                ok: true,
                cancelled: false,
                output: "y".repeat(180),
                elapsed_ms: 5,
                pruned: false,
                summary: None,
                subagent: None,
            }],
            AfterTurnPolicy::Fit,
            false,
            false,
        )
        .unwrap();
    assert!(state.tool_blocks.get(b_col).unwrap().is_collapsed());
    assert_eq!(
        state.tool_blocks.get(b_col).unwrap().items[0]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Pruned
    );

    let (mut tx, rx) = mpsc::sync_channel(8);
    state.tool_blocks.set_focused(b_col);
    // In Inline mode, collapsed block does not hydrate.
    state.maybe_hydrate_selected_tool(&mut tx);
    assert!(rx.try_recv().is_err());

    // Ctrl+O Zoom on collapsed Pruned block MUST emit GetTimelineItem.
    state.toggle_inspector_zoom(&mut tx);
    assert!(matches!(
        rx.try_recv().expect("zoom must hydrate collapsed pruned block"),
        Command::Rpc {
            tag: RpcTag::TimelineItemDetail {
                ref item_id,
                previous_state: PayloadState::Pruned,
                ..
            },
            mode: RpcMode::Concurrent,
            ..
        } if item_id == "ti-col"
    ));

    // Roll back to Pruned, exit zoom, switch to Side mode -> hydrates collapsed block.
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id: "ses-col".into(),
                block_id: b_col,
                item_idx: 0,
                item_id: "ti-col".into(),
                previous_state: PayloadState::Pruned,
            },
            result: Err("retry later".into()),
        },
    );
    state.exit_zoom();
    let mut side_cfg = state.layout.inspector;
    side_cfg.mode = InspectorMode::Side;
    state.apply_inspector_config(side_cfg, false);
    state.maybe_hydrate_selected_tool(&mut tx);
    assert!(matches!(
        rx.try_recv().expect("Side mode must hydrate collapsed pruned block"),
        Command::Rpc {
            tag: RpcTag::TimelineItemDetail { ref item_id, .. },
            ..
        } if item_id == "ti-col"
    ));

    // 2. Truncated rollback & retry via ←/→ on a 1-tool block (changed == false)
    let mut state2 = State::new(PromptOptions::default());
    state2.session.conversation_id = Some("ses-trunc".into());
    let b_trunc = state2.tool_blocks.on_tool_started(
        1,
        0,
        "read_file".into(),
        json!({"path": "big.rs"}),
        false,
    );
    state2.tool_blocks.on_tool_finished(
        1,
        0,
        "s1_c0",
        None,
        "read_file",
        true,
        "partial".into(),
        true,
        10,
        None,
    );
    state2.tool_blocks.attach_timeline_item(
        "ti-trunc".into(),
        &pb::ToolExecutionItem {
            step: 1,
            call_id: "s1_c0".into(),
            tool_name: "read_file".into(),
            args_json: r#"{"path":"big.rs"}"#.into(),
            ok: true,
            output: String::new(),
            artifacts: vec![],
            elapsed_ms: 10,
            pruned: false,
            cancelled: false,
            call_index: 0,
            subagent: None,
            summary: None,
        },
    );
    assert_eq!(
        state2.tool_blocks.get(b_trunc).unwrap().items[0]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Truncated
    );

    let (mut tx2, rx2) = mpsc::sync_channel(8);
    // Pressing ← on a 1-tool block (changed == false) still triggers hydration!
    assert!(!state2.select_prev_next_tool(false, &mut tx2));
    assert!(matches!(
        rx2.try_recv()
            .expect("arrow on 1-tool truncated block must hydrate"),
        Command::Rpc {
            tag: RpcTag::TimelineItemDetail {
                previous_state: PayloadState::Truncated,
                ..
            },
            ..
        }
    ));

    // Failure rolls back specifically to PayloadState::Truncated (not Pruned!)
    apply(
        &mut state2,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id: "ses-trunc".into(),
                block_id: b_trunc,
                item_idx: 0,
                item_id: "ti-trunc".into(),
                previous_state: PayloadState::Truncated,
            },
            result: Err("rpc failed".into()),
        },
    );
    assert_eq!(
        state2.tool_blocks.get(b_trunc).unwrap().items[0]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Truncated
    );

    // Pressing ← again at boundary 0 retries hydration even though changed == false!
    assert!(!state2.select_prev_next_tool(false, &mut tx2));
    assert!(rx2.try_recv().is_ok());
}

#[test]
fn run_tracker_counts_only_top_level_tool_finished_events() {
    use crate::tui::worker::stream::RunTracker;

    let mut tracker = RunTracker {
        run_id: Some("run-1".into()),
        ..Default::default()
    };
    let parent_ev = pb::SessionEvent {
        session_id: "ses-1".into(),
        seq: 0,
        at_ms: 1,
        ephemeral: true,
        payload: Some(pb::session_event::Payload::ToolFinished(pb::ToolFinished {
            run_id: "run-1".into(),
            call_id: "s1_c0".into(),
            ok: true,
            output: "ok".into(),
            elapsed_ms: 10,
            output_truncated: false,
            parent_call_id: None,
            summary: None,
        })),
    };
    let child_ev = pb::SessionEvent {
        session_id: "ses-1".into(),
        seq: 0,
        at_ms: 2,
        ephemeral: true,
        payload: Some(pb::session_event::Payload::ToolFinished(pb::ToolFinished {
            run_id: "run-1".into(),
            call_id: "s1_c0/s1_c0".into(),
            ok: true,
            output: "child ok".into(),
            elapsed_ms: 5,
            output_truncated: false,
            parent_call_id: Some("s1_c0".into()),
            summary: Some("5 lines".into()),
        })),
    };
    assert_eq!(tracker.observe(&parent_ev), (true, false));
    assert_eq!(tracker.observe(&child_ev), (true, false));
    assert_eq!(
        tracker.tool_finished_count, 1,
        "child ToolFinished must not inflate top-level tool_finished_count"
    );
}

#[test]
fn subagent_zoom_master_detail_and_status_bar_click_jump() {
    use crate::tui::hit_map::HitAction;
    use crate::tui::inspector::SelectionPath;
    use crate::tui::layout::{InspectorMode, PaneId};
    use crate::tui::reducer::ZoomFocus;

    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "ses-sub".into(),
            conversation_id: "ses-sub".into(),
        },
    );
    // Start parent spawn_agent + SubagentStatus + 2 child tools + live output delta
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-1",
            1,
            0,
            "spawn_agent",
            json!({"mode": "explore", "label": "Trace auth", "task": "Trace auth flow"}),
        ),
    );
    apply(
        &mut state,
        ev(
            2,
            pb::session_event::Payload::SubagentStatus(pb::SubagentStatus {
                run_id: "run-1".into(),
                parent_call_id: "s1_c0".into(),
                subagent_id: "sub_1".into(),
                mode: "explore".into(),
                label: "Trace auth".into(),
                phase: pb::SubagentPhase::Started as i32,
                resolved_model: "gemini/flash (low)".into(),
                current_step: 1,
                max_steps: 8,
                detail: None,
                usage: None,
                elapsed_ms: 0,
            }),
        ),
    );
    apply(
        &mut state,
        ev(
            3,
            pb::session_event::Payload::ToolStarted(pb::ToolStarted {
                run_id: "run-1".into(),
                step: 1,
                call_id: "s1_c0/s1_c0".into(),
                tool_name: "read_file".into(),
                args_json: json!({"path": "src/auth.rs"}).to_string(),
                parent_call_id: Some("s1_c0".into()),
            }),
        ),
    );
    apply(
        &mut state,
        ev(
            4,
            pb::session_event::Payload::ToolOutputDelta(pb::ToolOutputDelta {
                run_id: "run-1".into(),
                call_id: "s1_c0/s1_c0".into(),
                stream: "stdout".into(),
                text: "streaming line 1\n".into(),
                parent_call_id: Some("s1_c0".into()),
            }),
        ),
    );

    // Bottom subagent bar tracks tool_count and current_tool
    assert_eq!(state.turn.subagents.len(), 1);
    assert_eq!(state.turn.subagents[0].tool_count, 1);
    assert!(state.turn.subagents[0].current_tool.contains("read_file"));

    // Turn InspectorMode::Off, then click bottom Subagents row -> auto-opens Zoom + selects running child!
    let mut off_cfg = state.layout.inspector;
    off_cfg.mode = InspectorMode::Off;
    state.apply_inspector_config(off_cfg, false);
    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 32).unwrap();
    let sub_rect = state
        .frame
        .hit_map()
        .rect_for_action(HitAction::FocusSubagent(0))
        .expect("bottom subagents row must register FocusSubagent(0)");
    let (mut tx, _rx) = mpsc::sync_channel(8);
    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: sub_rect.x + 1,
            row: sub_rect.y,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
        &mut tx,
    );
    assert!(
        state.is_inspector_zoom(),
        "clicking Subagents row while InspectorMode::Off must auto-open Zoom"
    );
    assert!(state.is_zoom_master_detail());
    let focused_block = state.tool_blocks.focused_block().unwrap();
    assert_eq!(focused_block.selected, SelectionPath::child(0, 0));

    // Render Zoom at width=120 (>= 100 Master-Detail) and verify Tab switches ZoomFocus Tree <-> Detail
    state.render_frame(&mut out, 120, 32).unwrap();
    assert_eq!(state.zoom_focus, ZoomFocus::Tree);
    state.handle_inspector_zoom_key(
        crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Tab,
            crossterm::event::KeyModifiers::NONE,
        ),
        false,
        false,
        &mut tx,
    );
    assert_eq!(state.zoom_focus, ZoomFocus::Detail);

    // Narrow width (< 100) falls back to single-pane zoom
    state.render_frame(&mut out, 80, 24).unwrap();
    assert!(!state.is_zoom_master_detail());
    assert_eq!(state.layout.zoomed_pane, Some(PaneId::Inspector));
}

#[test]
fn pruned_subagent_child_selection_hydrates_parent_and_children_in_one_rpc() {
    use crate::rpc::client::RpcResponse;
    use crate::session_restore::{RestoredActivity, RestoredSubagentTrace};
    use crate::tui::inspector::PayloadState;
    use crate::tui::layout::AfterTurnPolicy;
    use crate::tui::worker::{Command, RpcTag};

    let mut state = State::new(PromptOptions::default());
    state.session.conversation_id = Some("ses-sub-hyd".into());
    state.tool_blocks.set_max_payload_bytes_for_test(200);

    let (b_sub, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-parent".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "spawn_agent".into(),
                args: json!({"mode": "explore", "label": "Audit", "task": "check"}),
                ok: true,
                cancelled: false,
                output: "parent summary ".repeat(20),
                elapsed_ms: 100,
                pruned: false,
                summary: Some("explore · 1 tool · 100ms".into()),
                subagent: Some(Box::new(RestoredSubagentTrace {
                    subagent_id: "sub_1".into(),
                    mode: "explore".into(),
                    label: "Audit".into(),
                    resolved_model: "gemini/flash".into(),
                    fallback_reason: None,
                    steps_used: 1,
                    max_steps: 8,
                    final_status: "completed".into(),
                    usage: None,
                    files_changed: vec![],
                    children: vec![RestoredActivity::Tool {
                        timeline_item_id: "ti-parent".into(),
                        call_id: "s1_c0/s1_c0".into(),
                        step: 1,
                        index: 0,
                        tool: "read_file".into(),
                        args: json!({"path": "src/lib.rs"}),
                        ok: true,
                        cancelled: false,
                        output: "child body ".repeat(20),
                        elapsed_ms: 10,
                        pruned: false,
                        summary: Some("1 lines".into()),
                        subagent: None,
                    }],
                })),
            }],
            AfterTurnPolicy::Fit,
            false,
            false,
        )
        .unwrap();

    // Evict b_sub by adding another block
    let (_b2, _) = state
        .tool_blocks
        .build_from_activities(
            &[RestoredActivity::Tool {
                timeline_item_id: "ti-other".into(),
                call_id: "s1_c0".into(),
                step: 1,
                index: 0,
                tool: "read_file".into(),
                args: json!({"path": "other.rs"}),
                ok: true,
                cancelled: false,
                output: "z".repeat(220),
                elapsed_ms: 5,
                pruned: false,
                summary: None,
                subagent: None,
            }],
            AfterTurnPolicy::Fit,
            false,
            false,
        )
        .unwrap();

    assert_eq!(
        state.tool_blocks.get(b_sub).unwrap().items[0]
            .as_tool()
            .unwrap()
            .payload_state,
        PayloadState::Pruned
    );

    // Select child 0 inside pruned parent -> triggers parent GetTimelineItem RPC!
    state.tool_blocks.select_child(b_sub, 0, 0);
    let (mut tx, rx) = mpsc::sync_channel(8);
    state.maybe_hydrate_selected_tool(&mut tx);
    let cmd = rx
        .try_recv()
        .expect("selecting pruned child must hydrate parent");
    let Command::Rpc {
        tag:
            RpcTag::TimelineItemDetail {
                session_id,
                block_id,
                item_idx,
                item_id,
                previous_state,
            },
        ..
    } = cmd
    else {
        panic!("expected TimelineItemDetail RPC");
    };
    assert_eq!(item_id, "ti-parent");

    // Apply hydrated parent TimelineItem containing full SubagentTrace
    apply(
        &mut state,
        Update::Rpc {
            tag: RpcTag::TimelineItemDetail {
                session_id,
                block_id,
                item_idx,
                item_id: item_id.clone(),
                previous_state,
            },
            result: Ok(Box::new(RpcResponse::GetTimelineItem(pb::TimelineItem {
                id: item_id,
                session_id: "ses-sub-hyd".into(),
                seq: 1,
                run_id: None,
                created_at_ms: 1,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "spawn_agent".into(),
                        args_json: json!({"mode": "explore", "label": "Audit", "task": "check"})
                            .to_string(),
                        ok: true,
                        output: "RESTORED_PARENT_SUMMARY".into(),
                        artifacts: vec![],
                        elapsed_ms: 100,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        summary: Some("explore · 1 tool · 100ms".into()),
                        subagent: Some(pb::SubagentTrace {
                            subagent_id: "sub_1".into(),
                            mode: "explore".into(),
                            label: "Audit".into(),
                            resolved_model: "gemini/flash".into(),
                            fallback_reason: None,
                            steps_used: 1,
                            max_steps: 8,
                            final_status: "completed".into(),
                            usage: None,
                            files_changed: vec![],
                            children: vec![pb::ToolExecutionItem {
                                step: 1,
                                call_id: "s1_c0/s1_c0".into(),
                                tool_name: "read_file".into(),
                                args_json: json!({"path": "src/lib.rs"}).to_string(),
                                ok: true,
                                output: "RESTORED_CHILD_BODY".into(),
                                artifacts: vec![],
                                elapsed_ms: 10,
                                pruned: false,
                                cancelled: false,
                                call_index: 0,
                                subagent: None,
                                summary: Some("1 lines".into()),
                            }],
                            thoughts: vec![],
                        }),
                    },
                )),
            }))),
        },
    );

    let parent = state.tool_blocks.get(b_sub).unwrap().items[0]
        .as_tool()
        .unwrap();
    assert_eq!(parent.payload_state, PayloadState::Loaded);
    assert_eq!(parent.output.as_deref(), Some("RESTORED_PARENT_SUMMARY"));
    assert_eq!(
        parent.children[0].as_tool().unwrap().output.as_deref(),
        Some("RESTORED_CHILD_BODY")
    );
}

#[test]
fn stream_resets_across_tool_and_step_boundaries_so_prose_prefix_is_not_swallowed() {
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "run-multistep".into(),
            conversation_id: "run-multistep".into(),
        },
    );

    // Step 1: web provider streams a tool_calls fence with no trailing newline (due to `.trim()`).
    apply(
        &mut state,
        ev(
            1,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-multistep".into(),
                step: 1,
                text: "```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.rs\"}}]}\n```".into(),
            }),
        ),
    );
    apply(
        &mut state,
        ev_tool_started(
            2,
            "run-multistep",
            1,
            0,
            "read_file",
            json!({"path": "a.rs"}),
        ),
    );
    assert!(
        state.turn.stream.is_empty(),
        "top-level ToolStarted must clear prior step's raw stream buffer"
    );
    apply(
        &mut state,
        ev_tool_finished(3, "run-multistep", 1, 0, true, "fn a() {}", 12),
    );

    // Step 2: long final response starting with a heading and containing a code fence.
    apply(
        &mut state,
        ev(
            4,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-multistep".into(),
                step: 2,
                text: "# Intro Heading\nOpening paragraph before code.\n```rust\nfn main() {}\n```\nClosing paragraph.".into(),
            }),
        ),
    );
    let rendered_text: String = state
        .transcript_lines(100)
        .into_iter()
        .map(|line| line.into_iter().map(|s| s.text).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered_text.contains("Intro Heading")
            && rendered_text.contains("Opening paragraph before code.")
            && rendered_text.contains("Closing paragraph."),
        "step 2 prose prefix must stream immediately instead of being swallowed by step 1's tool fence:\n{rendered_text}"
    );

    // Direct step transition without ToolStarted (e.g. step 2 -> step 3) must also reset stream.
    apply(
        &mut state,
        ev(
            5,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-multistep".into(),
                step: 2,
                text: "\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{}}]}\n```"
                    .into(),
            }),
        ),
    );
    apply(
        &mut state,
        ev(
            6,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-multistep".into(),
                step: 3,
                text: "Step 3 opening line".into(),
            }),
        ),
    );
    assert_eq!(state.turn.stream, "Step 3 opening line");
}

#[test]
fn zoomed_inspector_drag_autoscroll_and_wheel_work_in_narrow_and_master_detail() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let output_body = (1..=60)
        .map(|i| format!("zoom-line-{i:02}-payload"))
        .collect::<Vec<_>>()
        .join("\n");

    for &(width, expect_master_detail) in &[(80u16, false), (120u16, true)] {
        let mut state = State::new(PromptOptions::default());
        apply(
            &mut state,
            Update::Started {
                id: "run-zoom-drag".into(),
                conversation_id: "run-zoom-drag".into(),
            },
        );
        apply(
            &mut state,
            ev_tool_started(
                1,
                "run-zoom-drag",
                1,
                0,
                "run_shell",
                json!({"command": "seq 1 60"}),
            ),
        );
        apply(
            &mut state,
            ev_tool_finished(2, "run-zoom-drag", 1, 0, true, &output_body, 15),
        );
        let block_id = state.tool_blocks.focused_id().unwrap();
        state.toggle_inspector_zoom(&mut NoopSink);
        assert!(state.is_inspector_zoom());

        let mut out = Vec::new();
        state.render_frame(&mut out, width, 16).unwrap();
        assert_eq!(state.is_zoom_master_detail(), expect_master_detail);
        let meta = state.frame.inspector.expect("zoomed inspector meta");
        let body_top = meta.rect.y + meta.header_rows;
        let footer_row = meta.rect.bottom() - 1;
        assert!(meta.body_rows >= 8);

        // Clicking on header or footer must NOT start a selection.
        state.transcript_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                meta.rect.x + 2,
                meta.rect.y,
            ),
            &mut NoopSink,
        );
        assert!(!state.frame.has_selection());
        state.transcript_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                meta.rect.x + 2,
                footer_row,
            ),
            &mut NoopSink,
        );
        assert!(!state.frame.has_selection());

        // Anchor near bottom of body, then drag onto sticky header (rect.y) -> scrolls up immediately.
        state.transcript_mouse(
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                meta.rect.x + 20,
                body_top + 2,
            ),
            &mut NoopSink,
        );
        assert_eq!(
            state.frame.selection_target(),
            Some(SelectionTarget::Inspector(InspectorSelectionKind::Zoomed(
                block_id
            )))
        );
        assert!(state.frame.is_dragging());
        assert_eq!(state.inspector_zoom_scroll(), 0);

        state.transcript_mouse(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                meta.rect.x + 1,
                meta.rect.y,
            ),
            &mut NoopSink,
        );
        assert_eq!(state.inspector_zoom_scroll(), 1);

        // Timer tick after >50ms continues scrolling up.
        state.frame.selection_drag_mut().unwrap().last_autoscroll =
            Instant::now() - Duration::from_millis(80);
        assert!(state.tick_selection_autoscroll());
        assert_eq!(state.inspector_zoom_scroll(), 2);

        // Mid-drag mouse wheel scrolls further up without clearing selection, and disarms double-click.
        state.scroll_wheel_at(true, meta.rect.x + 1, meta.rect.y, width.into(), 16);
        assert!(state.frame.has_selection());
        assert!(state.frame.last_click.is_none());
        assert_eq!(state.inspector_zoom_scroll(), 5);

        // Dragging onto footer row scrolls back down by 1.
        state.transcript_mouse(
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                meta.rect.x + 10,
                footer_row,
            ),
            &mut NoopSink,
        );
        assert_eq!(state.inspector_zoom_scroll(), 4);

        // Scroll up again and release to copy multi-page text spanning scrolled lines.
        state.scroll_wheel_at(true, meta.rect.x + 1, body_top, width.into(), 16);
        assert_eq!(state.inspector_zoom_scroll(), 7);
        let copied = state
            .transcript_mouse(
                mouse(
                    MouseEventKind::Up(MouseButton::Left),
                    meta.rect.x + 1,
                    body_top,
                ),
                &mut NoopSink,
            )
            .expect("copied zoomed inspector selection");
        assert!(
            copied.lines().count() >= 9,
            "expected multi-line scrolled selection (width={width}), got:\n{copied}"
        );
        assert!(!state.frame.has_selection());
    }
}

#[test]
fn side_inspector_idle_wheel_drag_autoscroll_and_mid_drag_wheel() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let output_body = (1..=60)
        .map(|i| format!("side-line-{i:02}-content"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut state = State::new(PromptOptions::default());
    state.layout.inspector.mode = crate::tui::layout::InspectorMode::Side;
    apply(
        &mut state,
        Update::Started {
            id: "run-side-drag".into(),
            conversation_id: "run-side-drag".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-side-drag",
            1,
            0,
            "run_shell",
            json!({"command": "seq 1 60"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(2, "run-side-drag", 1, 0, true, &output_body, 20),
    );
    let block_id = state.tool_blocks.focused_id().unwrap();
    let follow_before = state.tool_blocks.get(block_id).unwrap().follow_tool;

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 18).unwrap();
    let meta = state.frame.inspector.expect("side inspector meta");
    let body_top = meta.rect.y + meta.header_rows;
    let footer_row = meta.rect.bottom() - 1;

    // 1. Idle wheel over Side Inspector scrolls block, keeps follow_tool untouched, sets DirtyFlags::WORKSPACE.
    state.dirty = crate::tui::dirty::DirtyFlags::NONE;
    state.scroll_wheel_at(true, meta.rect.x + 2, body_top + 1, 120, 18);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        3
    );
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().follow_tool,
        follow_before
    );
    assert!(
        state
            .dirty
            .contains(crate::tui::dirty::DirtyFlags::WORKSPACE),
        "idle wheel over Side Inspector must mark WORKSPACE dirty"
    );

    // 2. Drag autoscroll + tick + mid-drag wheel + mouse-up copy.
    state.render_frame(&mut out, 120, 18).unwrap();
    state.transcript_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            meta.rect.x + 20,
            body_top + 3,
        ),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Inspector(InspectorSelectionKind::Side(
            block_id
        )))
    );
    assert!(state.frame.is_dragging());

    // Drag onto sticky header -> scrolls up by 1.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            meta.rect.x + 1,
            meta.rect.y,
        ),
        &mut NoopSink,
    );
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        4
    );

    // Timer tick after >50ms scrolls up by 1.
    state.frame.selection_drag_mut().unwrap().last_autoscroll =
        Instant::now() - Duration::from_millis(80);
    assert!(state.tick_selection_autoscroll());
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        5
    );

    // Mid-drag wheel scrolls up by 3 without clearing selection.
    state.scroll_wheel_at(true, meta.rect.x + 1, meta.rect.y, 120, 18);
    assert!(state.frame.has_selection());
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        8
    );

    // Drag onto footer row scrolls down by 1.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            meta.rect.x + 20,
            footer_row,
        ),
        &mut NoopSink,
    );
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        7
    );

    // Release copies full scrolled selection.
    let copied = state
        .transcript_mouse(
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                meta.rect.x + 20,
                footer_row,
            ),
            &mut NoopSink,
        )
        .expect("copied side inspector selection");
    assert!(
        copied.lines().count() >= 5,
        "expected multi-line side inspector copy, got:\n{copied}"
    );
    assert!(!state.frame.has_selection());
}

#[test]
fn inline_inspector_drag_autoscroll_and_wheel_stay_isolated_from_transcript() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let output_body = (1..=60)
        .map(|i| format!("inline-line-{i:02}-data"))
        .collect::<Vec<_>>()
        .join("\n");

    let mut state = State::new(PromptOptions::default());
    state.layout.inspector.mode = crate::tui::layout::InspectorMode::Inline;
    for i in 1..=30 {
        state.log(&format!("transcript-before-{i:02}"));
    }
    apply(
        &mut state,
        Update::Started {
            id: "run-inline-drag".into(),
            conversation_id: "run-inline-drag".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-inline-drag",
            1,
            0,
            "run_shell",
            json!({"command": "seq 1 60"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(2, "run-inline-drag", 1, 0, true, &output_body, 20),
    );
    let block_id = state.tool_blocks.focused_id().unwrap();

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 24).unwrap();
    let meta = state
        .frame
        .blocks
        .iter()
        .find_map(|b| (b.block_id == block_id).then_some(b.inspector).flatten())
        .expect("inline inspector meta");
    let body_top = meta.rect.y + meta.header_rows;
    assert_eq!(state.scroll.offset, 0);

    // Start drag inside inline inspector body.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            meta.rect.x + 18,
            body_top + 2,
        ),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Inspector(InspectorSelectionKind::Inline(
            block_id
        )))
    );

    // Drag onto inline inspector header -> scrolls ONLY the block, not transcript.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Drag(MouseButton::Left),
            meta.rect.x + 1,
            meta.rect.y,
        ),
        &mut NoopSink,
    );
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        1
    );
    assert_eq!(state.scroll.offset, 0);

    // Timer tick continues scrolling ONLY the block.
    state.frame.selection_drag_mut().unwrap().last_autoscroll =
        Instant::now() - Duration::from_millis(80);
    assert!(state.tick_selection_autoscroll());
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        2
    );
    assert_eq!(state.scroll.offset, 0);

    // Mid-drag wheel scrolls ONLY the inline block without clearing selection or scrolling transcript.
    state.scroll_wheel_at(true, meta.rect.x + 1, body_top, 120, 24);
    assert!(state.frame.has_selection());
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        5
    );
    assert_eq!(state.scroll.offset, 0);

    let copied = state
        .transcript_mouse(
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                meta.rect.x + 1,
                body_top,
            ),
            &mut NoopSink,
        )
        .expect("copied inline inspector selection");
    assert!(
        copied.contains("inline-line-"),
        "expected inline inspector lines, got:\n{copied}"
    );
    assert!(
        copied.lines().count() >= 7,
        "expected multi-line scrolled inline copy, got:\n{copied}"
    );
    assert_eq!(state.scroll.offset, 0);
}

#[test]
fn inspector_selection_freezes_snapshot_and_scroll_during_live_streaming_and_follow_reset() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut state = State::new(PromptOptions::default());
    state.layout.inspector.mode = crate::tui::layout::InspectorMode::Side;
    apply(
        &mut state,
        Update::Started {
            id: "run-live-iso".into(),
            conversation_id: "run-live-iso".into(),
        },
    );
    apply(
        &mut state,
        ev_tool_started(
            1,
            "run-live-iso",
            1,
            0,
            "run_shell",
            json!({"command": "tail -f log"}),
        ),
    );
    let initial_chunk = (1..=40)
        .map(|i| format!("initial-chunk-{i:02}"))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    apply(
        &mut state,
        ev(
            2,
            pb::session_event::Payload::ToolOutputDelta(pb::ToolOutputDelta {
                run_id: "run-live-iso".into(),
                call_id: "s1_c0".into(),
                stream: "stdout".into(),
                text: initial_chunk,
                parent_call_id: None,
            }),
        ),
    );
    let block_id = state.tool_blocks.focused_id().unwrap();
    assert!(state.tool_blocks.get(block_id).unwrap().follow_tool);

    let mut out = Vec::new();
    state.render_frame(&mut out, 120, 18).unwrap();
    let meta = state.frame.inspector.expect("side inspector meta");
    let body_top = meta.rect.y + meta.header_rows;
    let footer_row = meta.rect.bottom() - 1;

    // Start drag selection and scroll up 6 lines.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            meta.rect.x + 18,
            body_top + 2,
        ),
        &mut NoopSink,
    );
    state.scroll_wheel_at(true, meta.rect.x + 1, body_top, 120, 18);
    state.scroll_wheel_at(true, meta.rect.x + 1, body_top, 120, 18);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        6
    );

    out.clear();
    state.render_frame(&mut out, 120, 18).unwrap();
    let frozen_body_before: Vec<String> = (body_top..footer_row)
        .map(|y| {
            state
                .frame
                .renderer
                .grid_row_text(y)
                .chars()
                .skip(usize::from(meta.rect.x))
                .collect()
        })
        .collect();
    let frozen_footer_before: String = state
        .frame
        .renderer
        .grid_row_text(footer_row)
        .chars()
        .skip(usize::from(meta.rect.x))
        .collect();

    // Inject late-arriving output chunks AND a new ToolStarted (which resets block.scroll_from_bottom = 0 under follow_tool = true).
    apply(
        &mut state,
        ev(
            3,
            pb::session_event::Payload::ToolOutputDelta(pb::ToolOutputDelta {
                run_id: "run-live-iso".into(),
                call_id: "s1_c0".into(),
                stream: "stdout".into(),
                text: "LATE_CHUNK_SHOULD_NOT_APPEAR\nLATE_CHUNK_2\n".into(),
                parent_call_id: None,
            }),
        ),
    );
    apply(
        &mut state,
        ev_tool_started(
            4,
            "run-live-iso",
            1,
            1,
            "read_file",
            json!({"path": "late.rs"}),
        ),
    );
    // Live block's scroll_from_bottom was reset to 0 by follow_tool, but ActiveSelection holds scroll_offset = Some(6).
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );

    // Render mid-drag: painted body rows and footer percentage must stay frozen on the snapshot!
    out.clear();
    state.render_frame(&mut out, 120, 18).unwrap();
    let frozen_body_after: Vec<String> = (body_top..footer_row)
        .map(|y| {
            state
                .frame
                .renderer
                .grid_row_text(y)
                .chars()
                .skip(usize::from(meta.rect.x))
                .collect()
        })
        .collect();
    let frozen_footer_after: String = state
        .frame
        .renderer
        .grid_row_text(footer_row)
        .chars()
        .skip(usize::from(meta.rect.x))
        .collect();
    assert_eq!(
        frozen_body_after, frozen_body_before,
        "Inspector body rows must stay frozen on snapshot during active drag"
    );
    assert_eq!(
        frozen_footer_after, frozen_footer_before,
        "Inspector footer percentage must stay frozen on snapshot scroll during active drag"
    );

    // Mouse-up copies snapshot text (excluding late chunks) and writes back scroll_offset = 6.
    let copied = state
        .transcript_mouse(
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                meta.rect.x + 1,
                body_top,
            ),
            &mut NoopSink,
        )
        .expect("copied frozen inspector selection");
    assert!(copied.contains("initial-chunk-"));
    assert!(!copied.contains("LATE_CHUNK_SHOULD_NOT_APPEAR"));
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        6,
        "releasing Inspector drag must restore user's scrolled offset rather than snapping to 0"
    );

    // Esc cancellation during a mid-drag follow_tool reset must also preserve the user's scrolled offset.
    out.clear();
    state.render_frame(&mut out, 120, 18).unwrap();
    state.transcript_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            meta.rect.x + 18,
            body_top + 2,
        ),
        &mut NoopSink,
    );
    state.scroll_wheel_at(true, meta.rect.x + 1, body_top, 120, 18);
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        9
    );
    assert!(state.frame.last_click.is_none());
    // Simulate another follow_tool reset to 0 mid-drag.
    apply(
        &mut state,
        ev_tool_started(
            5,
            "run-live-iso",
            1,
            2,
            "read_file",
            json!({"path": "late2.rs"}),
        ),
    );
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        0
    );
    // Pressing Esc cancels selection without yanking scroll back to 0.
    crate::tui::input_loop::handle_input(
        &mut state,
        event::Event::Key(event::KeyEvent::new_with_kind(
            KeyCode::Esc,
            KeyModifiers::NONE,
            event::KeyEventKind::Press,
        )),
        &mut NoopSink,
    )
    .unwrap();
    assert!(!state.frame.has_selection());
    assert_eq!(
        state.tool_blocks.get(block_id).unwrap().scroll_from_bottom,
        9,
        "Esc cancellation must preserve user's scrolled Inspector offset"
    );
}

#[test]
fn intermediate_assistant_message_commits_prose_and_resume_preserves_order() {
    use crate::session_restore::{RestoredActivity, RestoredSession, RestoredTurn};
    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "run-prose-live".into(),
            conversation_id: "run-prose-live".into(),
        },
    );

    apply(
        &mut state,
        ev(
            1,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-prose-live".into(),
                step: 1,
                text: "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```".into(),
            }),
        ),
    );
    apply(
        &mut state,
        ev_assistant_msg(2, "run-prose-live", "Checking a.txt."),
    );
    apply(
        &mut state,
        ev_tool_started(
            3,
            "run-prose-live",
            1,
            0,
            "read_file",
            json!({"path": "a.txt"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(4, "run-prose-live", 1, 0, true, "hello", 8),
    );
    apply(
        &mut state,
        ev(
            5,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-prose-live".into(),
                step: 2,
                text: "Checked a.txt.".into(),
            }),
        ),
    );
    apply(
        &mut state,
        ev_assistant_msg(6, "run-prose-live", "Checked a.txt."),
    );
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-prose-live".into(),
            conversation_id: "run-prose-live".into(),
            state: "completed".into(),
            temporary: Some(false),
            final_response: "Checked a.txt.".into(),
            files_changed: Vec::new(),
            error: None,
        }),
    );

    let live_logs = state.logs();
    let p_intro = live_logs
        .find("Checking a.txt.")
        .expect("live intro prose must remain");
    let p_tool = live_logs.find("read_file").expect("tool block must render");
    let p_final = live_logs
        .find("Checked a.txt.")
        .expect("final reply must render");
    assert!(
        p_intro < p_tool && p_tool < p_final,
        "expected intro < tool < final in live transcript:\n{live_logs}"
    );
    assert_eq!(
        live_logs.matches("Checked a.txt.").count(),
        1,
        "final reply must not duplicate:\n{live_logs}"
    );

    // Resume renders the exact same chronological ordering with normal markdown entries.
    let restored = RestoredSession {
        session: pb::Session {
            id: "ses_prose".into(),
            status: pb::SessionStatus::Idle as i32,
            ..Default::default()
        },
        workspace: std::path::PathBuf::from("."),
        account_id: "default".into(),
        last_seq: 6,
        truncated: false,
        turns: vec![RestoredTurn {
            run_id: Some("run-prose-live".into()),
            state: "completed".into(),
            prompt: "read a.txt".into(),
            steered_prompts: Vec::new(),
            activities: vec![
                RestoredActivity::Message {
                    text: "Checking a.txt.".into(),
                },
                RestoredActivity::Tool {
                    timeline_item_id: "ti_tool".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "read_file".into(),
                    args: json!({"path": "a.txt"}),
                    ok: true,
                    cancelled: false,
                    output: "hello".into(),
                    elapsed_ms: 8,
                    pruned: false,
                    summary: Some("1 lines".into()),
                    subagent: None,
                },
            ],
            final_response: "Checked a.txt.".into(),
            files_changed: Vec::new(),
            model: None,
            usage: None,
            error: None,
            created_at_ms: 1,
        }],
    };
    state.load(restored);
    let resumed_logs = state.logs();
    let r_intro = resumed_logs
        .find("Checking a.txt.")
        .expect("resumed intro prose must render");
    let r_tool = resumed_logs
        .find("read_file")
        .expect("resumed tool block must render");
    let r_final = resumed_logs
        .find("Checked a.txt.")
        .expect("resumed final reply must render");
    assert!(
        r_intro < r_tool && r_tool < r_final,
        "expected intro < tool < final in resumed transcript:\n{resumed_logs}"
    );
}

#[test]
fn thought_before_intermediate_prose_splits_blocks_identically_live_and_resumed() {
    use crate::domain::{StepThought, ThoughtBlock};
    use crate::session_restore::{RestoredActivity, RestoredSession, RestoredTurn};

    let mut state = State::new(PromptOptions::default());
    apply(
        &mut state,
        Update::Started {
            id: "run-thought-prose".into(),
            conversation_id: "run-thought-prose".into(),
        },
    );
    apply(
        &mut state,
        ev(
            1,
            pb::session_event::Payload::ThoughtDelta(pb::ThoughtDelta {
                run_id: "run-thought-prose".into(),
                step: 1,
                block_index: 0,
                text: "Let me inspect the file first".into(),
                parent_call_id: None,
            }),
        ),
    );
    apply(
        &mut state,
        ev(
            2,
            pb::session_event::Payload::TextDelta(pb::TextDelta {
                run_id: "run-thought-prose".into(),
                step: 1,
                text: "Checking a.txt.\n```json\n{\"tool_calls\":[{\"tool\":\"read_file\",\"args\":{\"path\":\"a.txt\"}}]}\n```".into(),
            }),
        ),
    );
    apply(
        &mut state,
        ev_assistant_msg(3, "run-thought-prose", "Checking a.txt."),
    );
    apply(
        &mut state,
        ev_tool_started(
            4,
            "run-thought-prose",
            1,
            0,
            "read_file",
            json!({"path": "a.txt"}),
        ),
    );
    apply(
        &mut state,
        ev_tool_finished(5, "run-thought-prose", 1, 0, true, "hello", 8),
    );
    apply(
        &mut state,
        ev(
            6,
            pb::session_event::Payload::ThoughtDelta(pb::ThoughtDelta {
                run_id: "run-thought-prose".into(),
                step: 2,
                block_index: 0,
                text: "Ready to answer".into(),
                parent_call_id: None,
            }),
        ),
    );
    apply(
        &mut state,
        ev_assistant_msg(7, "run-thought-prose", "Checked a.txt."),
    );
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-thought-prose".into(),
            conversation_id: "run-thought-prose".into(),
            state: "completed".into(),
            temporary: Some(false),
            final_response: "Checked a.txt.".into(),
            files_changed: Vec::new(),
            error: None,
        }),
    );

    // Live run must seal Thought(1) into its own block before prose, then group Tool(1)+Thought(2) after prose.
    let live_ids = state.tool_blocks.block_ids().to_vec();
    assert_eq!(live_ids.len(), 2);
    let live_b0 = state.tool_blocks.get(live_ids[0]).unwrap();
    let live_b1 = state.tool_blocks.get(live_ids[1]).unwrap();
    assert_eq!(live_b0.items.len(), 1);
    assert!(live_b0.items[0].is_thought());
    assert_eq!(live_b1.items.len(), 2);
    assert!(live_b1.items[0].is_tool());
    assert!(live_b1.items[1].is_thought());
    let live_logs = state.logs();
    let p_intro = live_logs.find("Checking a.txt.").expect("live intro prose");
    let p_tool = live_logs.find("read_file").expect("live tool block");
    let p_final = live_logs.find("Checked a.txt.").expect("live final reply");
    assert!(
        p_intro < p_tool && p_tool < p_final,
        "expected thought1 < intro < tool+thought2 < final:\n{live_logs}"
    );

    let restored = RestoredSession {
        session: pb::Session {
            id: "ses_thought_prose".into(),
            status: pb::SessionStatus::Idle as i32,
            ..Default::default()
        },
        workspace: std::path::PathBuf::from("."),
        account_id: "default".into(),
        last_seq: 7,
        truncated: false,
        turns: vec![RestoredTurn {
            run_id: Some("run-thought-prose".into()),
            state: "completed".into(),
            prompt: "read a.txt".into(),
            steered_prompts: Vec::new(),
            activities: vec![
                RestoredActivity::Thought {
                    step: 1,
                    thought: StepThought::from_blocks_and_tokens(
                        vec![ThoughtBlock::plain("Let me inspect the file first")],
                        None,
                    )
                    .unwrap(),
                    thinking_ms: 20,
                },
                RestoredActivity::Message {
                    text: "Checking a.txt.".into(),
                },
                RestoredActivity::Tool {
                    timeline_item_id: "ti_tool".into(),
                    call_id: "s1_c0".into(),
                    step: 1,
                    index: 0,
                    tool: "read_file".into(),
                    args: json!({"path": "a.txt"}),
                    ok: true,
                    cancelled: false,
                    output: "hello".into(),
                    elapsed_ms: 8,
                    pruned: false,
                    summary: Some("1 lines".into()),
                    subagent: None,
                },
                RestoredActivity::Thought {
                    step: 2,
                    thought: StepThought::from_blocks_and_tokens(
                        vec![ThoughtBlock::plain("Ready to answer")],
                        None,
                    )
                    .unwrap(),
                    thinking_ms: 15,
                },
            ],
            final_response: "Checked a.txt.".into(),
            files_changed: Vec::new(),
            model: None,
            usage: None,
            error: None,
            created_at_ms: 1,
        }],
    };
    state.load(restored);
    let resumed_ids = state.tool_blocks.block_ids().to_vec();
    assert_eq!(resumed_ids.len(), 2);
    let res_b0 = state.tool_blocks.get(resumed_ids[0]).unwrap();
    let res_b1 = state.tool_blocks.get(resumed_ids[1]).unwrap();
    assert_eq!(res_b0.items.len(), 1);
    assert!(res_b0.items[0].is_thought());
    assert_eq!(res_b1.items.len(), 2);
    assert!(res_b1.items[0].is_tool());
    assert!(res_b1.items[1].is_thought());
    let resumed_logs = state.logs();
    let r_intro = resumed_logs
        .find("Checking a.txt.")
        .expect("resumed intro prose");
    let r_tool = resumed_logs.find("read_file").expect("resumed tool block");
    let r_final = resumed_logs
        .find("Checked a.txt.")
        .expect("resumed final reply");
    assert!(
        r_intro < r_tool && r_tool < r_final,
        "expected resumed thought1 < intro < tool+thought2 < final:\n{resumed_logs}"
    );
}
