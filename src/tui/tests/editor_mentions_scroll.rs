use super::*;

#[test]
fn mouse_selection_uses_painted_scrolled_rows_and_excludes_composer_and_menus() {
    let mut state = State::new(PromptOptions::default());
    state.log_markdown("visible first\nsecond row");
    for i in 1..=33 {
        state.log(&format!("tail-{i:02}"));
    }
    state.scroll.offset = 12;
    let mut out = Vec::new();
    state.render_frame(&mut out, 80, 26).unwrap();
    let layout = state.frame.layout().unwrap().clone();
    let transcript = layout.pane(crate::tui::layout::PaneId::Transcript).unwrap();
    let composer = layout.pane(crate::tui::layout::PaneId::Composer).unwrap();
    let top = transcript.y;
    assert_eq!(state.frame.transcript_start, 0);
    assert_eq!(state.scroll.offset, 12);
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, composer.y),
        &mut NoopSink,
    );
    assert!(
        !state.frame.has_selection(),
        "composer does not start a selection"
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 3, top + 1),
        &mut NoopSink,
    );
    state.log("new output while dragging");
    state.turn.stream = "new streamed text".into();
    assert_eq!(
        state.transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 3, top + 1),
            &mut NoopSink
        ),
        Some("sible first\nseco".into())
    );
    assert!(!state.frame.has_selection());
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    assert!(state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 2, top),
            &mut NoopSink
        )
        .is_none());
    state.overlay = Some(Overlay::Picker(SimpleMenu::new("Menu", Vec::new(), 0)));
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    assert!(!state.frame.has_selection());
}

#[test]
fn double_click_selects_text_block_and_drag_extends_by_blocks() {
    let mut state = State::new(PromptOptions::default());
    state.log_markdown("hello world_one two\nnext row");
    let mut out = Vec::new();
    state.render_frame(&mut out, 80, 26).unwrap();
    let top = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap()
        .y;
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };

    // First click + release copies nothing, arms double-click.
    assert!(state
        .transcript_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 8, top),
            &mut NoopSink
        )
        .is_none());
    assert!(state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 8, top),
            &mut NoopSink
        )
        .is_none());

    // Second click on `world_one` immediately selects the entire `world_one` block.
    assert!(state
        .transcript_mouse(
            mouse(MouseEventKind::Down(MouseButton::Left), 8, top),
            &mut NoopSink
        )
        .is_none());
    assert_eq!(
        state.frame.selection().and_then(|s| s.text()),
        Some("world_one".into())
    );

    // Dragging onto `two` extends the selection through the whole `two` block.
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 17, top),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection().and_then(|s| s.text()),
        Some("world_one two".into())
    );

    // Dragging backward onto `hello` extends to the start of `hello`.
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection().and_then(|s| s.text()),
        Some("hello world_one".into())
    );

    // Releasing copies the block-aligned selection.
    assert_eq!(
        state.transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 2, top),
            &mut NoopSink
        ),
        Some("hello world_one".into())
    );

    // Double-click followed immediately by release (no drag) also copies that block.
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, top),
        &mut NoopSink,
    );
    assert_eq!(
        state.transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 2, top),
            &mut NoopSink
        ),
        Some("hello".into())
    );

    // Micro-drag/jitter during first click must not disarm double-click.
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 8, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 9, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 9, top),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 10, top),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection().and_then(|s| s.text()),
        Some("world_one".into())
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 17, top),
        &mut NoopSink,
    );
    assert_eq!(
        state.transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 17, top),
            &mut NoopSink
        ),
        Some("world_one two".into())
    );
}

#[test]
fn wheel_and_page_scrolling_use_wrapped_stream_rows_and_clamp_after_resize() {
    let mut state = State::new(PromptOptions::default());
    state.log("history");
    state.turn.stream = "abcdefg ".repeat(60);
    let viewport = usize::from(
        state
            .solve_layout_with_editor(24, 10)
            .unwrap()
            .0
            .pane(crate::tui::layout::PaneId::Transcript)
            .unwrap()
            .h,
    );
    let maximum = state.transcript_lines(24).len() - viewport;
    state.scroll_wheel(true, 24, 10);
    assert_eq!(state.scroll.offset, 3);
    state.scroll_transcript(true, usize::MAX, 24, 10);
    assert_eq!(state.scroll.offset, maximum);
    state.scroll.offset = usize::MAX;
    state.scroll_wheel(false, 24, 10);
    assert_eq!(state.scroll.offset, maximum - 3);
    state.scroll_transcript(false, usize::MAX, 24, 10);
    assert_eq!(state.scroll.offset, 0);
}

#[test]
fn wheel_scrolls_open_menu_without_changing_draft_or_transcript_offset() {
    let mut state = State::new(PromptOptions::default());
    state.composer.editor.set("draft".into());
    state.scroll.offset = 4;
    state.overlay = Some(Overlay::Picker(SimpleMenu::new(
        "fixture",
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
        0,
    )));
    state.scroll_wheel(false, 80, 24);
    state.scroll_wheel(false, 80, 24);
    assert_eq!(state.picker().unwrap().selected, 1);
    state.scroll_wheel(true, 80, 24);
    assert_eq!(state.picker().unwrap().selected, 0);
    assert_eq!(state.scroll.offset, 4);
    assert_eq!(state.composer.editor.text, "draft");
}

#[test]
fn input_history_preserves_draft_and_ignores_down_at_the_end() {
    let mut state = State::new(PromptOptions::default());
    state.remember("first task");
    state.remember("/model");
    state.composer.editor.set("unfinished draft".into());
    state.next_input();
    assert_eq!(state.composer.editor.text, "unfinished draft");
    state.previous_input();
    assert_eq!(state.composer.editor.text, "/model");
    state.previous_input();
    assert_eq!(state.composer.editor.text, "first task");
    state.previous_input();
    assert_eq!(state.composer.editor.text, "first task");
    state.next_input();
    assert_eq!(state.composer.editor.text, "/model");
    state.next_input();
    assert_eq!(state.composer.editor.text, "unfinished draft");
}

#[test]
fn paste_submission_history_and_failed_submission_keep_literal_full_payload() {
    let dir = tempfile::tempdir().unwrap();
    let options = PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    };
    let mut state = State::new(options.clone());
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    let payload = format!("\n/exit @missing @@literal\n{}\n", "\u{754c}".repeat(1001));
    state.paste(&payload);
    let expected = state.composer.editor.draft();
    let (mut tx, rx) = mpsc::sync_channel(4);
    assert!(
        !state.submit(&mut tx),
        "a hidden slash command is prompt text"
    );
    let Command::Start(request, files, _, _) = rx.try_recv().unwrap() else {
        panic!("expected prompt submission");
    };
    assert_eq!(request.task, payload);
    assert!(files.is_empty());
    assert!(!state.logs().contains("[Pasted Content"));
    assert!(state.logs().contains(&payload));
    state.error("fixture error");
    assert_eq!(state.composer.editor.draft(), expected);
    assert!(state
        .composer
        .editor
        .display_text()
        .contains("[Pasted Content"));

    let mut restarted = State::new(options);
    restarted.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    restarted.load_history();
    restarted.previous_input();
    assert_eq!(restarted.composer.editor.draft(), expected);
    restarted.composer.editor.expand_paste();
    assert!(
        !restarted.submit(&mut tx),
        "expanded paste keeps literal slash semantics"
    );
    let Command::Start(request, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected prompt submission");
    };
    assert_eq!(request.task, payload);
}

#[test]
fn paste_limit_reports_error_and_keeps_draft_for_editing() {
    let mut state = State::new(PromptOptions::default());
    state.paste(&"a".repeat(1001));
    let expected = state.composer.editor.draft();
    state.paste(&"b".repeat(editor::MAX_INPUT_BYTES));
    assert_eq!(state.composer.editor.draft(), expected);
    assert!(state.logs().contains("48,000-byte input limit"));
    assert!(state.logs().contains("draft is unchanged"));
}

#[test]
fn unicode_cursor_paste_and_wrap_are_safe() {
    let mut e = Editor::default();
    e.insert("\u{754c}\u{8a9e}\r\nabc");
    e.left();
    e.backspace();
    e.insert("界");
    assert_eq!(e.text, "\u{754c}\u{8a9e}\na界c");
    e.cursor = 0;
    e.delete();
    assert_eq!(e.text, "\u{8a9e}\na界c");
    let (rows, pos) = e.layout(3);
    assert_eq!(rows, vec!["\u{8a9e}", "a界", "c"]);
    assert_eq!(pos, (0, 0));
    e.insert("\u{1b}[31m");
    assert!(!e.text.contains('\u{1b}'));
}

#[test]
fn completion_handles_slash_commands_and_leaves_mentions_to_popup() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a b.txt"), "x").unwrap();
    let mut e = Editor::default();
    e.set("read @a".into());
    assert!(complete(&e, dir.path()).is_none());
    e.set("mail x@y".into());
    assert!(complete(&e, dir.path()).is_none());
    e.set("/mo".into());
    assert_eq!(
        complete(&e, dir.path()).unwrap().values,
        vec!["/mode ", "/model "]
    );
    e.set("@git:".into());
    assert!(complete(&e, dir.path()).is_none());
}

#[test]
fn selection_render_uses_in_place_updates_without_full_screen_clear() {
    let mut state = State::new(PromptOptions::default());
    state.log("alpha beta gamma\nsecond line");

    let mut normal_frame = Vec::new();
    state.render_frame(&mut normal_frame, 80, 26).unwrap();
    let normal_str = String::from_utf8(normal_frame).unwrap();
    assert!(normal_str.contains("\x1b[1;1H\x1b[J"));
    assert!(!normal_str.contains("\x1b[2J"));

    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 0,
            row: 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 4,
            row: 1,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());

    let mut selection_frame = Vec::new();
    state.render_frame(&mut selection_frame, 80, 26).unwrap();
    let sel_str = String::from_utf8(selection_frame).unwrap();
    assert!(
        !sel_str.contains("\x1b[J") && !sel_str.contains("\x1b[2J"),
        "active selection frame must not wipe entire screen"
    );
    assert!(
        !sel_str.is_empty(),
        "active selection must emit minimal in-place diff"
    );
    assert_eq!(
        state.frame.renderer.grid().get(0, 1).unwrap().bg,
        crate::tui::canvas::PackedColor::from_color(state.theme.selected_background)
    );
    assert_eq!(
        state.frame.renderer.grid().get(10, 1).unwrap().bg,
        crate::tui::canvas::PackedColor::from_color(state.theme.background)
    );
}

#[test]
fn multiline_prompt_renders_every_line_verbatim_and_survives_subsequent_output() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, _rx) = mpsc::sync_channel(4);

    // Simulate Alt+Enter multi-line entry with blank line, mention on line 3, and long wrapped line.
    let prompt = "첫 번째 줄\n두 번째 줄\n\n세 번째 줄 @src/tui.rs 참고\nabcdefghijklmnopqrstuvwxyz1234567890";
    state.composer.editor.set(prompt.into());
    assert!(!state.submit(&mut tx));

    // Render at width 32 (transcript wrap width = 31, body width = 29).
    let mut out = Vec::new();
    state.render_frame(&mut out, 32, 20).expect("render_frame");
    let rendered_ansi = String::from_utf8(out.clone()).unwrap();
    assert!(
        !rendered_ansi.contains('\n'),
        "raw-mode frame output must never contain literal LF characters"
    );

    let transcript_lines = state.frame.all_transcript.to_vec();
    let row_texts: Vec<String> = transcript_lines
        .iter()
        .map(|line| line.iter().map(|s| s.text.as_str()).collect())
        .collect();
    // Blank separator + divider + 5 logical lines (last line wraps into 2 visual rows) = 8 rows.
    assert_eq!(row_texts.len(), 8, "unexpected rows: {row_texts:?}");
    assert_eq!(row_texts[0], "");
    assert_eq!(row_texts[1], "─".repeat(31));
    assert_eq!(row_texts[2], "> 첫 번째 줄");
    assert_eq!(row_texts[3], "  두 번째 줄");
    assert_eq!(row_texts[4], "");
    assert_eq!(row_texts[5], "  세 번째 줄 @[src/tui.rs] 참고");
    assert_eq!(row_texts[6], "  abcdefghijklmnopqrstuvwxyz123");
    assert_eq!(row_texts[7], "  4567890");
    assert!(
        transcript_lines[5]
            .iter()
            .any(|span| span.text == "@[src/tui.rs]" && span.face.code && span.face.bold),
        "mention on later prompt line must stay highlighted"
    );
    assert!(transcript_lines
        .iter()
        .flatten()
        .all(|span| !span.text.contains('\n')));
    assert_eq!(
        state.frame.renderer.grid_row_text(2).trim_end(),
        "> 첫 번째 줄"
    );

    // Subsequent output must append below all prompt lines without overwriting or truncating them.
    state.log_markdown("assistant reply");
    out.clear();
    state
        .render_frame(&mut out, 32, 20)
        .expect("render_frame after reply");
    let after_rows: Vec<String> = state
        .frame
        .all_transcript
        .to_vec()
        .iter()
        .map(|line| line.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert_eq!(after_rows[2], "> 첫 번째 줄");
    assert_eq!(after_rows[3], "  두 번째 줄");
    assert_eq!(after_rows[4], "");
    assert_eq!(after_rows[5], "  세 번째 줄 @[src/tui.rs] 참고");
    assert_eq!(after_rows[6], "  abcdefghijklmnopqrstuvwxyz123");
    assert_eq!(after_rows[7], "  4567890");
    assert_eq!(after_rows[8], "assistant reply");
}

#[test]
fn theme_menu_previews_on_move_and_restores_on_cancel_or_saves_on_enter() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tx, _) = mpsc::sync_channel(4);
    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        account: "default".into(),
        ..Default::default()
    });
    state.session.preferences = Some(Preferences::open(dir.path()).unwrap());
    assert_eq!(state.theme.id, "terminal");

    // Opening `/theme` and moving down (or wheel) previews immediately without saving or logging.
    state.composer.editor.set("/theme".into());
    assert!(!state.submit(&mut tx));
    assert!(state.theme_overlay().is_some());

    overlay_key(&mut state, KeyCode::Down, &mut tx);
    assert_eq!(state.theme.id, "volvox");
    state.scroll_wheel(false, 100, 26);
    assert_eq!(state.theme.id, "monokai");
    assert_eq!(
        state.session.preferences.as_ref().unwrap().theme(),
        "terminal"
    );
    assert!(!state.logs().contains("Theme:"));

    // Esc restores original theme without writing preferences.
    overlay_key(&mut state, KeyCode::Esc, &mut tx);
    assert!(!state.has_overlay());
    assert_eq!(state.theme.id, "terminal");
    assert_eq!(
        state.session.preferences.as_ref().unwrap().theme(),
        "terminal"
    );

    // Re-opening, previewing, and pressing Enter persists and logs the chosen theme.
    state.composer.editor.set("/theme".into());
    assert!(!state.submit(&mut tx));
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    assert_eq!(state.theme.id, "monokai");
    overlay_key(&mut state, KeyCode::Enter, &mut tx);
    assert_eq!(state.theme.id, "monokai");
    assert_eq!(
        state.session.preferences.as_ref().unwrap().theme(),
        "monokai"
    );
    assert!(state.logs().contains("Theme: Monokai"));
}

#[test]
fn theme_menu_renders_split_preview_on_wide_terminals() {
    let (mut tx, _) = mpsc::sync_channel(4);
    let mut state = State::new(PromptOptions::default());
    state.composer.editor.set("/theme".into());
    assert!(!state.submit(&mut tx));
    overlay_key(&mut state, KeyCode::Down, &mut tx);
    assert_eq!(state.theme.id, "volvox");

    let mut wide = Vec::new();
    state.render_frame(&mut wide, 110, 26).unwrap();
    let wide_str = String::from_utf8(wide).unwrap();
    assert!(wide_str.contains("› Volvox"));
    assert!(wide_str.contains("│"));
    assert!(wide_str.contains("Preview ·"));
    assert!(wide_str.contains("(volvox)"));
    assert!(wide_str.contains("summarize"));
    assert!(wide_str.contains("is_active()"));
    // Volvox uses its soft pond background with highlight, danger, and code colors.
    assert!(wide_str.contains(&format!(
        "{}",
        crossterm::style::SetBackgroundColor(crossterm::style::Color::Rgb {
            r: 0x23,
            g: 0x28,
            b: 0x25
        })
    )));
    assert!(wide_str.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 0xb2,
            g: 0xdb,
            b: 0x7c
        })
    )));
    assert!(wide_str.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 0xf4,
            g: 0x7a,
            b: 0x81
        })
    )));
    assert!(wide_str.contains(&format!(
        "{}",
        crossterm::style::SetForegroundColor(crossterm::style::Color::Rgb {
            r: 0x72,
            g: 0xd6,
            b: 0xe1
        })
    )));

    // Narrow terminal omits the side preview and keeps the single-column picker intact.
    let mut narrow = Vec::new();
    state.render_frame(&mut narrow, 48, 24).unwrap();
    let narrow_str = String::from_utf8(narrow).unwrap();
    assert!(narrow_str.contains("› Volvox"));
    assert!(!narrow_str.contains("Preview ·"));
    assert!(!narrow_str.contains("fn summarize"));
}

#[test]
fn safe_row_width_prevents_terminal_autowrap_scroll() {
    // Bottom row (row + 1 >= height) must reserve the final cell (width - 1)
    // to prevent autowrap scroll-up on Windows Console and others.
    assert_eq!(crate::tui::render::safe_row_width(25, 80, 26), 79);
    assert_eq!(crate::tui::render::safe_row_width(5, 100, 6), 99);

    // Non-bottom rows can occupy the full width.
    assert_eq!(crate::tui::render::safe_row_width(0, 80, 26), 80);
    assert_eq!(crate::tui::render::safe_row_width(24, 80, 26), 80);
    assert_eq!(crate::tui::render::safe_row_width(4, 100, 6), 100);
}

#[test]
fn drag_selection_autoscrolls_transcript_past_edges_and_survives_live_output() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut state = State::new(PromptOptions::default());
    for i in 1..=35 {
        state.log(&format!("row-{i:02}-alpha beta"));
    }
    state.scroll.offset = 15;
    let mut out = Vec::new();
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let layout = state.frame.layout().unwrap().clone();
    let transcript = layout.pane(crate::tui::layout::PaneId::Transcript).unwrap();
    let footer = layout.pane(crate::tui::layout::PaneId::Footer).unwrap();
    let vp = usize::from(transcript.h);
    assert!(vp >= 10);

    // Anchor on the first visible line and drag below the transcript (into footer row).
    let first_visible = state.frame.transcript_start;
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, transcript.y),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Transcript)
    );

    // Dragging >= 2 rows past transcript end scrolls down by 2 lines immediately.
    let scroll_before = state.scroll.offset;
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 10, footer.y),
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, scroll_before - 2);

    // Live output/streaming arriving mid-drag does not alter the snapshotted selection.
    state.log("row-36-live-arrival");
    state.turn.stream = "streaming mid-drag".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // Wheel down while dragging scrolls further and extends selection cleanly.
    state.scroll_wheel_at(false, 10, footer.y, 80, 16);
    assert_eq!(state.scroll.offset, scroll_before - 5);

    // Timer tick autoscroll after >50ms interval continues scrolling down.
    state.frame.selection_drag_mut().unwrap().last_autoscroll =
        Instant::now() - Duration::from_millis(80);
    assert!(state.tick_selection_autoscroll());
    assert_eq!(state.scroll.offset, scroll_before - 7);

    let copied = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 10, footer.y),
            &mut NoopSink,
        )
        .expect("copied multi-scroll selection");
    let copied_lines: Vec<&str> = copied.lines().collect();
    assert_eq!(
        copied_lines.len(),
        vp + (scroll_before - state.scroll.offset)
    );
    assert!(copied.contains(&format!("row-{:02}-alpha", first_visible + 1)));
    assert!(!copied.contains("row-36-live-arrival"));
    // Render after drag copy to flush post-drag state: absorbs the live lines that arrived during drag
    // into the scroll anchor and resets `scroll_relative` before the next test reassigns `state.scroll.offset = 4`.
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after drag");

    // Default layout (show_top_bar = false): horizontal drag along row 0 does not scroll;
    // dwelling or repeating identical Drag(col, 0) scrolls up across earlier history.
    state.scroll.offset = 4;
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let transcript = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    assert_eq!(transcript.y, 0);
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, 3),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 5, 0),
        &mut NoopSink,
    );
    assert_eq!(
        state.scroll.offset, 4,
        "arriving on row 0 must not jump scroll"
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 8, 0),
        &mut NoopSink,
    );
    assert_eq!(
        state.scroll.offset, 4,
        "horizontal drag across row 0 must not scroll"
    );
    // Repeating the exact same top-edge cell scrolls up 1 line immediately.
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 8, 0),
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 5);
    // Dwell at row 0 also triggers upward autoscroll on timer tick.
    if let Some(drag) = state.frame.selection_drag_mut() {
        drag.entered_top_at = Some(Instant::now() - Duration::from_millis(220));
        drag.last_autoscroll = Instant::now() - Duration::from_millis(80);
    }
    assert!(state.tick_selection_autoscroll());
    assert_eq!(state.scroll.offset, 6);
    let top_copied = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 0, 0),
            &mut NoopSink,
        )
        .expect("upward scrolled selection");
    assert_eq!(top_copied.lines().count(), 4 + (6 - 4));

    // When show_top_bar = true (transcript.y == 1), dragging onto row 0 scrolls up immediately.
    state.layout.show_top_bar = true;
    state.scroll.offset = 4;
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let transcript = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    assert_eq!(transcript.y, 1);
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, 3),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 0, 0),
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 5);
    state.frame.selection_drag_mut().unwrap().last_autoscroll =
        Instant::now() - Duration::from_millis(80);
    assert!(state.tick_selection_autoscroll());
    assert_eq!(state.scroll.offset, 6);
    state.transcript_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 0, 0),
        &mut NoopSink,
    );
}

#[test]
fn lower_ui_regions_are_independently_selectable_without_prompt_prefix() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut state = State::new(PromptOptions::default());
    state.log("Transcript line one");
    state
        .composer
        .editor
        .set("prompt alpha\nprompt beta".into());
    state.turn.subagents.push(SubagentView {
        id: "sub-1".into(),
        parent_call_id: "s1_c0".into(),
        mode: "explore".into(),
        label: "worker".into(),
        resolved_model: "gemini/flash".into(),
        current_step: 1,
        max_steps: 8,
        tool_count: 1,
        current_tool: "read_file src/lib.rs".into(),
        current_tool_call_id: "s1_c0/s1_c0".into(),
        phase: "working".into(),
        detail: "reading files".into(),
        started: Instant::now(),
    });
    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    let layout = state.frame.layout().unwrap().clone();
    let composer = layout.pane(crate::tui::layout::PaneId::Composer).unwrap();
    let subagents = layout.pane(crate::tui::layout::PaneId::Subagents).unwrap();
    let hint = layout.pane(crate::tui::layout::PaneId::Hint).unwrap();
    let footer = layout.pane(crate::tui::layout::PaneId::Footer).unwrap();
    assert_eq!(composer.h, 2);
    assert_eq!(subagents.h, 1);
    assert_eq!(hint.h, 1);
    assert_eq!(footer.h, 1);

    // 1. Composer multi-line selection strips "> " / "  " gutter and clamps on vertical drift.
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, composer.y),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Composer)
    );
    // Drag down past composer into footer: clamps strictly inside composer band.
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 50, footer.y),
        &mut NoopSink,
    );
    let mut sel_frame = Vec::new();
    state
        .render_frame(&mut sel_frame, 100, 20)
        .expect("render_frame during composer selection");
    let sel_rendered = String::from_utf8_lossy(&sel_frame);
    let expect_col_3 = format!("\x1b[{};3H", composer.y + 1);
    assert!(
        sel_rendered.contains(&expect_col_3),
        "composer highlight must start after the 2-cell gutter"
    );
    let normal_bg = crate::tui::canvas::PackedColor::from_color(state.theme.background);
    let sel_bg = crate::tui::canvas::PackedColor::from_color(
        markdown::span_colors(markdown::Face::TEXT, &state.theme, true).1,
    );
    assert_eq!(
        state.frame.renderer.grid().get(0, composer.y).unwrap().bg,
        normal_bg
    );
    assert_eq!(
        state.frame.renderer.grid().get(1, composer.y).unwrap().bg,
        normal_bg
    );
    assert_eq!(
        state.frame.renderer.grid().get(2, composer.y).unwrap().bg,
        sel_bg
    );
    let copied_composer = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 50, footer.y),
            &mut NoopSink,
        )
        .expect("copied composer text");
    assert_eq!(copied_composer, "prompt alpha\nprompt beta");

    // Double-click inside composer selects the word under the cursor without gutter offset bugs.
    // Column 2 is 'p' of "prompt", column 9 is 'a' of "alpha".
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 9, composer.y),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 9, composer.y),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 9, composer.y),
        &mut NoopSink,
    );
    assert_eq!(
        state
            .transcript_mouse(
                mouse(MouseEventKind::Up(MouseButton::Left), 9, composer.y),
                &mut NoopSink
            )
            .as_deref(),
        Some("alpha")
    );

    // 2. Footer (status bar) selection copies status text and clamps if dragged upward.
    let expected_footer = state.frame.renderer.grid_row_text(footer.y);
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, footer.y),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Footer)
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 12, footer.y),
        &mut NoopSink,
    );
    let copied_footer = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 12, footer.y),
            &mut NoopSink,
        )
        .expect("copied footer slice");
    let expected_slice: String = expected_footer.chars().take(13).collect();
    assert_eq!(copied_footer, expected_slice);

    // 3. Hint selection preserves hint text during drag rather than overwriting with "Drag to select".
    state.frame.clipboard_notice = None;
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    let expected_hint = state.frame.renderer.grid_row_text(hint.y);
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 1, hint.y),
        &mut NoopSink,
    );
    assert_eq!(state.frame.selection_target(), Some(SelectionTarget::Hint));
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 9, hint.y),
        &mut NoopSink,
    );
    let mut hint_frame = Vec::new();
    state
        .render_frame(&mut hint_frame, 100, 20)
        .expect("render_frame during hint selection");
    assert!(!state
        .frame
        .renderer
        .grid_row_text(hint.y)
        .contains("Drag to select"));
    assert!(!String::from_utf8_lossy(&hint_frame).contains("Drag to select"));
    let copied_hint = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 9, hint.y),
            &mut NoopSink,
        )
        .expect("copied hint text");
    let expected_hint_slice: String = expected_hint.chars().skip(1).take(9).collect();
    assert_eq!(copied_hint, expected_hint_slice);

    // 4. Subagents banner is also independently selectable.
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, subagents.y),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Subagents)
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 40, subagents.y),
        &mut NoopSink,
    );
    let copied_subagent = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 40, subagents.y),
            &mut NoopSink,
        )
        .expect("copied subagent row");
    assert!(copied_subagent.contains("worker"));

    // 5. Empty composer ignores clicks so accidental clicks on empty prompt don't select.
    state.composer.editor.set(String::new());
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    let composer = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Composer)
        .unwrap();
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, composer.y),
        &mut NoopSink,
    );
    assert!(!state.frame.has_selection());

    // 6. Live transcript updates while a non-transcript region is selected still sync painted_all_transcript.
    state.composer.editor.set("keep composer".into());
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    let layout = state.frame.layout().unwrap().clone();
    let composer = layout.pane(crate::tui::layout::PaneId::Composer).unwrap();
    let transcript = layout.pane(crate::tui::layout::PaneId::Transcript).unwrap();
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 2, composer.y),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Composer)
    );
    for i in 1..=30 {
        state.log(&format!("live-after-composer-{i:02}"));
    }
    state
        .render_frame(&mut out, 100, 20)
        .expect("render_frame with live transcript during composer selection");
    assert_eq!(
        state.frame.all_transcript.len(),
        state.frame.transcript_start + usize::from(transcript.h)
    );
    // Release composer selection and immediately click last transcript row without an intervening render.
    state.transcript_mouse(
        mouse(MouseEventKind::Up(MouseButton::Left), 2, composer.y),
        &mut NoopSink,
    );
    let last_row = transcript.bottom() - 1;
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), 0, last_row),
        &mut NoopSink,
    );
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Transcript)
    );
    state.transcript_mouse(
        mouse(MouseEventKind::Drag(MouseButton::Left), 30, last_row),
        &mut NoopSink,
    );
    let copied_live = state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), 30, last_row),
            &mut NoopSink,
        )
        .expect("copied newly arrived transcript row");
    assert!(copied_live.contains("live-after-composer-30"));
}

#[test]
fn scroll_bottom_button_appears_centered_when_scrolled_and_jumps_to_bottom_on_click() {
    let mouse = |kind, column, row| event::MouseEvent {
        kind,
        column,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();

    // Short transcript cannot scroll even if `scroll > 0`; button must stay hidden.
    state.log("Short line");
    state.scroll.offset = 5;
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .is_none());

    // Add enough lines to overflow viewport, then scroll up.
    for i in 1..=35 {
        state.log(&format!("scroll-row-{i:02}"));
    }
    state.scroll.offset = 8;
    state.frame.clipboard_notice = Some("Copied 12 characters to clipboard.".into());
    out.clear();
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    let layout = state.frame.layout().unwrap().clone();
    let hint = layout.pane(crate::tui::layout::PaneId::Hint).unwrap();
    let composer = layout.pane(crate::tui::layout::PaneId::Composer).unwrap();
    assert_eq!(state.frame.effective_scroll, 8);
    let btn = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .expect("jump-to-bottom button must appear when scrolled up");
    let (btn_row, btn_start, btn_end) = (btn.y, btn.x, btn.right());
    assert_eq!(btn_row, hint.y);
    assert_eq!(hint.y + 1, composer.y);
    let mid = (btn_start + btn_end) / 2;
    assert!(
        (45..=55).contains(&mid),
        "button should sit above center of 100-col prompt, got {btn_start}..{btn_end}"
    );
    let hint_text = state.frame.renderer.grid_row_text(hint.y);
    assert!(hint_text.contains("[ ↓ Jump to bottom ]"));
    assert!(hint_text.contains("Copied 12 characters to clipboard."));

    // Clicking outside the button does not reset scroll.
    state.transcript_mouse(
        mouse(
            MouseEventKind::Down(MouseButton::Left),
            btn_start - 1,
            btn_row,
        ),
        &mut NoopSink,
    );
    state.transcript_mouse(
        mouse(
            MouseEventKind::Up(MouseButton::Left),
            btn_start - 1,
            btn_row,
        ),
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 8);

    // Clicking inside the button jumps immediately to bottom (`scroll = 0`) without selecting.
    state.transcript_mouse(
        mouse(MouseEventKind::Down(MouseButton::Left), mid, btn_row),
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.frame.has_selection());
    assert!(state
        .transcript_mouse(
            mouse(MouseEventKind::Up(MouseButton::Left), mid, btn_row),
            &mut NoopSink
        )
        .is_none());

    out.clear();
    state.render_frame(&mut out, 100, 20).expect("render_frame");
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .is_none());
    assert!(!state
        .frame
        .renderer
        .grid_row_text(hint.y)
        .contains("[ ↓ Jump to bottom ]"));
}

#[test]
fn async_mention_popup_renders_below_composer_and_supports_navigation_selection_and_dismiss() {
    use crate::tui::mentions::{MentionKind, MentionMatch};

    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {}").unwrap();
    std::fs::write(dir.path().join("a b.txt"), "spaced").unwrap();

    let mut state = State::new(PromptOptions {
        workspace: dir.path().into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(8);

    state.composer.editor.set("open @dd".into());
    state.refresh_mention(&mut tx);
    assert!(state.mention_loading());
    let Command::SearchMentions { id, query, .. } = rx.try_recv().unwrap() else {
        panic!("expected Command::SearchMentions");
    };
    assert_eq!(query, "dd");

    // While searching, the loading spinner and cancel hint render below the composer
    // with the full fixed 10-row completion height so the prompt row never shifts.
    let mut out = Vec::new();
    state.render_frame(&mut out, 100, 26).unwrap();
    let loading_layout = state.frame.layout().unwrap().clone();
    let loading_completion = loading_layout
        .pane(crate::tui::layout::PaneId::Completion)
        .unwrap();
    let loading_composer = loading_layout
        .pane(crate::tui::layout::PaneId::Composer)
        .unwrap();
    assert_eq!(loading_completion.h, 10);
    assert!(loading_completion.y >= loading_composer.bottom());
    let loading_screen = state.frame.renderer.grid_text();
    assert!(loading_screen.contains("Fetching matches for \"dd\"..."));
    assert!(loading_screen.contains("esc Cancel"));

    // Stale response with old/wrong ID is ignored.
    apply(
        &mut state,
        Update::MentionMatches {
            id: id + 99,
            query: "dd".into(),
            matches: vec![],
            total: 0,
        },
    );
    assert!(state.mention_loading());

    // Deliver 9 matches -> 7 visible rows + overflow indicator ("↓ 2 more") + footer hint.
    let matches: Vec<MentionMatch> = (0..9)
        .map(|i| MentionMatch {
            display: if i == 1 {
                "src/".into()
            } else {
                format!("file_{i}_dd.rs")
            },
            kind: if i == 1 {
                MentionKind::Dir
            } else {
                MentionKind::File
            },
            detail: dir
                .path()
                .join(format!("file_{i}_dd.rs"))
                .display()
                .to_string(),
            score: 100 - i as i64,
            recent: false,
        })
        .collect();
    apply(
        &mut state,
        Update::MentionMatches {
            id,
            query: "dd".into(),
            matches,
            total: 9,
        },
    );
    assert!(!state.mention_loading());

    out.clear();
    state.render_frame(&mut out, 100, 26).unwrap();
    let results_layout = state.frame.layout().unwrap().clone();
    let results_completion = results_layout
        .pane(crate::tui::layout::PaneId::Completion)
        .unwrap();
    let results_composer = results_layout
        .pane(crate::tui::layout::PaneId::Composer)
        .unwrap();
    assert_eq!(results_completion.h, 10);
    assert_eq!(results_composer, loading_composer);
    assert!(results_completion.y >= results_composer.bottom());
    let rendered = state.frame.renderer.grid_text();
    assert!(rendered.contains("file_0_dd.rs"));
    assert!(rendered.contains("↓ 2 more"));
    assert!(rendered.contains("↑/↓ Navigate · enter Select · tab Complete · esc Cancel"));

    // Navigate down to `src/` (Dir) and select -> inserts `@[src/` and triggers search inside `src/`.
    state.move_mention(false);
    assert_eq!(state.composer.mention.as_ref().unwrap().selected, 1);
    assert!(state.select_mention(&mut tx));
    assert_eq!(state.composer.editor.text, "open @[src/");
    let Command::SearchMentions {
        query: sub_query, ..
    } = rx.try_recv().unwrap()
    else {
        panic!("expected directory drill-down SearchMentions");
    };
    assert_eq!(sub_query, "src/");

    // Esc dismisses and stays dismissed for this token offset.
    state.dismiss_mention();
    assert!(state.composer.mention.is_none());
    state.refresh_mention(&mut tx);
    assert!(state.composer.mention.is_none());
    assert!(rx.try_recv().is_err());

    // Burst Tab while loading falls back synchronously so `@a\t` works deterministically.
    state.composer.editor.set("read @a".into());
    state.refresh_mention(&mut tx);
    let _ = rx.try_recv();
    assert!(state.mention_loading());
    assert!(state.tab_complete_mention(&mut tx));
    assert_eq!(state.composer.editor.text, "read @[a b.txt] ");
    assert!(state.composer.mention.is_none());

    // Wheel inside completion band moves selection without changing transcript scroll;
    // clicking a match row inserts it.
    state.composer.editor.set("@".into());
    state.refresh_mention(&mut tx);
    let Command::SearchMentions { id: id3, .. } = rx.try_recv().unwrap() else {
        panic!("expected SearchMentions");
    };
    apply(
        &mut state,
        Update::MentionMatches {
            id: id3,
            query: "".into(),
            matches: vec![
                MentionMatch {
                    display: "first.rs".into(),
                    kind: MentionKind::File,
                    detail: dir.path().join("first.rs").display().to_string(),
                    score: 100,
                    recent: false,
                },
                MentionMatch {
                    display: "second.rs".into(),
                    kind: MentionKind::File,
                    detail: dir.path().join("second.rs").display().to_string(),
                    score: 90,
                    recent: false,
                },
            ],
            total: 2,
        },
    );
    state.render_frame(&mut out, 100, 26).unwrap();
    let layout3 = state.frame.layout().unwrap().clone();
    let comp3 = layout3
        .pane(crate::tui::layout::PaneId::Completion)
        .unwrap();
    let composer3 = layout3.pane(crate::tui::layout::PaneId::Composer).unwrap();
    assert_eq!(comp3.h, 10);
    assert_eq!(composer3, results_composer);
    state.scroll_wheel_at(false, 10, comp3.y + 1, 100, 26);
    assert_eq!(state.composer.mention.as_ref().unwrap().selected, 1);
    assert_eq!(state.scroll.offset, 0);

    // Clicking an empty padded row inside the fixed completion band does not select an item.
    let empty_click = event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: comp3.y + 4,
        modifiers: KeyModifiers::NONE,
    };
    assert!(state.completion_mouse(empty_click, &mut tx));
    assert_eq!(state.composer.editor.text, "@");
    assert!(state.composer.mention.is_some());

    let click = event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 5,
        row: comp3.y + 2,
        modifiers: KeyModifiers::NONE,
    };
    assert!(state.completion_mouse(click, &mut tx));
    assert_eq!(state.composer.editor.text, "@[second.rs] ");
    assert!(state.composer.mention.is_none());

    // Git commits without a subject keep empty `detail` for search and display "Git commit" on render.
    state.composer.editor.set("@git:".into());
    state.refresh_mention(&mut tx);
    let Command::SearchMentions { id: id4, .. } = rx.try_recv().unwrap() else {
        panic!("expected SearchMentions");
    };
    apply(
        &mut state,
        Update::MentionMatches {
            id: id4,
            query: "git:".into(),
            matches: vec![MentionMatch {
                display: "git:abc1234".into(),
                kind: MentionKind::Git,
                detail: String::new(),
                score: 100_000,
                recent: false,
            }],
            total: 1,
        },
    );
    out.clear();
    state.render_frame(&mut out, 100, 26).unwrap();
    let git_rendered = state.frame.renderer.grid_text();
    assert!(git_rendered.contains("git:abc1234"));
    assert!(git_rendered.contains("Git commit"));

    // Recent mentions: selecting a file records it, persists across restart, and renders `Recent ·`.
    let prefs_dir = tempfile::tempdir().unwrap();
    let mut s1 = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        ..Default::default()
    });
    s1.session.preferences = Some(Preferences::open(prefs_dir.path()).unwrap());
    s1.composer.editor.set("@".into());
    s1.refresh_mention(&mut tx);
    let Command::SearchMentions { id: rid1, .. } = rx.try_recv().unwrap() else {
        panic!("expected SearchMentions");
    };
    apply(
        &mut s1,
        Update::MentionMatches {
            id: rid1,
            query: "".into(),
            matches: vec![MentionMatch {
                display: "a b.txt".into(),
                kind: MentionKind::File,
                detail: dir.path().join("a b.txt").display().to_string(),
                score: 100,
                recent: false,
            }],
            total: 1,
        },
    );
    assert!(s1.select_mention(&mut tx));
    assert_eq!(s1.composer.recent_mentions.len(), 1);
    assert_eq!(s1.composer.recent_mentions[0].display, "a b.txt");

    let mut s2 = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        ..Default::default()
    });
    s2.session.preferences = Some(Preferences::open(prefs_dir.path()).unwrap());
    s2.load_history();
    assert_eq!(s2.composer.recent_mentions.len(), 1);
    assert_eq!(s2.composer.recent_mentions[0].display, "a b.txt");

    s2.composer.editor.set("@".into());
    s2.refresh_mention(&mut tx);
    let Command::SearchMentions {
        id: rid2,
        recent: sent_recent,
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!("expected SearchMentions with recent");
    };
    assert_eq!(sent_recent.len(), 1);
    assert_eq!(sent_recent[0].display, "a b.txt");
    apply(
        &mut s2,
        Update::MentionMatches {
            id: rid2,
            query: "".into(),
            matches: vec![MentionMatch {
                display: "a b.txt".into(),
                kind: MentionKind::File,
                detail: dir.path().join("a b.txt").display().to_string(),
                score: 500_000,
                recent: true,
            }],
            total: 1,
        },
    );
    out.clear();
    s2.render_frame(&mut out, 100, 26).unwrap();
    let recent_rendered = String::from_utf8_lossy(&out);
    assert!(
        recent_rendered.contains("Recent ·"),
        "expected Recent · marker in mention popup render: {recent_rendered}"
    );
}

#[test]
fn missing_at_mention_warns_and_submits_prompt_text() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("real.txt"), "hello").unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);

    // 1. Standalone unresolvable @[mention] logs a warning and still submits literal text.
    state
        .composer
        .editor
        .set("@[fdsjifdsoidsf] fdsijdsf".into());
    assert!(!state.submit(&mut tx));
    assert!(state.composer.editor.text.is_empty());
    let logs = state.logs();
    assert!(logs.contains("Warning:"));
    assert!(logs.contains("cannot attach"));
    assert!(logs.contains("@[fdsjifdsoidsf]"));
    assert!(!logs.contains("! cannot attach"));
    let Command::Start(req, attachments, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Command::Start");
    };
    assert_eq!(req.task, "@[fdsjifdsoidsf] fdsijdsf");
    assert!(attachments.is_empty());

    // 2. Mixed valid file + missing @[mention] attaches valid file, warns on missing, preserves text.
    state.turn.active = None;
    state.turn.pending = None;
    state.activity = Activity::Idle;
    state
        .composer
        .editor
        .set("Check @real.txt with @[fdsjifdsoidsf] and @@[real.txt]".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(req2, attachments2, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Command::Start");
    };
    assert_eq!(
        req2.task,
        "Check [Attached file: real.txt] with @[fdsjifdsoidsf] and @[real.txt]"
    );
    assert_eq!(attachments2.len(), 1);
    assert_eq!(
        attachments2[0].path().unwrap().file_name().unwrap(),
        "real.txt"
    );
    // History recall preserves `@@[real.txt]` escape while promoting bare `@real.txt` -> `@[real.txt]`.
    state.previous_input();
    assert_eq!(
        state.composer.editor.text,
        "Check @[real.txt] with @[fdsjifdsoidsf] and @@[real.txt]"
    );

    // 3. Invalid or unresolvable @git: mentions warn and keep literal prompt text too.
    state.turn.active = None;
    state.turn.pending = None;
    state.activity = Activity::Idle;
    state.composer.editor.set("@git:nonexistent hello".into());
    assert!(!state.submit(&mut tx));
    let git_logs = state.logs();
    assert!(
        git_logs.contains("not a git repository") || git_logs.contains("unknown git commit"),
        "unexpected git warning logs: {git_logs}"
    );
    assert!(git_logs.contains("keeping @git:nonexistent as prompt text"));
    let Command::Start(req_git, attachments_git, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Command::Start");
    };
    assert_eq!(req_git.task, "@git:nonexistent hello");
    assert!(attachments_git.is_empty());

    // 4. Steering an active turn also warns cleanly and keeps literal text.
    state.turn.active = Some("active-run".into());
    state.turn.pending = None;
    state.activity = Activity::Running;
    state
        .composer
        .editor
        .set("@missing_steer keep going".into());
    assert!(!state.submit(&mut tx));
    assert!(state.logs().contains("@missing_steer"));
    let Command::Steer {
        message,
        attachments: steer_attachments,
        ..
    } = rx.try_recv().unwrap()
    else {
        panic!("expected Command::Steer");
    };
    assert_eq!(message, "@missing_steer keep going");
    assert!(steer_attachments.is_empty());
}

#[test]
fn scrolled_viewport_anchors_when_new_content_and_stream_arrive_below() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}-initial"));
    }
    // Initial render: user is at the bottom (scroll == 0).
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    let bottom_start = state.frame.transcript_start;

    // User scrolls up 10 lines.
    state.scroll_transcript(true, 10, 80, 16);
    assert_eq!(state.scroll.offset, 10);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 10);
    assert_eq!(state.frame.effective_scroll, 10);
    let anchored_start = state.frame.transcript_start;
    assert_eq!(anchored_start, bottom_start.saturating_sub(10));

    // 1. New log entries arrive below while viewing upper transcript.
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-new-below"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // Viewport start must remain FIXED at the same position.
    assert_eq!(
        state.frame.transcript_start, anchored_start,
        "viewport start must stay fixed when new entries are added below"
    );
    // Scroll offset from bottom must have increased by the 5 new lines.
    assert_eq!(state.scroll.offset, 15);
    assert_eq!(state.frame.effective_scroll, 15);

    // 2. Stream chunks arrive below.
    state.turn.stream = "stream-chunk-line-1\nstream-chunk-line-2\nstream-chunk-line-3".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // Viewport start must still remain FIXED.
    assert_eq!(
        state.frame.transcript_start, anchored_start,
        "viewport start must stay fixed during streaming output below"
    );
    // 3 streamed prose lines + 1 leading blank separator line = 4 lines.
    assert_eq!(state.scroll.offset, 19);
    assert_eq!(state.frame.effective_scroll, 19);

    // 3. User jumps to bottom.
    state.scroll.offset = 0;
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);

    // 4. When at bottom (scroll == 0), new content continues to auto-scroll (live tail).
    let prev_bottom_start = state.frame.transcript_start;
    for i in 46..=48 {
        state.log(&format!("entry-{i:02}-live-tail"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(
        state.frame.transcript_start > prev_bottom_start,
        "viewport must advance to follow live bottom when scroll == 0"
    );
}

#[test]
fn scrolled_viewport_concurrent_scroll_and_stream_preserves_relative_offset() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("row-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    state.scroll_transcript(true, 10, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let start_before = state.frame.transcript_start;

    // 1. Without rendering in between, 5 new entries arrive AND user scrolls UP by 2 lines.
    for i in 41..=45 {
        state.log(&format!("live-row-{i:02}"));
    }
    state.scroll_transcript(true, 2, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // The user's intended 2-line upward scroll must be honored, NOT pushed down by the 5 new lines.
    assert_eq!(state.frame.transcript_start, start_before.saturating_sub(2));

    // 2. User scrolls UP by 3 lines FIRST, then 4 new stream lines arrive before render.
    let start_before_2 = state.frame.transcript_start;
    state.scroll_transcript(true, 3, 80, 16);
    state.turn.stream = "stream-s1\nstream-s2\nstream-s3\nstream-s4".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // Viewport moves up by exactly 3 lines; stream arriving after scroll does not push it down.
    assert_eq!(
        state.frame.transcript_start,
        start_before_2.saturating_sub(3)
    );

    // 3. New entries arrive BOTH before and after scroll_transcript in the same unrendered frame:
    // 3 entries arrive before, user scrolls DOWN 2 lines, then stream grows by 2 more lines.
    let start_before_3 = state.frame.transcript_start;
    for i in 46..=48 {
        state.log(&format!("live-row-{i:02}"));
    }
    state.scroll_transcript(false, 2, 80, 16);
    state.turn.stream = "stream-s1\nstream-s2\nstream-s3\nstream-s4\nstream-s5\nstream-s6".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // The user's intended 2-line downward scroll must be honored.
    assert_eq!(state.frame.transcript_start, start_before_3 + 2);
}

#[test]
fn scrolled_viewport_line_count_shrink_preserves_anchor() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("shrink-test-{i:02}"));
    }
    state.scroll_transcript(true, 15, 80, 16);
    state.turn.stream = "stream line 1\nstream line 2\nstream line 3\nstream line 4".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let anchored_start = state.frame.transcript_start;

    // Stream shrinks (e.g. streaming truncated or trimmed).
    state.turn.stream = "stream line 1".into();
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // The viewed content above must remain stable.
    assert_eq!(
        state.frame.transcript_start, anchored_start,
        "viewport start must stay fixed when tail stream shrinks"
    );
}

#[test]
fn scrolled_viewport_cleared_by_command_resets_live_tail() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=30 {
        state.log(&format!("clear-test-{i:02}"));
    }
    state.scroll_transcript(true, 8, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert!(state.scroll.offset > 0);

    // Execute actual /clear command through the reducer.
    let (mut tx, _rx) = std::sync::mpsc::sync_channel(4);
    state.composer.editor.set("/clear".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.scroll.anchor_width, 0);
    assert_eq!(state.scroll.anchor_total_lines, 0);
    assert!(!state.scroll.relative);

    // New lines after /clear must start from 0 and follow bottom cleanly.
    for i in 1..=5 {
        state.log(&format!("new-session-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    assert_eq!(state.frame.transcript_start, 0);
}

#[test]
fn scrolled_viewport_resizing_width_recalculates_cleanly() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    // 100-character lines wrap to 2 terminal lines at width 80, but only 1 line at width 120.
    for i in 1..=30 {
        state.log(&format!("resize-row-{i:02}-{}", "x".repeat(85)));
    }
    // At width 80, 30 items wrap into 60 lines.
    let lines_at_80 = state.transcript.lines(&state.turn.stream, 80).len();
    assert_eq!(lines_at_80, 60);

    state.scroll_transcript(true, 10, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.frame.size.0, 80);
    assert_eq!(state.scroll.offset, 10);

    // At width 120, the same 30 items fit into 30 lines (a 30-line delta difference).
    let lines_at_120 = state.transcript.lines(&state.turn.stream, 120).len();
    assert_eq!(lines_at_120, 30);

    // Terminal width changes to 120: width guard MUST skip delta adjustment so
    // wrapping differences (60 -> 30) do not corrupt state.scroll.offset.
    out.clear();
    state
        .render_frame(&mut out, 120, 16)
        .expect("render_frame at width 120");
    assert_eq!(state.frame.size.0, 120);
    // Scroll should remain clamped to valid range at width 120, not distorted by delta = -30.
    let viewport_120 = usize::from(
        state
            .frame
            .layout()
            .unwrap()
            .pane(crate::tui::layout::PaneId::Transcript)
            .unwrap()
            .h,
    );
    let max_scroll_120 = 30usize.saturating_sub(viewport_120);
    assert_eq!(state.scroll.offset, 10.min(max_scroll_120));

    // Scrolling immediately after resize at new width (120) applies cleanly.
    let prev_start = state.frame.transcript_start;
    state.scroll_transcript(true, 2, 120, 16);
    state
        .render_frame(&mut out, 120, 16)
        .expect("render_frame after scroll");
    assert_eq!(state.frame.transcript_start, prev_start.saturating_sub(2));
}

#[test]
fn scrolled_viewport_resize_then_scroll_and_log_before_render_preserves_anchor() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    // 30 items with length 85: at width 80 they wrap to 2 lines each (60 lines).
    // At width 120, each fits on 1 line (30 lines).
    for i in 1..=30 {
        state.log(&format!("resize-entry-{i:02}-{}", "x".repeat(85)));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at width 80");
    assert_eq!(state.scroll.anchor_width, 80);
    assert_eq!(state.scroll.anchor_total_lines, 60);

    // User scrolls up 10 lines at width 80.
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at width 80");
    assert_eq!(state.scroll.offset, 10);
    assert_eq!(state.scroll.anchor_width, 80);
    assert_eq!(state.scroll.anchor_total_lines, 60);

    // Terminal resizes to width 120. Before render_frame(120, ...),
    // user scrolls up 2 lines at width 120.
    state.scroll_transcript(true, 2, 120, 16);
    // Width guard must switch anchor width to 120 without corrupting scroll with the -30 wrapping delta.
    assert_eq!(state.scroll.anchor_width, 120);
    assert_eq!(state.scroll.anchor_total_lines, 30);
    assert_eq!(state.scroll.offset, 12);
    assert!(state.scroll.relative);

    // While still unrendered, 5 new log entries arrive at the bottom.
    for i in 31..=35 {
        state.log(&format!("new-log-below-{i:02}"));
    }
    // At width 120, 30 entries (30 lines) + 5 entries (5 lines) = 35 lines.
    let lines_at_120 = state.transcript.lines(&state.turn.stream, 120).len();
    assert_eq!(lines_at_120, 35);

    // Now render_frame is called at width 120.
    out.clear();
    state
        .render_frame(&mut out, 120, 16)
        .expect("render_frame at width 120");

    // The 5 new lines must adjust scroll by +5 (12 + 5 = 17).
    assert_eq!(state.scroll.offset, 17);
    assert_eq!(state.frame.effective_scroll, 17);
    assert_eq!(state.scroll.anchor_width, 120);
    assert_eq!(state.scroll.anchor_total_lines, 35);
    assert!(!state.scroll.relative);

    // Edge case: scroll at width 120, but width reverts back to 80 before render.
    state.scroll_transcript(true, 2, 120, 16);
    assert_eq!(state.scroll.anchor_width, 120);
    assert_eq!(state.scroll.anchor_total_lines, 35);
    let scroll_before_revert = state.scroll.offset;

    // Render at width 80: anchor width (120) != wrap width (80),
    // so wrapping difference must NOT be falsely added as a delta.
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at reverted width 80");
    assert_eq!(state.scroll.anchor_width, 80);
    // Lines at width 80: 30 * 2 (60) + 5 * 1 (5) = 65 lines.
    assert_eq!(state.scroll.anchor_total_lines, 65);
    // Scroll should only be clamped within valid range at width 80, not distorted by delta = +30.
    let viewport_80 = usize::from(
        state
            .frame
            .layout()
            .unwrap()
            .pane(crate::tui::layout::PaneId::Transcript)
            .unwrap()
            .h,
    );
    let max_scroll_80 = 65usize.saturating_sub(viewport_80);
    assert_eq!(state.scroll.offset, scroll_before_revert.min(max_scroll_80));
}

#[test]
fn scrolled_viewport_scroll_to_bottom_clears_scroll_relative() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=30 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    state.scroll_transcript(true, 5, 80, 16);
    assert!(state.scroll.relative);
    assert_eq!(state.scroll.offset, 5);

    // User scrolls down past bottom: scroll becomes 0 and scroll_relative must become false.
    state.scroll_transcript(false, 10, 80, 16);
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.scroll.relative);

    // New lines arriving must NOT increment scroll (live tail).
    for i in 31..=35 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(!state.scroll.relative);
}

#[test]
fn scroll_selection_isolates_from_live_output_and_preserves_snapshot() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    // Start selection on transcript
    let all_lines = state.frame.all_transcript.to_vec();
    state.frame.active_selection = Some(ActiveSelection {
        selection: crate::tui::selection::Selection::new(all_lines, 0, 30).unwrap(),
        target: SelectionTarget::Transcript,
        drag: None,
        scroll_offset: None,
    });
    state.scroll.offset = 5;
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame with selection");
    assert_eq!(state.scroll.offset, 5);

    // Scroll selection within frozen snapshot
    let scrolled = state.scroll_selection(true, 3, 10);
    assert!(scrolled);
    assert_eq!(state.scroll.offset, 8);
    assert!(state.scroll.relative);

    // Live entries arrive mid-selection
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-live"));
    }

    // Mid-selection render must remain isolated on frozen selection lines
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame mid-selection");
    assert_eq!(state.scroll.offset, 8);
    assert_eq!(state.frame.effective_scroll, 8);
    assert!(!state.scroll.relative);

    // Selection ends
    state.clear_selection();

    // Render next frame: full transcript is rendered with anchor delta (+5) preserving viewed line
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after selection ends");
    assert_eq!(state.scroll.offset, 13);
    assert_eq!(state.frame.effective_scroll, 13);
    assert!(!state.scroll.relative);
}

#[test]
fn scroll_selection_cleared_before_render_preserves_anchor_when_new_content_arrives() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let all_lines = state.frame.all_transcript.to_vec();
    state.frame.active_selection = Some(ActiveSelection {
        selection: crate::tui::selection::Selection::new(all_lines, 0, 30).unwrap(),
        target: SelectionTarget::Transcript,
        drag: None,
        scroll_offset: None,
    });
    state.scroll.offset = 5;
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame with selection");
    assert_eq!(state.scroll.offset, 5);
    assert_eq!(state.frame.effective_scroll, 5);

    // User scrolls selection in frozen snapshot
    let scrolled = state.scroll_selection(true, 3, 10);
    assert!(scrolled);
    assert_eq!(state.scroll.offset, 8);
    assert!(state.scroll.relative);

    // Selection is cleared immediately WITHOUT an intermediate render_frame
    state.clear_selection();

    // New entries arrive before next render
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-live"));
    }

    // Render frame: anchor delta (+5) must be applied because scroll_relative was true!
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after clear_selection without mid-render");
    assert_eq!(state.scroll.offset, 13);
    assert_eq!(state.frame.effective_scroll, 13);
    assert!(!state.scroll.relative);
}

#[test]
fn collapsed_height_drops_rc_snapshot_for_in_place_appends() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert!(!state.frame.all_transcript.is_empty());

    // Hiding Transcript via pane zoom collapses Transcript out of the solved layout.
    state.layout.zoomed_pane = Some(crate::tui::layout::PaneId::Inspector);
    state
        .render_frame(&mut out, 80, 16)
        .expect("collapsed render");
    // all_transcript must be cleared so Rc refcount drops for in-place appends.
    assert!(state.frame.all_transcript.is_empty());
}

#[test]
fn conversation_load_and_new_resets_scroll_and_anchor_regions() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.scroll_transcript(true, 10, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 10);
    assert_eq!(state.scroll.anchor_width, 80);
    assert!(state.scroll.anchor_total_lines > 0);

    // Resume / load conversation resets scroll and clear_painted_regions
    let job = serde_json::json!({
        "id": "agent-resumed-test",
        "state": "ready",
        "request": { "task": "hello" },
        "result": { "final_response": "world" }
    });
    state.load(*conversation(job));
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.scroll.relative);
    assert_eq!(state.scroll.anchor_width, 0);
    assert_eq!(state.scroll.anchor_total_lines, 0);
    assert!(state.frame.all_transcript.is_empty());

    // Now test /new command
    for i in 1..=40 {
        state.log(&format!("after-load-{i:02}"));
    }
    state.scroll_transcript(true, 5, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    assert_eq!(state.scroll.offset, 5);
    assert!(state.scroll.anchor_total_lines > 0);

    let (mut tx, _rx) = std::sync::mpsc::sync_channel(4);
    state.composer.editor.set("/new".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.scroll.relative);
    assert_eq!(state.scroll.anchor_width, 0);
    assert_eq!(state.scroll.anchor_total_lines, 0);
    assert!(state.frame.all_transcript.is_empty());
}

#[test]
fn scrolled_viewport_collapsed_height_preserves_scroll_position() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at normal height");
    assert_eq!(state.scroll.offset, 10);
    let anchored_start = state.frame.transcript_start;

    // Collapse Transcript out of the solved layout via pane zoom.
    state.layout.zoomed_pane = Some(crate::tui::layout::PaneId::Drawer);
    state
        .render_frame(&mut out, 80, 16)
        .expect("render collapsed");

    // Scroll position must be preserved, not wiped to 0
    assert_eq!(state.scroll.offset, 10);

    // New log entries arrive while transcript is hidden/collapsed
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-while-collapsed"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("render collapsed with new entries");
    assert_eq!(state.scroll.offset, 10);

    // Restoring Transcript preserves scroll anchor:
    // scroll offset increases by the 5 new lines, and transcript_start remains fixed.
    state.layout.zoomed_pane = None;
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after height restored");
    assert_eq!(state.scroll.offset, 15);
    assert_eq!(state.frame.effective_scroll, 15);
    assert_eq!(
        state.frame.transcript_start, anchored_start,
        "viewport start must stay fixed when logs arrive during collapsed height"
    );
}

#[test]
fn scrolled_viewport_selection_height_increase_syncs_scroll_and_anchor() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // 1. Partial clamp scenario:
    // User scrolls up 10 lines at height 16.
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at height 16");
    assert_eq!(state.scroll.offset, 10);
    assert_eq!(state.frame.effective_scroll, 10);

    // Start transcript selection
    let transcript16 = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: transcript16.y,
            modifiers: crossterm::event::KeyModifiers::empty(),
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());
    assert_eq!(
        state.frame.selection_target(),
        Some(SelectionTarget::Transcript)
    );

    // Viewport height increases partially (e.g. height 35, where transcript len is 32, max_scroll = 40 - 32 = 8).
    state
        .render_frame(&mut out, 80, 35)
        .expect("render_frame at taller height 35");
    let transcript35 = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    let expected_clamped_scroll = 40_usize.saturating_sub(usize::from(transcript35.h));
    assert!(expected_clamped_scroll < 10);
    assert_eq!(state.scroll.offset, expected_clamped_scroll);
    assert_eq!(state.frame.effective_scroll, expected_clamped_scroll);
    let anchored_start = state.frame.transcript_start;

    // User releases selection
    state.clear_selection();

    // 3 new logs arrive below while scrolled at partial clamp
    for i in 41..=43 {
        state.log(&format!("entry-{i:02}-new-below"));
    }

    // Render at height 35 without user scrolling:
    // Anchor delta (+3) must be added cleanly, and painted_transcript_start must remain fixed!
    state
        .render_frame(&mut out, 80, 35)
        .expect("render_frame after logs with cleared selection");
    assert_eq!(state.scroll.offset, expected_clamped_scroll + 3);
    assert_eq!(state.frame.effective_scroll, expected_clamped_scroll + 3);
    assert_eq!(
        state.frame.transcript_start, anchored_start,
        "viewport start must remain anchored when logs arrive after selection height clamp"
    );

    // 2. Full clamp to bottom scenario:
    // Start selection again and increase height to 46 (viewport >= total lines, max_scroll = 0).
    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: transcript35.y,
            modifiers: crossterm::event::KeyModifiers::empty(),
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());
    state
        .render_frame(&mut out, 80, 46)
        .expect("render_frame at height 46");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);

    // User releases selection and new logs arrive below
    state.clear_selection();
    for i in 44..=46 {
        state.log(&format!("entry-{i:02}-after-full-clamp"));
    }

    // Render back at height 16: must stay at bottom (scroll == 0), without jumping to old scroll!
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame at height 16 after full clamp");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.frame.effective_scroll, 0);
}

#[test]
fn submit_clears_active_selection() {
    let mut state = State::new(PromptOptions {
        account: "default".into(),
        ..Default::default()
    });
    let mut out = Vec::new();
    for i in 1..=20 {
        state.log(&format!("line-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let transcript = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();

    // 1. Test steer submission (state.turn.active.is_some()) while scrolled up with active selection
    state.scroll_transcript(true, 5, 80, 16);
    assert_eq!(state.scroll.offset, 5);
    assert!(state.scroll.relative);

    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: transcript.y,
            modifiers: crossterm::event::KeyModifiers::empty(),
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());

    state.turn.active = Some("active-run".into());
    let (mut tx, _rx) = std::sync::mpsc::sync_channel(4);
    state.composer.editor.set("hello steer".into());
    state.submit(&mut tx);
    assert!(
        !state.frame.has_selection(),
        "selection must be cleared on steer submit"
    );
    assert_eq!(
        state.scroll.offset, 0,
        "scroll must be reset to 0 on steer submit"
    );
    assert!(
        !state.scroll.relative,
        "scroll_relative must be false on steer submit"
    );

    // 2. Test initial/idle submission (state.turn.active.is_none()) while scrolled up with active selection
    state.turn.pending = None;
    state.turn.active = None;
    state.scroll_transcript(true, 4, 80, 16);
    assert_eq!(state.scroll.offset, 4);
    assert!(state.scroll.relative);

    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: 0,
            row: transcript.y,
            modifiers: crossterm::event::KeyModifiers::empty(),
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());

    state.composer.editor.set("hello initial".into());
    state.submit(&mut tx);
    assert!(
        !state.frame.has_selection(),
        "selection must be cleared on initial submit"
    );
    assert_eq!(
        state.scroll.offset, 0,
        "scroll must be reset to 0 on initial submit"
    );
    assert!(
        !state.scroll.relative,
        "scroll_relative must be false on initial submit"
    );
}

#[test]
fn clear_painted_regions_preserves_scroll_anchor_for_same_width_rerender() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.scroll_transcript(true, 10, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let anchored_start = state.frame.transcript_start;
    assert_eq!(state.scroll.offset, 10);

    // Simulates external caller (e.g. input_loop redraw/resize) clearing painted regions
    // without resetting scroll.
    state.clear_painted_regions();
    assert_eq!(state.scroll.offset, 10);
    assert!(state.scroll.relative);
    assert_eq!(state.scroll.anchor_width, 80);
    assert_eq!(state.scroll.anchor_total_lines, 40);

    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-new"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after clear_painted_regions");
    assert_eq!(state.scroll.offset, 15);
    assert_eq!(state.frame.effective_scroll, 15);
    assert_eq!(state.frame.transcript_start, anchored_start);
}

#[test]
fn transient_stream_shrink_to_zero_scroll_preserves_anchor_when_response_commits() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=36 {
        state.log(&format!("entry-{i:02}"));
    }
    state.turn.active = Some("run-transient".into());
    state.turn.stream = "stream-1\nstream-2\nstream-3\nstream-4".into();
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");

    // User scrolls up 3 lines (< 5 rendered stream lines: leading blank + 4 lines).
    state.scroll_transcript(true, 3, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");
    let anchored_start = state.frame.transcript_start;
    assert_eq!(state.scroll.offset, 3);

    // Stream is transiently cleared while the run is still active.
    state.turn.stream.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("transient render");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.scroll.anchor_deficit, Some(2));

    // Final response commits 6 lines as the run finishes: anchor restores to the exact pre-shrink viewport.
    state.turn.active = None;
    for i in 1..=6 {
        state.log(&format!("final-response-{i:02}"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("post-commit render");
    assert_eq!(state.scroll.offset, 4);
    assert_eq!(state.frame.effective_scroll, 4);
    assert_eq!(state.scroll.anchor_deficit, None);
    assert_eq!(state.frame.transcript_start, anchored_start);
}

#[test]
fn scroll_transcript_during_active_transcript_selection_scrolls_frozen_snapshot() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let all_lines = state.frame.all_transcript.to_vec();
    state.frame.active_selection = Some(ActiveSelection {
        selection: crate::tui::selection::Selection::new(all_lines, 0, 30).unwrap(),
        target: SelectionTarget::Transcript,
        drag: None,
        scroll_offset: None,
    });
    state.scroll.offset = 5;
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame with selection");

    // Live output arrives while selection is active.
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-live"));
    }

    // Mouse wheel / keyboard scroll must operate on the frozen selection snapshot
    // without mutating the live scroll anchor.
    state.scroll_transcript(true, 3, 80, 16);
    assert_eq!(state.scroll.offset, 8);
    assert!(state.scroll.relative);
    assert_eq!(state.scroll.anchor_total_lines, 40);

    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame mid-selection");
    assert_eq!(state.scroll.offset, 8);
    assert_eq!(state.frame.effective_scroll, 8);

    state.clear_selection();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame after selection");
    assert_eq!(state.scroll.offset, 13);
    assert_eq!(state.frame.effective_scroll, 13);
}

#[test]
fn collapsed_height_clears_scroll_bottom_button() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.scroll_transcript(true, 10, 80, 16);
    state.render_frame(&mut out, 80, 16).expect("render_frame");
    let btn = state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .expect("scroll bottom button hitbox");
    let (btn_row, btn_start) = (btn.y, btn.x);

    // Collapse Transcript out of the solved layout while keeping Hint visible.
    state.layout.zoomed_pane = Some(crate::tui::layout::PaneId::Inspector);
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("collapsed render_frame");
    let hint = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap();
    assert!(hint.h > 0);
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .is_none());
    assert!(!state
        .frame
        .renderer
        .grid_row_text(hint.y)
        .contains("Jump to bottom"));

    state.transcript_mouse(
        crossterm::event::MouseEvent {
            kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
            column: btn_start,
            row: btn_row,
            modifiers: crossterm::event::KeyModifiers::empty(),
        },
        &mut NoopSink,
    );
    assert_eq!(state.scroll.offset, 10);
}

#[test]
fn scroll_bottom_badge_tracks_streaming_new_output_and_resets_at_bottom() {
    use crate::tui::canvas::{PackedColor, StyleBits};
    use unicode_width::UnicodeWidthStr;

    let assert_badge_style = |state: &State, expected_label: &str| {
        let hint = state
            .frame
            .layout()
            .unwrap()
            .pane(crate::tui::layout::PaneId::Hint)
            .unwrap();
        let row_text = state.frame.renderer.grid_row_text(hint.y);
        assert_eq!(
            row_text.matches(expected_label).count(),
            1,
            "expected badge {expected_label:?} once on hint row, got: {row_text:?}"
        );
        let byte_idx = row_text.find(expected_label).unwrap();
        let start_col = row_text[..byte_idx].width() as u16;
        let label_cols = expected_label.width() as u16;
        let accent_fg = PackedColor::from_color(state.theme.accent);
        let bg_fill = PackedColor::from_color(state.theme.background);
        let highlight_bg = PackedColor::from_color(state.theme.highlight);
        for x in 0..hint.w {
            let cell = state.frame.renderer.grid().get(x, hint.y).unwrap();
            assert_ne!(
                cell.bg, highlight_bg,
                "badge must not use highlight bg fill"
            );
        }
        for x in start_col..(start_col + label_cols) {
            let cell = state.frame.renderer.grid().get(x, hint.y).unwrap();
            assert_eq!(cell.fg, accent_fg, "badge col {x} fg mismatch");
            assert_eq!(cell.bg, bg_fill, "badge col {x} bg mismatch");
            assert!(
                cell.attrs.contains(StyleBits::BOLD),
                "badge col {x} must be bold"
            );
        }
    };

    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state.render_frame(&mut out, 80, 16).expect("render_frame");

    // Scrolled up with no new output -> Idle calm accent label without highlight pill or duplicate paint.
    state.scroll_transcript(true, 10, 80, 16);
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame idle badge");
    assert!(!state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Idle);
    assert_badge_style(&state, "[ ↓ Jump to bottom ]");

    // Streaming chunk arrives on new lines while active -> Streaming uses same fg/bg as Jump to bottom + spinner.
    apply(
        &mut state,
        Update::Started {
            id: "run-stream".into(),
            conversation_id: "run-stream".into(),
        },
    );
    state.turn.started = Instant::now();
    apply(
        &mut state,
        ev_text_delta(1, "run-stream", "live-1\nlive-2\n"),
    );
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame streaming badge");
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);
    let hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let streaming_row = state.frame.renderer.grid_row_text(hint_y);
    let initial_spinner = SPINNER_FRAMES
        .iter()
        .copied()
        .find(|s| streaming_row.contains(&format!("[ {s} ↓ New output ]")))
        .expect("streaming badge must render with Jump to bottom colors and braille spinner");
    assert_badge_style(&state, &format!("[ {initial_spinner} ↓ New output ]"));
    assert!(
        !streaming_row.contains("[ ↓ New output ]"),
        "streaming badge must be visually distinct from finished NewOutput badge"
    );
    // Advancing elapsed time rotates the spinner glyph while keeping layout and colors stable.
    state.turn.started = Instant::now() - Duration::from_millis(360);
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame streaming badge next spinner frame");
    let next_streaming_row = state.frame.renderer.grid_row_text(hint_y);
    let next_spinner = SPINNER_FRAMES
        .iter()
        .copied()
        .find(|s| next_streaming_row.contains(&format!("[ {s} ↓ New output ]")))
        .expect("rotated streaming badge must render braille spinner with Jump to bottom colors");
    assert_ne!(next_spinner, initial_spinner);
    assert_badge_style(&state, &format!("[ {next_spinner} ↓ New output ]"));

    // Run finishes while still scrolled up -> transitions to NewOutput without spinner, keeping Jump to bottom colors.
    apply(
        &mut state,
        Update::Finished(TurnFinished {
            id: "run-stream".into(),
            state: "completed".into(),
            final_response: "live-1\nlive-2\n".into(),
            ..Default::default()
        }),
    );
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame finished badge");
    assert!(state.turn.active.is_none());
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::NewOutput);
    assert_badge_style(&state, "[ ↓ New output ]");

    // Partial scroll down keeps unread highlight until bottom is reached.
    state.scroll_transcript(false, 2, 80, 16);
    assert!(state.scroll.offset > 0);
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::NewOutput);

    // Scrolling all the way to bottom clears unread state.
    state.scroll_transcript(false, 200, 80, 16);
    assert_eq!(state.scroll.offset, 0);
    assert!(!state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Idle);

    // Same-line stream growth (no new line wrap yet) still triggers Streaming highlight.
    state.scroll_transcript(true, 8, 80, 16);
    apply(
        &mut state,
        Update::Started {
            id: "run-same-line".into(),
            conversation_id: "run-same-line".into(),
        },
    );
    apply(&mut state, ev_text_delta(1, "run-same-line", "word-1"));
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame first word");
    assert!(state.scroll.has_unread_below);
    // Reset to bottom and scroll up again to establish a clean baseline with the active stream.
    state.reset_scroll();
    assert!(!state.scroll.has_unread_below);
    state.scroll_transcript(true, 8, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame clean baseline with stream");
    assert!(!state.scroll.has_unread_below);
    // Append on the exact same line (line count unchanged, visible stream length increases).
    apply(&mut state, ev_text_delta(2, "run-same-line", " word-2"));
    state
        .render_frame(&mut out, 80, 16)
        .expect("render_frame same line append");
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);

    // Enlarging viewport enough to reveal the entire transcript clears unread state automatically.
    let total = state.transcript.lines(&state.turn.stream, 80).len();
    state
        .render_frame(&mut out, 80, (total + 10) as u16)
        .expect("render_frame tall viewport");
    assert_eq!(state.frame.effective_scroll, 0);
    assert!(!state.scroll.has_unread_below);
    assert!(state
        .frame
        .hit_map()
        .rect_for_action(crate::tui::hit_map::HitAction::ScrollToBottom)
        .is_none());
}

#[test]
fn scroll_bottom_badge_handles_resize_hidden_tool_calls_and_equal_line_commits() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=35 {
        state.log(&format!("long-wrap-row-{i:02}-{}", "x".repeat(55)));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");
    assert!(!state.scroll.has_unread_below);

    // 1. Width shrink (80 -> 40) + clear_painted_regions() (like Input::Resize) increases wrapped
    // lines from 35 to 70, but must NOT falsely mark unread output when nothing new arrived.
    state.clear_painted_regions();
    state
        .render_frame(&mut out, 40, 16)
        .expect("resized narrow render");
    assert!(!state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Idle);

    // 2. Hidden tool_calls envelope streaming without visible prose must NOT trigger unread badge.
    apply(
        &mut state,
        Update::Started {
            id: "run-tool".into(),
            conversation_id: "run-tool".into(),
        },
    );
    apply(
        &mut state,
        ev_text_delta(
            1,
            "run-tool",
            "```json\n{\"tool_calls\":[{\"tool\":\"read\"",
        ),
    );
    state
        .render_frame(&mut out, 40, 16)
        .expect("hidden tool stream render");
    assert!(!state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Idle);

    // 3. When tool_started logs visible transcript entry, unread highlight activates and
    // survives a subsequent Input::Resize / clear_painted_regions() back to width 80.
    apply(
        &mut state,
        ev_tool_started(2, "run-tool", 1, 0, "read", json!({"path": "src/main.rs"})),
    );
    state
        .render_frame(&mut out, 40, 16)
        .expect("tool started render");
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);
    state.clear_painted_regions();
    assert!(state.scroll.has_unread_below);
    state
        .render_frame(&mut out, 80, 16)
        .expect("resized wide preserves unread");
    assert!(state.scroll.has_unread_below);

    // 4. Stream->commit replacement where total line count stays equal still marks unread via revision.
    state.reset_scroll();
    state.turn.stream = "draft-1".into();
    state
        .render_frame(&mut out, 80, 16)
        .expect("stream draft render");
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled with draft");
    assert!(!state.scroll.has_unread_below);
    let lines_before = state.scroll.anchor_total_lines;
    // Replace 2-line stream (leading blank + `draft-1`) with 2-line committed markdown (`\ncommitted`).
    apply(&mut state, ev_assistant_msg(3, "run-tool", "committed"));
    let lines_after = state.transcript_lines(80).len();
    assert_eq!(lines_after, lines_before);
    state
        .render_frame(&mut out, 80, 16)
        .expect("equal-line commit render");
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);

    // 5. Same-frame width resize + committed log also marks unread even though width changed.
    state.reset_scroll();
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("clean scrolled baseline");
    assert!(!state.scroll.has_unread_below);
    state.clear_painted_regions();
    state.log("committed-on-resize-frame");
    state
        .render_frame(&mut out, 60, 16)
        .expect("resize with new log");
    assert!(state.scroll.has_unread_below);

    // 6. Narrow terminal (< 22 cols) uses compact streaming spinner `[ ⠋ ↓ New ]` and finished `[ ↓ New ]`.
    out.clear();
    state
        .render_frame(&mut out, 20, 16)
        .expect("narrow highlighted streaming");
    let narrow_hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let narrow_streaming = state.frame.renderer.grid_row_text(narrow_hint_y);
    assert!(
        SPINNER_FRAMES
            .iter()
            .any(|s| narrow_streaming.contains(&format!("[ {s} ↓ New ]"))),
        "narrow streaming badge must include spinner: {narrow_streaming}"
    );
    state.turn.active = None;
    out.clear();
    state
        .render_frame(&mut out, 20, 16)
        .expect("narrow highlighted finished");
    assert!(state
        .frame
        .renderer
        .grid_row_text(narrow_hint_y)
        .contains("[ ↓ New ]"));
}

#[test]
fn mouse_drag_autoscroll_from_bottom_preserves_scroll_anchor_and_unread_badge() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");
    assert_eq!(state.scroll.offset, 0);
    assert_eq!(state.scroll.anchor_width, 80);
    assert_eq!(state.scroll.anchor_total_lines, 40);

    let transcript = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Transcript)
        .unwrap();
    let viewport = usize::from(transcript.h);
    // Click transcript while at bottom (`scroll == 0`) — anchor baseline must stay intact.
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: transcript.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(state.frame.has_selection());
    assert_eq!(state.scroll.anchor_width, 80);
    assert_eq!(state.scroll.anchor_total_lines, 40);

    // Dragging scrolls up through the frozen selection snapshot.
    assert!(state.scroll_selection(true, 4, viewport));
    assert_eq!(state.scroll.offset, 4);
    assert!(state.scroll.relative);

    // New output arrives while dragging, then user releases the selection.
    for i in 41..=45 {
        state.log(&format!("entry-{i:02}-live"));
    }
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 2,
            row: transcript.y,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(!state.frame.has_selection());

    // Rendering must apply the +5 delta to the dragged scroll offset and mark unread output.
    state
        .render_frame(&mut out, 80, 16)
        .expect("post-drag render");
    assert_eq!(state.scroll.offset, 9);
    assert_eq!(state.frame.effective_scroll, 9);
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::NewOutput);
}

#[test]
fn scroll_badge_keeps_jump_to_bottom_colors_across_themes() {
    use crate::tui::canvas::{PackedColor, StyleBits};
    use unicode_width::UnicodeWidthStr;

    let mut state = State::new(PromptOptions::default());
    state.theme = theme::find("catppuccin-latte").expect("catppuccin-latte theme");
    let mut out = Vec::new();
    for i in 1..=40 {
        state.log(&format!("entry-{i:02}"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");
    state.scroll_transcript(true, 10, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");

    let bg_fill = PackedColor::from_color(state.theme.background);
    let accent_fg = PackedColor::from_color(state.theme.accent);
    let highlight_bg = PackedColor::from_color(state.theme.highlight);

    let assert_latte_badge = |state: &State, expected_label: &str| {
        let hint = state
            .frame
            .layout()
            .unwrap()
            .pane(crate::tui::layout::PaneId::Hint)
            .unwrap();
        let row_text = state.frame.renderer.grid_row_text(hint.y);
        let byte_idx = row_text
            .find(expected_label)
            .unwrap_or_else(|| panic!("expected {expected_label:?} in {row_text:?}"));
        let start_col = row_text[..byte_idx].width() as u16;
        let label_cols = expected_label.width() as u16;
        for x in 0..hint.w {
            assert_ne!(
                state.frame.renderer.grid().get(x, hint.y).unwrap().bg,
                highlight_bg
            );
        }
        for x in start_col..(start_col + label_cols) {
            let cell = state.frame.renderer.grid().get(x, hint.y).unwrap();
            assert_eq!(cell.fg, accent_fg);
            assert_eq!(cell.bg, bg_fill);
            assert!(cell.attrs.contains(StyleBits::BOLD));
        }
    };

    state.log("new-output-below");
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("latte new output badge");
    assert_latte_badge(&state, "[ ↓ New output ]");

    apply(
        &mut state,
        Update::Started {
            id: "run-latte".into(),
            conversation_id: "run-latte".into(),
        },
    );
    out.clear();
    state
        .render_frame(&mut out, 80, 16)
        .expect("latte streaming badge");
    let hint_y = state
        .frame
        .layout()
        .unwrap()
        .pane(crate::tui::layout::PaneId::Hint)
        .unwrap()
        .y;
    let streaming_row = state.frame.renderer.grid_row_text(hint_y);
    let spinner = SPINNER_FRAMES
        .iter()
        .copied()
        .find(|s| streaming_row.contains(&format!("[ {s} ↓ New output ]")))
        .expect("Streaming badge must render spinner on light themes");
    assert_latte_badge(&state, &format!("[ {spinner} ↓ New output ]"));
}

#[test]
fn scroll_anchor_preserves_viewport_across_transcript_front_eviction() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    // Fill near the 128 KiB transcript cap (each entry ~1024 bytes; 126 entries ≈ 129 KiB -> stay just under cap).
    let filler = "x".repeat(960);
    for i in 1..=120 {
        state.log(&format!("entry-{i:04}-{filler}"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");
    assert_eq!(state.scroll.anchor_evicted_lines, 0);

    // Scroll up while an active run is underway and snapshot the visible transcript lines.
    apply(
        &mut state,
        Update::Started {
            id: "run-evict".into(),
            conversation_id: "run-evict".into(),
        },
    );
    state.scroll_transcript(true, 30, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("scrolled render");
    let scroll_before = state.scroll.offset;
    assert_eq!(scroll_before, 30);
    let visible_slice = |s: &State| {
        let h = usize::from(
            s.frame
                .layout()
                .unwrap()
                .pane(crate::tui::layout::PaneId::Transcript)
                .unwrap()
                .h,
        );
        let start = s.frame.transcript_start;
        let end = (start + h).min(s.frame.all_transcript.len());
        s.frame.all_transcript.slice(start, end)
    };
    let visible_before = visible_slice(&state);
    assert!(!visible_before.is_empty());

    // Push a coalesced burst of new entries (without intermediate renders) to exceed 128 KiB
    // and trigger front eviction before the next frame renders.
    let mut added_lines = 0usize;
    for i in 121..=135 {
        let text = format!("live-entry-{i:04}-{filler}");
        added_lines += Entry::Notice(text.clone()).render(79).len();
        state.log(&text);
    }

    // Rendering after front eviction must keep the exact same visible lines and never produce a deficit.
    state
        .render_frame(&mut out, 80, 16)
        .expect("post-eviction render");
    assert!(
        state.scroll.anchor_evicted_lines > 0,
        "test must exercise front eviction past 128 KiB"
    );
    assert_eq!(visible_slice(&state), visible_before);
    assert_eq!(state.scroll.offset, scroll_before + added_lines);
    assert_eq!(state.scroll.anchor_deficit, None);
    assert!(state.scroll.has_unread_below);
    assert_eq!(state.scroll_bottom_badge(), ScrollBottomBadge::Streaming);

    // Subsequent pushes after eviction must continue anchoring smoothly from the same visible content.
    let extra_text = "post-eviction-tail-line";
    let extra_added = Entry::Notice(extra_text.into()).render(79).len();
    state.log(extra_text);
    state
        .render_frame(&mut out, 80, 16)
        .expect("second render after eviction");
    assert_eq!(visible_slice(&state), visible_before);
    assert_eq!(
        state.scroll.offset,
        scroll_before + added_lines + extra_added
    );
    assert_eq!(state.scroll.anchor_deficit, None);
}

#[test]
fn scroll_anchor_clamps_cleanly_when_anchored_lines_are_evicted() {
    let mut state = State::new(PromptOptions::default());
    let mut out = Vec::new();
    let filler = "y".repeat(960);
    for i in 1..=120 {
        state.log(&format!("oldest-{i:04}-{filler}"));
    }
    state
        .render_frame(&mut out, 80, 16)
        .expect("initial render");
    // Scroll all the way to the oldest entry at the very top.
    state.scroll_transcript(true, 100_000, 80, 16);
    state
        .render_frame(&mut out, 80, 16)
        .expect("top-anchored render");
    assert_eq!(state.frame.transcript_start, 0);

    // Trigger front eviction so the currently viewed top entries are dropped.
    for i in 121..=135 {
        state.log(&format!("newer-{i:04}-{filler}"));
    }
    assert!(
        state
            .transcript
            .lines(&state.turn.stream, 80)
            .evicted_lines()
            > 0
    );
    state
        .render_frame(&mut out, 80, 16)
        .expect("render after top evicted");
    // Viewport must clamp cleanly to the new top of the surviving transcript without jumping to bottom.
    assert_eq!(state.frame.transcript_start, 0);
    assert!(state.scroll.offset > 0);
    assert_eq!(state.scroll.anchor_deficit, None);
    assert!(state.scroll.has_unread_below);
    let visible_slice = |s: &State| {
        let h = usize::from(
            s.frame
                .layout()
                .unwrap()
                .pane(crate::tui::layout::PaneId::Transcript)
                .unwrap()
                .h,
        );
        let start = s.frame.transcript_start;
        let end = (start + h).min(s.frame.all_transcript.len());
        s.frame.all_transcript.slice(start, end)
    };
    let surviving_top = visible_slice(&state);

    // Further bottom appends keep the viewport pinned on the surviving top lines.
    state.log("another-bottom-entry");
    state
        .render_frame(&mut out, 80, 16)
        .expect("render after bottom append");
    assert_eq!(visible_slice(&state), surviving_top);
    assert_eq!(state.frame.transcript_start, 0);
}

#[test]
fn question_mark_toggles_shortcuts_panel_supports_wide_narrow_layout_scroll_and_mid_draft_typing() {
    let press = |code, modifiers| {
        event::Event::Key(event::KeyEvent::new_with_kind(
            code,
            modifiers,
            event::KeyEventKind::Press,
        ))
    };
    let mut state = State::new(PromptOptions::default());
    let (mut tx, _) = mpsc::sync_channel(4);

    // 1. Typing `?` inside non-empty draft inserts `?` normally without opening overlay.
    state.composer.editor.set("what".into());
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('?'), KeyModifiers::SHIFT),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_shortcuts_open());
    assert_eq!(state.composer.editor.text, "what?");

    // 2. Pressing `?` on empty composer opens the shortcuts panel (works with Shift modifier too).
    state.composer.editor.set(String::new());
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('?'), KeyModifiers::SHIFT),
        &mut tx,
    )
    .unwrap();
    assert!(state.is_shortcuts_open());
    assert!(state.composer.editor.text.is_empty());

    // 3. Wide terminal renders 2-column grid with vertical divider `│`, all sections,
    //    and the animated Volvox logo + version/commit/status block.
    assert!(state.needs_animation());
    assert_ne!(
        crate::tui::logo::render_animated_logo(0),
        crate::tui::logo::render_animated_logo(600)
    );
    for &behavior in &crate::tui::logo::ALL_BEHAVIORS {
        assert_eq!(
            crate::tui::logo::render_behavior_logo(behavior, 1200).len(),
            5
        );
    }
    let pin = crate::domain::digest(b"abc");
    state.daemon.remote_tls_pin = Some(pin);
    state.daemon.remote_tls_endpoint = Some("https://hub.example:8787".into());
    state.daemon.status = Some(pb::HostStatus {
        runtime: Some(pb::RuntimeStatus {
            uptime_ms: 3_723_000,
            connected_clients: 3,
            ..Default::default()
        }),
        provider_connection: Some(pb::ProviderConnection {
            transport: "grpc".into(),
            endpoint: "https://hub.example:8787".into(),
            connected: true,
            connected_clients: Some(2),
            ..Default::default()
        }),
        ..Default::default()
    });
    state.daemon.last_status_at = Some(Instant::now());
    assert!(state
        .daemon_details()
        .contains("Connected hosts: 2 (includes this host)"));
    let mut out = Vec::new();
    state
        .render_frame(&mut out, 120, 30)
        .expect("wide shortcuts frame");
    let wide = String::from_utf8_lossy(&out);
    assert!(wide.contains("Shortcuts"));
    assert!(wide.contains("Composer & Editing"));
    assert!(wide.contains("Mentions & Completion"));
    assert!(wide.contains("Modes & Session"));
    assert!(wide.contains("Scroll & Tool Inspector"));
    assert!(wide.contains("Quick Commands"));
    assert!(wide.contains("Esc / ? close"));
    assert!(wide.contains('│'));
    assert!(wide.contains(&format!(
        "volvoxcode {}",
        crate::build_info::display_version()
    )));
    assert!(wide.contains("1h 02m 03s"));
    assert!(wide.contains("responding"));
    assert!(wide.contains("3 TUIs"));
    assert!(wide.contains("remote hub.example:8787"));
    assert!(wide.contains("🦍🐆🦇🐪"));
    assert!(wide.contains("connected"));
    assert!(wide.contains("2 hosts"));

    // 4. Plain keys inside overlay do not leak into the composer.
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('a'), KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(state.composer.editor.text.is_empty());
    assert!(state.is_shortcuts_open());

    // 5. Short/narrow terminal renders 1-column scrollable overlay and responds to key + wheel scroll.
    out.clear();
    state
        .render_frame(&mut out, 76, 14)
        .expect("narrow shortcuts frame");
    let narrow = String::from_utf8_lossy(&out);
    assert!(narrow.contains("↑↓ scroll"));
    assert!(!narrow.contains('│'));

    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Down, KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.shortcuts_scroll(), 1);
    state.scroll_wheel_at(false, 10, 5, 76, 14);
    assert_eq!(state.shortcuts_scroll(), 4);
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::End, KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(state.shortcuts_scroll() > 4);
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Home, KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert_eq!(state.shortcuts_scroll(), 0);

    // 6. Mouse clicks while shortcuts overlay is open select inside the overlay (not transcript underneath).
    state.transcript_mouse(
        event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        },
        &mut NoopSink,
    );
    assert!(matches!(
        state.frame.selection_target(),
        Some(SelectionTarget::Overlay(_))
    ));
    state.clear_selection();

    // 7. `?`, `Esc`, and `q` all close the panel cleanly and reset scroll.
    state.set_shortcuts_scroll(3);
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('?'), KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_shortcuts_open());
    assert_eq!(state.shortcuts_scroll(), 0);

    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('?'), KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(state.is_shortcuts_open());
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Esc, KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_shortcuts_open());

    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('?'), KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    crate::tui::input_loop::handle_input(
        &mut state,
        press(KeyCode::Char('q'), KeyModifiers::NONE),
        &mut tx,
    )
    .unwrap();
    assert!(!state.is_shortcuts_open());

    // 8. `/help` stays synchronized with the shared shortcut list (includes `?`).
    state.composer.editor.set("/help".into());
    state.submit(&mut tx);
    assert!(state.logs().contains("Toggle shortcuts panel"));
}

#[test]
fn hash_popup_select_and_two_step_delete_with_cache_invalidation() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let home = dir.path().join("home");
    let snip_dir = workspace.join(".volvoxcode/snippets");
    std::fs::create_dir_all(&snip_dir).unwrap();
    std::fs::write(
        snip_dir.join("review.md"),
        "---\nname: review\nsummary: Code review checklist\n---\nCheck edge cases.\n",
    )
    .unwrap();

    let prev_home = std::env::var_os("VOLVOXCODE_HOME");
    std::env::set_var("VOLVOXCODE_HOME", home.join(".volvoxcode"));

    let opts = PromptOptions {
        workspace: workspace.clone(),
        ..Default::default()
    };
    let mut state = State::new(opts);
    state.composer.editor.set("#rev".into());
    state.refresh_hash_popup();
    assert!(state.hash_popup_active());
    assert_eq!(state.composer.hash.catalog.as_ref().unwrap().generation, 1);

    assert!(state.select_hash_entry());
    assert_eq!(state.composer.editor.text, "#[review] ");
    assert!(!state.hash_popup_active());

    state.composer.editor.set("#rev".into());
    state.refresh_hash_popup();
    assert!(state.hash_popup_active());

    state.delete_selected_hash_entry();
    assert_eq!(
        state
            .composer
            .hash
            .pending_delete
            .as_ref()
            .map(|(_, n)| n.as_str()),
        Some("review")
    );
    assert!(snip_dir.join("review.md").exists());

    state.delete_selected_hash_entry();
    assert!(!snip_dir.join("review.md").exists());
    assert!(state.composer.hash.pending_delete.is_none());
    assert_eq!(state.composer.hash.catalog.as_ref().unwrap().generation, 2);

    match prev_home {
        Some(v) => std::env::set_var("VOLVOXCODE_HOME", v),
        None => std::env::remove_var("VOLVOXCODE_HOME"),
    }
}

#[test]
fn submit_expands_snippets_in_transcript_while_keeping_history_and_skills_compact() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let snip_dir = workspace.join(".volvoxcode/snippets");
    let skill_dir = workspace.join(".volvoxcode/skills/sec_disp_test");
    std::fs::create_dir_all(&snip_dir).unwrap();
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        snip_dir.join("review_disp_test.md"),
        "---\nname: review_disp_test\nsummary: Review checklist\n---\nCheck edge cases and tests.\n",
    )
    .unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: sec_disp_test\nsummary: Security guide\n---\nFull skill instructions.\n",
    )
    .unwrap();
    let mut state = State::new(PromptOptions {
        workspace,
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);

    state
        .composer
        .editor
        .set("#[review_disp_test] #[sec_disp_test] ".into());
    assert!(state.composer.editor.paste("#[review_disp_test] literal"));
    assert!(!state.submit(&mut tx));

    let logs = state.logs();
    assert!(
        logs.contains("Check edge cases and tests. #[sec_disp_test] #[review_disp_test] literal")
    );
    assert!(!logs.contains("Full skill instructions."));
    assert!(!logs.contains("[AVAILABLE_SKILLS]"));

    let history_entry = state.composer.history.last().unwrap();
    assert_eq!(
        history_entry.text,
        "#[review_disp_test] #[sec_disp_test] #[review_disp_test] literal"
    );

    let Command::Start(req, _, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Command::Start");
    };
    assert!(req.task.contains("Check edge cases and tests."));
    assert!(req.task.contains("[SKILL name=\"sec_disp_test\""));
    assert!(req.task.contains("Full skill instructions."));
    assert!(req.task.contains("[AVAILABLE_SKILLS]"));
}

#[test]
fn hash_catalog_auto_refreshes_across_tui_instances() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let snip_name = "cross_tui_auto_refresh_test";

    crate::tui::skills::save_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        snip_name,
        &[],
        "Initial body",
    )
    .unwrap();

    let mut tui_a = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });
    let mut tui_b = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });

    tui_a.composer.editor.set(format!("#{snip_name}"));
    tui_a.refresh_hash_popup();
    tui_b.composer.editor.set(format!("#{snip_name}"));
    tui_b.refresh_hash_popup();
    assert_eq!(
        tui_b
            .composer
            .hash
            .catalog
            .as_ref()
            .unwrap()
            .find(snip_name)
            .unwrap()
            .body,
        "Initial body"
    );
    let gen_before = tui_b.composer.hash.catalog.as_ref().unwrap().generation;

    // Atomic replacement with the exact same byte length must still invalidate tui_b's cache.
    crate::tui::skills::save_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        snip_name,
        &[],
        "Updated body",
    )
    .unwrap();
    tui_a.reload_hash_catalog();

    tui_b.refresh_hash_popup();
    let cat_b = tui_b.composer.hash.catalog.as_ref().unwrap();
    assert!(cat_b.generation > gen_before);
    assert_eq!(cat_b.find(snip_name).unwrap().body, "Updated body");
    assert_eq!(cat_b.find(snip_name).unwrap().preview(), "Updated body");

    // Deleting on disk drops the entry automatically on tui_b's next refresh.
    crate::tui::skills::delete_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        snip_name,
    )
    .unwrap();
    tui_b.refresh_hash_popup();
    assert!(tui_b
        .composer
        .hash
        .catalog
        .as_ref()
        .unwrap()
        .find(snip_name)
        .is_none());
}

#[test]
fn snippet_macro_expands_and_attaches_git_staged_and_file_mentions() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&workspace)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    };
    run_git(&["init"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test"]);
    std::fs::write(workspace.join("tracked.rs"), "fn main() {}\n").unwrap();
    std::fs::write(workspace.join("note.txt"), "extra note").unwrap();
    run_git(&["add", "tracked.rs"]);
    run_git(&["commit", "-m", "init"]);
    std::fs::write(
        workspace.join("tracked.rs"),
        "fn main() { println!(\"hi\"); }\n",
    )
    .unwrap();
    run_git(&["add", "tracked.rs"]);

    let snip_name = "macro_review_staged_test";
    crate::tui::skills::save_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        snip_name,
        &[],
        "@[git:staged+] @[note.txt] 리뷰",
    )
    .unwrap();

    let mut state = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(4);

    state
        .composer
        .editor
        .set(format!("#[{snip_name}] @@[note.txt] "));
    assert!(state.composer.editor.paste(&format!("#[{snip_name}]")));
    assert!(!state.submit(&mut tx));

    let Command::Start(req, attachments, _, _) = rx.try_recv().unwrap() else {
        panic!("expected Command::Start");
    };
    assert!(
        attachments
            .iter()
            .filter_map(|a| a.path())
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("git-staged+.patch")),
        "expected git-staged+.patch in {attachments:?}"
    );
    assert!(
        attachments
            .iter()
            .filter_map(|a| a.path())
            .any(|p| p.file_name().and_then(|n| n.to_str()) == Some("note.txt")),
        "expected note.txt in {attachments:?}"
    );
    assert_eq!(attachments.iter().filter(|a| a.is_temp()).count(), 1);
    assert!(req.task.contains("[Attached file: git-staged+.patch]"));
    assert!(req.task.contains("[Attached file: note.txt]"));
    assert!(req.task.contains(&format!("@[note.txt] #[{snip_name}]")));

    let logs = state.logs();
    assert!(logs.contains(&format!(
        "@[git:staged+] @[note.txt] 리뷰 @[note.txt] #[{snip_name}]"
    )));
    assert!(!logs.contains("[Attached file: git-staged+.patch]"));
    assert_eq!(
        state.composer.history.last().unwrap().text,
        format!("#[{snip_name}] @@[note.txt] #[{snip_name}]")
    );
}

#[test]
fn hash_popup_hint_shows_copy_shortcut_and_handles_empty_selection() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let mut state = State::new(PromptOptions {
        workspace,
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, _rx) = mpsc::sync_channel(4);

    state.composer.editor.set("#no_such_snippet_xyz_999".into());
    state.refresh_hash_popup();
    assert!(state.hash_popup_active());

    let mut buf = Vec::new();
    state.render_frame(&mut buf, 100, 30).unwrap();
    let rendered = (0..30)
        .map(|row| state.frame.renderer.grid_row_text(row))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("ctrl+y Copy"),
        "expected ctrl+y Copy in hash popup hint:\n{rendered}"
    );

    state.copy_selected_hash_entry(&mut tx);
    assert!(state.logs().contains("No snippet/skill selected."));
}

#[test]
fn snippet_editor_body_edit_updates_hash_list_preview_and_truncates_multiline() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();
    let snip_dir = workspace.join(".volvoxcode/snippets");
    std::fs::create_dir_all(&snip_dir).unwrap();

    // 1. Legacy file containing `summary:` ignores summary and previews the actual body.
    let legacy_path = snip_dir.join("legacy_edit_test.md");
    std::fs::write(
        &legacy_path,
        "---\nname: legacy_edit_test\nsummary: stale summary\n---\nold body text\n",
    )
    .unwrap();
    // 2. File whose filename differs from frontmatter `name:` must not shadow after save.
    let shadowing_path = snip_dir.join("aaa_old_filename.md");
    std::fs::write(
        &shadowing_path,
        "---\nname: renamed_front_test\n---\nbefore rename\n",
    )
    .unwrap();

    let mut state = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, _rx) = mpsc::sync_channel(4);
    let ctrl_s = event::KeyEvent::new(event::KeyCode::Char('s'), event::KeyModifiers::CONTROL);

    // Edit case 1 via Ctrl+E -> replace with multiline body -> Ctrl+S.
    state.composer.editor.set("#legacy_edit_test".into());
    state.refresh_hash_popup();
    state.edit_selected_hash_entry();
    if let Some(crate::tui::ui::overlay::Overlay::SnippetEditor(editor)) = state.overlay.as_mut() {
        editor.body =
            "first line here\nsecond line detail\nthird line extra content that overflows".into();
        editor.body_cursor_line = 2;
        editor.body_cursor_col = 0;
    } else {
        panic!("expected SnippetEditor overlay");
    }
    state.handle_overlay_key(ctrl_s, &mut tx);
    assert!(state.overlay.is_none());
    let updated = state
        .composer
        .hash
        .catalog
        .as_ref()
        .unwrap()
        .find("legacy_edit_test")
        .unwrap();
    assert_eq!(
        updated.preview(),
        "first line here ↵ second line detail ↵ third line extra content that overflows"
    );
    assert!(!std::fs::read_to_string(&legacy_path)
        .unwrap()
        .contains("summary:"));

    // Wide terminal fits more of the multiline preview; narrow terminal truncates with `...`.
    let mut buf = Vec::new();
    state.render_frame(&mut buf, 120, 30).unwrap();
    let wide_rendered = (0..30)
        .map(|row| state.frame.renderer.grid_row_text(row))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        wide_rendered.contains("first line here ↵ second line detail"),
        "wide popup missed multiline preview:\n{wide_rendered}"
    );
    assert!(!wide_rendered.contains("stale summary"));

    state.render_frame(&mut buf, 72, 30).unwrap();
    let narrow_rendered = (0..30)
        .map(|row| state.frame.renderer.grid_row_text(row))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        narrow_rendered.contains("first line here") && narrow_rendered.contains("..."),
        "narrow popup should truncate multiline preview with '...':\n{narrow_rendered}"
    );

    // Search matches text from the 2nd line of the multiline snippet body.
    let matches = crate::tui::skills::filter_catalog(
        state.composer.hash.catalog.as_ref().unwrap(),
        "second line",
        10,
        &[],
    );
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].name, "legacy_edit_test");

    // Edit case 2: mismatched filename is removed so the new file is visible.
    state.composer.editor.set("#renamed_front_test".into());
    state.refresh_hash_popup();
    state.edit_selected_hash_entry();
    if let Some(crate::tui::ui::overlay::Overlay::SnippetEditor(editor)) = state.overlay.as_mut() {
        editor.body = "after edit".into();
    } else {
        panic!("expected SnippetEditor overlay");
    }
    state.handle_overlay_key(ctrl_s, &mut tx);
    assert!(!shadowing_path.exists());
    let renamed = state
        .composer
        .hash
        .catalog
        .as_ref()
        .unwrap()
        .find("renamed_front_test")
        .unwrap();
    assert_eq!(renamed.body, "after edit");
    assert_eq!(renamed.preview(), "after edit");
}

#[test]
fn hash_popup_orders_last_used_entry_first_and_persists_across_tuis() {
    let dir = tempfile::tempdir().unwrap();
    let prefs_dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().to_path_buf();

    crate::tui::skills::save_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        "mru_hash_a",
        &[],
        "alpha body",
    )
    .unwrap();
    crate::tui::skills::save_snippet(
        &workspace,
        crate::tui::skills::EntrySource::Workspace,
        "mru_hash_z",
        &[],
        "zeta body",
    )
    .unwrap();

    let mut tui_a = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });
    tui_a.session.preferences = Some(Preferences::open(prefs_dir.path()).unwrap());
    let (mut tx, _rx) = mpsc::sync_channel(4);

    // Submitting #[mru_hash_z] records it as most recently used in tui.json.
    tui_a.composer.editor.set("#[mru_hash_z]".into());
    assert!(!tui_a.submit(&mut tx));
    assert_eq!(
        tui_a.composer.hash.recent.first().map(String::as_str),
        Some("mru_hash_z")
    );

    // A second TUI opening `#` refreshes recents from tui.json and puts `mru_hash_z` at index 0.
    let mut tui_b = State::new(PromptOptions {
        workspace: workspace.clone(),
        account: "default".into(),
        ..Default::default()
    });
    tui_b.session.preferences = Some(Preferences::open(prefs_dir.path()).unwrap());
    tui_b.composer.editor.set("#".into());
    tui_b.refresh_hash_popup();
    assert!(tui_b.select_hash_entry());
    assert_eq!(tui_b.composer.editor.text, "#[mru_hash_z] ");

    // Selecting `mru_hash_a` promotes it above `mru_hash_z`.
    tui_b.composer.editor.set("#mru_hash_a".into());
    tui_b.refresh_hash_popup();
    assert!(tui_b.select_hash_entry());
    assert_eq!(tui_b.composer.editor.text, "#[mru_hash_a] ");

    tui_a.composer.editor.set("#".into());
    tui_a.refresh_hash_popup();
    assert!(tui_a.select_hash_entry());
    assert_eq!(tui_a.composer.editor.text, "#[mru_hash_a] ");
}

#[test]
fn remote_url_mention_short_circuits_popup_excludes_recents_and_handles_cancel() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(8);

    // 1. Typing `@https://...` opens URL popup synchronously without dispatching SearchMentions.
    state
        .composer
        .editor
        .set("@https://example.com/a/b.png".into());
    state.refresh_mention(&mut tx);
    assert!(
        rx.try_recv().is_err(),
        "URL mention must not wake workspace search thread"
    );
    let popup = state.composer.mention.as_ref().expect("URL popup shown");
    assert!(!popup.loading);
    assert_eq!(popup.matches.len(), 1);
    assert_eq!(
        popup.matches[0].kind,
        crate::tui::mentions::MentionKind::Url
    );
    assert_eq!(popup.matches[0].detail, "fetch & attach on submit");
    assert!(state.select_mention(&mut tx));
    assert_eq!(
        state.composer.editor.text,
        "@[https://example.com/a/b.png] "
    );
    assert!(state.composer.recent_mentions.is_empty());

    // Invalid URL shows inline error detail in popup.
    state
        .composer
        .editor
        .set("@https://user:pass@example.com/a.png".into());
    state.refresh_mention(&mut tx);
    let bad_popup = state.composer.mention.as_ref().expect("invalid URL popup");
    assert!(bad_popup.matches[0].detail.starts_with("Invalid URL:"));
    state.dismiss_mention();

    // `recent_mention_from_resolved` excludes http/https URLs.
    assert!(crate::tui::mentions::recent_mention_from_resolved(
        dir.path(),
        "https://example.com/signed?tok=secret"
    )
    .is_none());
    assert!(crate::tui::mentions::recent_mention_from_resolved(
        dir.path(),
        "http://example.com/file.png"
    )
    .is_none());

    // 2. Submitting Start with remote URL sets Activity::Fetching (distinct from is_loading()).
    state
        .composer
        .editor
        .set("Describe @[https://example.com/a.png]".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.activity, Activity::Fetching);
    assert!(state.activity.is_fetching());
    assert!(!state.activity.is_loading());
    assert!(matches!(rx.try_recv().unwrap(), Command::Start(_, _, _, _)));

    // Esc during Start fetch cancels upload, restores draft, and returns to Idle.
    crate::tui::input_loop::handle_input(
        &mut state,
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelUpload));
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.turn.pending.is_none());
    assert_eq!(
        state.composer.editor.text,
        "Describe @[https://example.com/a.png]"
    );

    // 3. Steer with remote URL does NOT overwrite active Activity::Tool; first Esc cancels upload only.
    state.turn.active = Some("run-1".into());
    state.activity = Activity::Tool("read_file".into());
    state
        .composer
        .editor
        .set("Also check @https://example.com/b.png".into());
    assert!(!state.submit(&mut tx));
    assert_eq!(state.activity, Activity::Tool("read_file".into()));
    assert!(state.turn.fetching_steer);
    assert!(matches!(rx.try_recv().unwrap(), Command::Steer { .. }));

    // First Ctrl+C cancels Steer upload without sending CancelRun.
    crate::tui::input_loop::handle_input(
        &mut state,
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Char('c'),
            crossterm::event::KeyModifiers::CONTROL,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelUpload));
    assert!(!state.turn.fetching_steer);
    assert_eq!(state.activity, Activity::Tool("read_file".into()));
    assert_eq!(
        state.composer.editor.text,
        "Also check @[https://example.com/b.png]"
    );

    // Steer failure via State::error clears fetching_steer and preserves active Activity::Tool.
    assert!(!state.submit(&mut tx));
    assert!(state.turn.fetching_steer);
    assert!(matches!(rx.try_recv().unwrap(), Command::Steer { .. }));
    state.error("fetch failed");
    assert!(!state.turn.fetching_steer);
    assert_eq!(state.activity, Activity::Tool("read_file".into()));
    assert!(state.turn.pending.is_none());

    // Now with no fetch pending, Esc sends CancelRun for the active turn.
    crate::tui::input_loop::handle_input(
        &mut state,
        crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyModifiers::NONE,
        )),
        &mut tx,
    )
    .unwrap();
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Rpc {
            tag: RpcTag::FireAndForget,
            ..
        }
    ));
    assert_eq!(state.activity, Activity::Cancelling);
}

#[test]
fn stale_upload_error_does_not_clobber_newer_submission() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = State::new(PromptOptions {
        workspace: dir.path().to_path_buf(),
        account: "default".into(),
        ..Default::default()
    });
    let (mut tx, rx) = mpsc::sync_channel(8);

    // Submit Start #1 (seq1), cancel it, then submit Start #2 (seq2).
    state
        .composer
        .editor
        .set("first @[https://example.com/1.png]".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(_, _, _, seq1) = rx.try_recv().unwrap() else {
        panic!("expected first Command::Start");
    };
    assert!(state.cancel_fetching(&mut tx));
    assert!(matches!(rx.try_recv().unwrap(), Command::CancelUpload));

    state
        .composer
        .editor
        .set("second @[https://example.com/2.png]".into());
    assert!(!state.submit(&mut tx));
    let Command::Start(_, _, _, seq2) = rx.try_recv().unwrap() else {
        panic!("expected second Command::Start");
    };
    assert_ne!(seq1, seq2);
    assert_eq!(state.activity, Activity::Fetching);
    assert!(state.turn.pending.is_some());

    // Late error from Start #1 is ignored completely.
    assert!(!state.update(
        Update::UploadError {
            seq: seq1,
            error: "stale failure".into(),
        },
        &mut tx,
    ));
    assert_eq!(state.activity, Activity::Fetching);
    assert!(state.turn.pending.is_some());
    assert!(state.composer.editor.text.is_empty());
    assert!(!state.logs().contains("stale failure"));

    // Matching error from Start #2 restores Start #2's draft and resets to Idle.
    assert!(state.update(
        Update::UploadError {
            seq: seq2,
            error: "real failure".into(),
        },
        &mut tx,
    ));
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.turn.pending.is_none());
    assert_eq!(
        state.composer.editor.text,
        "second @[https://example.com/2.png]"
    );
    assert!(state.logs().contains("real failure"));
}
