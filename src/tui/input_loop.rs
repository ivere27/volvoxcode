//! Terminal raw-mode lifecycle, effect sink, and interactive event loop.
use super::{
    clipboard,
    dirty::DirtyFlags,
    features::complete,
    highlight::HighlightWorker,
    layout,
    mentions::MentionSearchHandle,
    platform,
    preferences::Preferences,
    reducer::{Activity, EffectSink, FocusTarget, State},
    theme,
    worker::{worker, Command, RpcTag, Update},
};
use crate::{
    cli::{Client, PromptOptions},
    domain::*,
    rpc::{client::RpcRequest, pb},
};
use crossterm::{
    cursor,
    event::{self, Event as Input, KeyCode, KeyModifiers, MouseButton, MouseEventKind},
    execute, style, terminal,
};
use std::{
    io::{self, IsTerminal, Write},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

struct Terminal {
    _console_guard: platform::ConsoleGuard,
}

impl Terminal {
    fn enter() -> Result<Self> {
        let console_guard = platform::ConsoleGuard::init();
        terminal::enable_raw_mode().map_err(ServiceError::storage)?;
        let guard = Self {
            _console_guard: console_guard,
        };
        execute!(
            io::stdout(),
            terminal::EnterAlternateScreen,
            terminal::DisableLineWrap,
            event::EnableBracketedPaste,
            event::EnableMouseCapture,
            event::EnableFocusChange,
            cursor::Show
        )
        .map_err(ServiceError::storage)?;
        Ok(guard)
    }

    /// Restore mouse/paste/focus reporting on `FocusGained`, `Resize`, or idle resume.
    fn refresh_input_modes(&mut self) -> Result<()> {
        // An emulator reset can disable mouse/paste reporting without notifying
        // the child process. Restoring on focus/resize/resume avoids idle timers.
        execute!(
            io::stdout(),
            event::EnableBracketedPaste,
            event::EnableMouseCapture,
            event::EnableFocusChange
        )
        .map_err(ServiceError::storage)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = io::stdout().write_all(b"\x1b]111\x07");
        let _ = execute!(
            io::stdout(),
            terminal::EnableLineWrap,
            style::ResetColor,
            event::DisableFocusChange,
            event::DisableMouseCapture,
            event::DisableBracketedPaste,
            terminal::LeaveAlternateScreen,
            cursor::Show
        );
        let _ = terminal::disable_raw_mode();
    }
}

fn sync_active_session_lease(
    last_leased: &mut Option<String>,
    current: &Option<String>,
    commands: &tokio::sync::mpsc::Sender<Command>,
) {
    if last_leased != current
        && commands
            .try_send(Command::SetActiveSession(current.clone()))
            .is_ok()
    {
        *last_leased = current.clone();
    }
}

fn sync_terminal_bg(last_bg: &mut Option<style::Color>, bg: style::Color) -> Result<()> {
    if *last_bg == Some(bg) {
        return Ok(());
    }
    let mut out = io::stdout();
    match bg {
        style::Color::Rgb { r, g, b } => {
            write!(out, "\x1b]11;#{r:02x}{g:02x}{b:02x}\x07").map_err(ServiceError::storage)?;
        }
        _ => {
            out.write_all(b"\x1b]111\x07")
                .map_err(ServiceError::storage)?;
        }
    }
    out.flush().map_err(ServiceError::storage)?;
    *last_bg = Some(bg);
    Ok(())
}

struct TerminalSink<'a> {
    commands: &'a tokio::sync::mpsc::Sender<Command>,
    mentions: &'a MentionSearchHandle,
}

impl EffectSink for TerminalSink<'_> {
    fn send_command(&mut self, command: Command) -> std::result::Result<(), String> {
        if let Command::SearchMentions {
            id,
            workspace,
            query,
            recent,
        } = command
        {
            self.mentions.schedule(id, workspace, query, recent);
            return Ok(());
        }
        self.commands.try_send(command).map_err(|e| {
            let cmd = match &e {
                tokio::sync::mpsc::error::TrySendError::Full(c)
                | tokio::sync::mpsc::error::TrySendError::Closed(c) => c,
            };
            crate::input::cleanup_temp_attachments(cmd.attachments());
            e.to_string()
        })
    }

    fn write_terminal(&mut self, sequence: &str) -> std::result::Result<(), String> {
        let mut out = io::stdout().lock();
        out.write_all(sequence.as_bytes())
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())
    }
}

/// Re-enable mouse/paste/focus modes on the first input after this idle gap.
const IDLE_MODE_REFRESH_GAP: Duration = Duration::from_secs(30);
/// Minimum gap between repaints caused by background updates (~30 fps).
/// Keyboard/mouse input always repaints immediately.
const UPDATE_FRAME: Duration = Duration::from_millis(33);
/// Spinner frame period while busy.
const ANIMATION_FRAME: Duration = Duration::from_millis(120);
/// Selection autoscroll period while dragging.
const DRAG_FRAME: Duration = Duration::from_millis(50);
/// How long shutdown waits for an in-flight worker command before aborting it.
const WORKER_GRACE: Duration = Duration::from_secs(1);

fn is_ignored_input(input: &Input) -> bool {
    matches!(input, Input::FocusLost)
        || matches!(
            input,
            Input::Mouse(mouse)
                if !matches!(
                    mouse.kind,
                    MouseEventKind::ScrollUp
                        | MouseEventKind::ScrollDown
                        | MouseEventKind::Down(MouseButton::Left)
                        | MouseEventKind::Drag(MouseButton::Left)
                        | MouseEventKind::Up(MouseButton::Left)
                )
        )
}

/// Drain all buffered and immediately readable events from crossterm's singleton
/// reader without blocking while idle. Returns `None` if shutdown/error stops the
/// reader, or `Some(saw_resize)` once the input buffer is fully drained.
fn drain_crossterm_events(
    stop: &AtomicBool,
    input_tx: &tokio::sync::mpsc::Sender<io::Result<Input>>,
) -> Option<bool> {
    let mut saw_resize = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        // crossterm's `use-dev-tty` source exits early on `Duration::ZERO` without
        // checking its internal parser queue; 1ms drains buffered events immediately
        // (0ms per event) and only waits 1ms once both parser & tty are empty.
        match event::poll(Duration::from_millis(1)) {
            Ok(true) => match event::read() {
                Ok(input) => {
                    if matches!(input, Input::Resize(_, _)) {
                        saw_resize = true;
                    }
                    if stop.load(Ordering::Relaxed) || input_tx.blocking_send(Ok(input)).is_err() {
                        return None;
                    }
                }
                Err(err) => {
                    let _ = input_tx.blocking_send(Err(err));
                    return None;
                }
            },
            Ok(false) => return Some(saw_resize),
            Err(err) => {
                let _ = input_tx.blocking_send(Err(err));
                return None;
            }
        }
    }
}

#[cfg(unix)]
mod input_reader {
    use super::{drain_crossterm_events, terminal, AtomicBool, Input, Ordering};
    use std::{
        fs::OpenOptions,
        io::{self, Read, Write},
        os::unix::{io::AsRawFd, net::UnixStream},
        sync::Arc,
        thread,
    };

    pub(super) struct InputReaderHandle {
        stop: Arc<AtomicBool>,
        wake_tx: Option<UnixStream>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl InputReaderHandle {
        pub(super) fn spawn(
            input_tx: tokio::sync::mpsc::Sender<io::Result<Input>>,
        ) -> io::Result<Self> {
            let (mut wake_rx, wake_tx) = UnixStream::pair()?;
            wake_rx.set_nonblocking(true)?;
            wake_tx.set_nonblocking(true)?;

            let stop = Arc::new(AtomicBool::new(false));
            let stop_reader = Arc::clone(&stop);

            let thread = thread::Builder::new()
                .name("tui-input-reader".into())
                .spawn(move || {
                    // Match crossterm's `tty_fd()` selection: STDIN when it is a tty,
                    // otherwise `/dev/tty`. Holding `_owned_tty` keeps the fd valid.
                    let (tty_fd, _owned_tty) = if unsafe { libc::isatty(libc::STDIN_FILENO) == 1 } {
                        (libc::STDIN_FILENO, None)
                    } else {
                        match OpenOptions::new().read(true).write(true).open("/dev/tty") {
                            Ok(file) => (file.as_raw_fd(), Some(file)),
                            Err(err) => {
                                let _ = input_tx.blocking_send(Err(err));
                                return;
                            }
                        }
                    };

                    // Initialize crossterm's singleton reader (and its SIGWINCH self-pipe)
                    // once up front and flush any already-buffered startup input.
                    if drain_crossterm_events(&stop_reader, &input_tx).is_none() {
                        return;
                    }

                    let wake_fd = wake_rx.as_raw_fd();
                    let mut wake_buf = [0u8; 64];

                    while !stop_reader.load(Ordering::Relaxed) {
                        let mut fds = [
                            libc::pollfd {
                                fd: tty_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                            libc::pollfd {
                                fd: wake_fd,
                                events: libc::POLLIN,
                                revents: 0,
                            },
                        ];
                        let rc =
                            unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) };
                        if rc < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            let _ = input_tx.blocking_send(Err(err));
                            break;
                        }

                        let mut woke_for_resize = false;
                        let mut woke_for_stop = false;
                        if fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) != 0 {
                            loop {
                                match wake_rx.read(&mut wake_buf) {
                                    Ok(0) => {
                                        woke_for_stop = true;
                                        break;
                                    }
                                    Ok(n) => {
                                        for &b in &wake_buf[..n] {
                                            if b == b'Q' {
                                                woke_for_stop = true;
                                            } else if b == b'R' {
                                                woke_for_resize = true;
                                            }
                                        }
                                    }
                                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                                    Err(_) => {
                                        woke_for_stop = true;
                                        break;
                                    }
                                }
                            }
                            if fds[1].revents & (libc::POLLHUP | libc::POLLERR) != 0 {
                                woke_for_stop = true;
                            }
                        }
                        if woke_for_stop || stop_reader.load(Ordering::Relaxed) {
                            break;
                        }

                        if fds[0].revents & libc::POLLIN != 0 || woke_for_resize {
                            let Some(saw_resize) = drain_crossterm_events(&stop_reader, &input_tx)
                            else {
                                break;
                            };
                            if woke_for_resize && !saw_resize {
                                if let Ok((w, h)) = terminal::size() {
                                    if input_tx.blocking_send(Ok(Input::Resize(w, h))).is_err() {
                                        break;
                                    }
                                }
                            }
                        }

                        if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                            break;
                        }
                    }
                })?;

            Ok(Self {
                stop,
                wake_tx: Some(wake_tx),
                thread: Some(thread),
            })
        }

        pub(super) fn wake_resize(&self) {
            if let Some(mut tx) = self.wake_tx.as_ref() {
                let _ = tx.write(b"R");
            }
        }

        pub(super) fn shutdown(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(mut tx) = self.wake_tx.take() {
                let _ = tx.write(b"Q");
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for InputReaderHandle {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(mut tx) = self.wake_tx.take() {
                let _ = tx.write(b"Q");
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(windows)]
mod input_reader {
    use super::{drain_crossterm_events, AtomicBool, Input, Ordering};
    use std::{fs::OpenOptions, io, os::windows::io::AsRawHandle, ptr, sync::Arc, thread};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
        System::{
            Console::{GetStdHandle, STD_INPUT_HANDLE},
            Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, INFINITE},
        },
    };

    struct SendHandle(HANDLE);
    unsafe impl Send for SendHandle {}

    impl SendHandle {
        fn into_raw(self) -> HANDLE {
            self.0
        }
    }

    /// RAII wrapper around a Win32 event handle so early errors (such as a failed
    /// `thread::Builder::spawn`) never leak the kernel handle.
    struct EventHandle(HANDLE);

    impl EventHandle {
        fn new_manual_reset() -> io::Result<Self> {
            let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(handle))
        }

        fn signal(&self) {
            if !self.0.is_null() {
                unsafe {
                    SetEvent(self.0);
                }
            }
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = ptr::null_mut();
            }
        }
    }

    pub(super) struct InputReaderHandle {
        stop: Arc<AtomicBool>,
        stop_event: EventHandle,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl InputReaderHandle {
        pub(super) fn spawn(
            input_tx: tokio::sync::mpsc::Sender<io::Result<Input>>,
        ) -> io::Result<Self> {
            let stop_event = EventHandle::new_manual_reset()?;
            let stop = Arc::new(AtomicBool::new(false));
            let stop_reader = Arc::clone(&stop);
            let event_for_thread = SendHandle(stop_event.0);

            let thread = thread::Builder::new()
                .name("tui-input-reader".into())
                .spawn(move || {
                    let event_handle = event_for_thread.into_raw();
                    // Match `crossterm_winapi::Handle::current_in_handle()` by opening
                    // `CONIN$` directly when available, falling back to STD_INPUT_HANDLE.
                    let owned_conin = OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("CONIN$")
                        .ok();
                    let conin = owned_conin
                        .as_ref()
                        .map(|f| f.as_raw_handle() as HANDLE)
                        .unwrap_or_else(|| unsafe { GetStdHandle(STD_INPUT_HANDLE) });
                    if conin.is_null() || conin == INVALID_HANDLE_VALUE {
                        let _ = input_tx.blocking_send(Err(io::Error::last_os_error()));
                        return;
                    }
                    if drain_crossterm_events(&stop_reader, &input_tx).is_none() {
                        return;
                    }
                    let handles = [conin, event_handle];
                    while !stop_reader.load(Ordering::Relaxed) {
                        let wait =
                            unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                        if wait == WAIT_OBJECT_0 {
                            if drain_crossterm_events(&stop_reader, &input_tx).is_none() {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                })?;

            Ok(Self {
                stop,
                stop_event,
                thread: Some(thread),
            })
        }

        pub(super) fn wake_resize(&self) {}

        pub(super) fn shutdown(mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.stop_event.signal();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    impl Drop for InputReaderHandle {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.stop_event.signal();
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

const FRAME_BUF_INIT_CAP: usize = 16 * 1024;
const FRAME_BUF_SHRINK_THRESHOLD: usize = 256 * 1024;

fn render_stdout(state: &mut State, buf: &mut Vec<u8>) -> Result<()> {
    let (width, height) = terminal::size().map_err(ServiceError::storage)?;
    buf.clear();
    state.render_frame(buf, width, height)?;
    if buf.is_empty() {
        return Ok(());
    }
    let mut out = io::stdout().lock();
    out.write_all(buf).map_err(ServiceError::storage)?;
    out.flush().map_err(ServiceError::storage)?;
    if buf.capacity() > FRAME_BUF_SHRINK_THRESHOLD {
        buf.clear();
        buf.shrink_to(FRAME_BUF_INIT_CAP);
    }
    Ok(())
}

fn is_shift_tab(key: &event::KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        && (key.code == KeyCode::BackTab
            || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT)))
}

pub(super) fn handle_input(
    state: &mut State,
    input: Input,
    sink: &mut dyn EffectSink,
) -> Result<bool> {
    match input {
        Input::Key(key) if key.kind != event::KeyEventKind::Release => {
            let had_selection = state.frame.has_selection();
            if had_selection && key.code == KeyCode::Esc {
                state.cancel_selection();
                state.frame.last_click = None;
                state.frame.clipboard_notice = None;
                return Ok(false);
            }
            state.clear_selection();
            state.frame.last_click = None;
            state.frame.clipboard_notice = None;
            let editor_rev_before = state.composer.editor.rev;
            let result = handle_key_event(state, key, sink);
            if state.composer.editor.rev != editor_rev_before {
                state.dirty |= DirtyFlags::COMPOSER;
            }
            return result;
        }
        Input::Paste(text) => {
            state.clear_selection();
            state.frame.last_click = None;
            state.frame.clipboard_notice = None;
            if !state.handle_overlay_paste(&text, sink) && !state.is_inspector_zoom() {
                state.composer.completion_cycle = None;
                state.paste(&text);
                state.dirty |= DirtyFlags::COMPOSER;
            }
        }
        Input::Mouse(mouse) => {
            if matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            ) {
                let (width, height) = terminal::size().map_err(ServiceError::storage)?;
                state.scroll_wheel_at(
                    mouse.kind == MouseEventKind::ScrollUp,
                    mouse.column,
                    mouse.row,
                    width.into(),
                    height.into(),
                );
            } else if !state.completion_mouse(mouse, sink) && !state.approval_mouse(mouse, sink) {
                if let Some(text) = state.transcript_mouse(mouse, sink) {
                    state.copy_text(&text, true, sink);
                }
            }
        }
        Input::Resize(_, _) => {
            state.clear_selection();
            state.frame.last_click = None;
            state.clear_painted_regions();
            state.dirty |= DirtyFlags::ALL;
        }
        _ => {}
    }
    Ok(false)
}

fn handle_key_event(
    state: &mut State,
    key: event::KeyEvent,
    sink: &mut dyn EffectSink,
) -> Result<bool> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if state.handle_overlay_key(key, sink) {
        state.clear_selection();
        state.dirty |= DirtyFlags::OVERLAY;
        return Ok(false);
    }
    if let FocusTarget::Pane(pane) = state.focus {
        if state.handle_workspace_pane_key(pane, key, sink) {
            return Ok(false);
        }
    }
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    // Ctrl+O opens fullscreen Inspector overlay (works even with draft text in composer).
    if ctrl && !alt && matches!(key.code, KeyCode::Char('o' | 'O')) {
        state.toggle_inspector_zoom(sink);
        return Ok(false);
    }
    if !ctrl
        && !alt
        && key.code == KeyCode::Char('?')
        && key.kind == event::KeyEventKind::Press
        && state.can_open_shortcuts()
    {
        state.open_shortcuts();
        return Ok(false);
    }
    if !ctrl
        && !alt
        && key.code == KeyCode::Char('!')
        && key.kind == event::KeyEventKind::Press
        && state.can_open_alerts()
    {
        state.open_alerts();
        return Ok(false);
    }
    if !state.turn.tool_approvals.is_empty()
        && state.composer.editor.text.is_empty()
        && !state.has_overlay()
        && state.composer.completion.is_none()
        && state.composer.mention.is_none()
        && !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        match key.code {
            KeyCode::Char(ch @ ('y' | 'Y' | 'n' | 'N')) => {
                if key.kind == event::KeyEventKind::Press {
                    state.respond_tool_approval(matches!(ch, 'y' | 'Y'), sink);
                }
                return Ok(false);
            }
            KeyCode::Char('a' | 'A')
                if state
                    .turn
                    .tool_approvals
                    .front()
                    .is_some_and(|a| a.always_allow.is_some()) =>
            {
                if key.kind == event::KeyEventKind::Press {
                    state.respond_tool_approval_always(sink);
                }
                return Ok(false);
            }
            _ => {}
        }
    }
    // Priority 2: Tool Inspector Alt+* shortcuts MUST precede catch-all Char/Up/Down/PgUp/PgDn.
    if alt && !ctrl {
        match key.code {
            KeyCode::Char(ch @ ('y' | 'Y' | 'n' | 'N'))
                if !state.turn.tool_approvals.is_empty()
                    && key.kind == event::KeyEventKind::Press =>
            {
                state.respond_tool_approval(matches!(ch, 'y' | 'Y'), sink);
                return Ok(false);
            }
            KeyCode::Char('a' | 'A')
                if state
                    .turn
                    .tool_approvals
                    .front()
                    .is_some_and(|a| a.always_allow.is_some())
                    && key.kind == event::KeyEventKind::Press =>
            {
                state.respond_tool_approval_always(sink);
                return Ok(false);
            }
            KeyCode::Char('i' | 'I') => {
                state.toggle_inspector_mode(sink);
                return Ok(false);
            }
            KeyCode::Char('l' | 'L') => {
                state.toggle_inspector_follow(sink);
                return Ok(false);
            }
            KeyCode::Char('T') => {
                state.toggle_thoughts_display_global();
                return Ok(false);
            }
            KeyCode::Char('t') if key.modifiers.contains(KeyModifiers::SHIFT) => {
                state.toggle_thoughts_display_global();
                return Ok(false);
            }
            KeyCode::Char('t') => {
                state.tool_blocks.toggle_latest_thought();
                return Ok(false);
            }
            KeyCode::Up => {
                state.scroll_focused_inspector(true, 3);
                return Ok(false);
            }
            KeyCode::Down => {
                state.scroll_focused_inspector(false, 3);
                return Ok(false);
            }
            KeyCode::PageUp => {
                state.scroll_focused_inspector(true, 10);
                return Ok(false);
            }
            KeyCode::PageDown => {
                state.scroll_focused_inspector(false, 10);
                return Ok(false);
            }
            _ => {}
        }
    }
    if is_shift_tab(&key) {
        if key.kind == event::KeyEventKind::Press {
            state.toggle_agent_mode(sink);
        }
        return Ok(false);
    }
    if state.hash_popup_active() && ctrl && !alt {
        match key.code {
            KeyCode::Char('n') => {
                state.create_snippet_from_hash_popup();
                return Ok(false);
            }
            KeyCode::Char('e') => {
                state.edit_selected_hash_entry();
                return Ok(false);
            }
            KeyCode::Char('y') => {
                state.copy_selected_hash_entry(sink);
                return Ok(false);
            }
            KeyCode::Char('d') => {
                state.delete_selected_hash_entry();
                return Ok(false);
            }
            _ => {}
        }
    }
    match key.code {
        KeyCode::Char('c') if ctrl => {
            if state.cancel_fetching(sink) {
                return Ok(false);
            } else if let Some(id) = &state.turn.active {
                state.send(
                    sink,
                    Command::rpc(
                        RpcTag::FireAndForget,
                        RpcRequest::CancelRun(pb::CancelRunRequest {
                            session_id: id.clone(),
                            run_id: None,
                        }),
                    ),
                );
                state.activity = Activity::Cancelling;
            } else if state.turn.pending.is_some() {
                state.log("Submission in progress. Ctrl+D exits once queued.");
            } else if state.cancel_loading(sink) {
                return Ok(false);
            } else if state.composer.editor.text.is_empty()
                && state
                    .composer
                    .last_ctrl_c
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
            {
                return Ok(true);
            } else {
                state.composer.saved_draft = state.composer.editor.draft();
                state.composer.editor.set(String::new());
                state.composer.files.clear();
                state.clear_mention();
                state.composer.last_ctrl_c = Some(Instant::now());
                state.log("Press Ctrl+C again to exit.");
            }
        }
        KeyCode::Char('d') if ctrl => {
            if state.composer.editor.text.is_empty() {
                if state.turn.pending.is_some() {
                    state.session.exit_requested = true;
                    state.log("Finishing submission before stopping…");
                } else {
                    return Ok(true);
                }
            } else {
                state.composer.editor.delete();
            }
        }
        KeyCode::Char('a') if ctrl => state.composer.editor.home(),
        KeyCode::Char('e') if ctrl => state.composer.editor.end(),
        KeyCode::Char('u') if ctrl => state.composer.editor.kill_before(),
        KeyCode::Char('k') if ctrl => state.composer.editor.kill_after(),
        KeyCode::Char('w') if ctrl => state.composer.editor.delete_word(),
        KeyCode::Char('v') if ctrl => match clipboard::read_text() {
            Ok(text) => state.paste(&text),
            Err(error) => state.log(&error),
        },
        KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.editor.expand_paste();
        }
        KeyCode::Char('b') if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.editor.word_left();
        }
        KeyCode::Char('f') if key.modifiers.contains(KeyModifiers::ALT) => {
            state.composer.editor.word_right();
        }
        KeyCode::Esc => {
            if state.hash_popup_active() {
                state.dismiss_hash_popup();
                return Ok(false);
            }
            if state.composer.mention.is_some() {
                state.dismiss_mention();
                return Ok(false);
            }
            if state.composer.completion.is_some() || state.composer.completion_cycle.is_some() {
                state.composer.completion = None;
                state.composer.completion_cycle = None;
                state.dirty |= DirtyFlags::LAYOUT | DirtyFlags::COMPLETION;
                return Ok(false);
            }
            if state.cancel_fetching(sink) {
                return Ok(false);
            }
            if let Some(id) = &state.turn.active {
                state.send(
                    sink,
                    Command::rpc(
                        RpcTag::FireAndForget,
                        RpcRequest::CancelRun(pb::CancelRunRequest {
                            session_id: id.clone(),
                            run_id: None,
                        }),
                    ),
                );
                state.activity = Activity::Cancelling;
            } else if state.cancel_loading(sink) {
                return Ok(false);
            }
        }
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
        {
            state.composer.editor.insert("\n");
        }
        KeyCode::Char('j') if ctrl => {
            state.composer.editor.insert("\n");
        }
        KeyCode::Enter => {
            if state.hash_popup_active() && state.select_hash_entry() {
                state.composer.completion = None;
                return Ok(false);
            }
            if state.select_mention(sink) {
                state.composer.completion = None;
                return Ok(false);
            }
            if state.submit(sink) {
                return Ok(true);
            }
        }
        KeyCode::Char(c) if !ctrl => {
            state.composer.editor.insert(&c.to_string());
        }
        KeyCode::Left
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            state.composer.editor.word_left();
        }
        KeyCode::Right
            if key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
        {
            state.composer.editor.word_right();
        }
        KeyCode::Left => {
            if key.modifiers.is_empty()
                && state.composer.editor.text.is_empty()
                && state.composer.mention.is_none()
                && state.composer.completion.is_none()
                && !state.tool_blocks.is_empty()
            {
                state.select_prev_next_tool(false, sink);
            } else {
                state.composer.editor.left();
            }
        }
        KeyCode::Right => {
            if key.modifiers.is_empty()
                && state.composer.editor.text.is_empty()
                && state.composer.mention.is_none()
                && state.composer.completion.is_none()
                && !state.tool_blocks.is_empty()
            {
                state.select_prev_next_tool(true, sink);
            } else {
                state.composer.editor.right();
            }
        }
        KeyCode::Home => state.composer.editor.home(),
        KeyCode::End => state.composer.editor.end(),
        KeyCode::Backspace
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
        {
            state.composer.editor.delete_block_backward();
        }
        KeyCode::Backspace => state.composer.editor.backspace(),
        KeyCode::Delete => state.composer.editor.delete(),
        KeyCode::Tab => {
            if state.hash_popup_active() && state.select_hash_entry() {
                state.composer.completion = None;
                return Ok(false);
            }
            if !state.tab_complete_mention(sink) {
                state.tab_complete_command();
            }
        }
        KeyCode::Up | KeyCode::Down => {
            if state.hash_popup_active() && key.modifiers.is_empty() {
                state.move_hash_selection(key.code == KeyCode::Up);
                return Ok(false);
            }
            if state.composer.mention.is_some() && key.modifiers.is_empty() {
                state.move_mention(key.code == KeyCode::Up);
                return Ok(false);
            }
            let (width, _) = terminal::size().map_err(ServiceError::storage)?;
            let down = key.code == KeyCode::Down;
            if !state
                .composer
                .editor
                .vertical(down, layout::editor_width(usize::from(width)))
            {
                if down {
                    state.next_input();
                } else {
                    state.previous_input();
                }
            }
        }
        KeyCode::PageUp | KeyCode::PageDown => {
            let (width, height) = terminal::size().map_err(ServiceError::storage)?;
            state.scroll_transcript(key.code == KeyCode::PageUp, 10, width.into(), height.into());
        }
        _ => {}
    }
    if key.code != KeyCode::Tab {
        state.composer.completion_cycle = None;
    }
    state.refresh_mention(sink);
    state.refresh_hash_popup();
    state.composer.completion = if state.composer.mention.is_some() || state.hash_popup_active() {
        None
    } else {
        complete(&state.composer.editor, &state.session.options.workspace)
            .filter(|c| !c.values.is_empty())
    };
    Ok(false)
}

pub(crate) fn run(options: PromptOptions) -> Result<()> {
    options.apply_worker_override();
    let client = Client::connect()?;
    run_with_client(options, client)
}

/// Run the terminal with an explicitly supplied service client.
pub fn run_with_client(mut options: PromptOptions, client: Client) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(ServiceError::invalid(
            "interactive mode needs a terminal; use exec or --print",
        ));
    }
    let auto_created = options.resolve_or_create_account(&client, true)?;
    struct WorkerGuard {
        client: Client,
        runtime: tokio::runtime::Handle,
        task: Option<tokio::task::JoinHandle<()>>,
    }
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            let Some(mut task) = self.task.take() else {
                let _ = self.client.close();
                return;
            };
            if tokio::runtime::Handle::try_current().is_ok() {
                // Cannot block inside a runtime; the queue guard still cleans up.
                let _ = self.client.close();
                task.abort();
                return;
            }
            // The command channel is already closed, so an idle worker exits at
            // once; give an in-flight command (upload, steer, cancel) a short
            // grace period with the RPC still open before tearing it down.
            let finished = self
                .runtime
                .block_on(async { tokio::time::timeout(WORKER_GRACE, &mut task).await })
                .is_ok();
            let _ = self.client.close();
            if !finished {
                task.abort();
                let _ = self.runtime.block_on(task);
            }
        }
    }
    let runtime = client.runtime.clone();
    // Declared before channels: every early return disconnects them before awaiting.
    let mut worker_guard = WorkerGuard {
        client: client.clone(),
        runtime: runtime.clone(),
        task: None,
    };
    let (commands, rx) = tokio::sync::mpsc::channel(32);
    let (tx, mut updates) = tokio::sync::mpsc::channel(128);
    let mention_search = MentionSearchHandle::spawn(tx.clone());
    let highlight_worker = HighlightWorker::spawn(tx.clone());
    worker_guard.task = Some(runtime.spawn(worker(client, rx, tx)));
    let mut terminal = Terminal::enter()?;
    let mut state = State::new(options);
    state.highlights.attach_worker(highlight_worker);
    if let crate::rpc::client::Connection::Grpc {
        endpoint, tls_pin, ..
    } = crate::rpc::workspace_client::selected_connection()
    {
        state.daemon.remote_tls_pin = tls_pin;
        state.daemon.remote_tls_endpoint =
            Some(crate::rpc::client::endpoint_description(&endpoint));
    }
    let root = crate::cli::root();
    let prefs = Preferences::open(&root)?;
    let first_run_warning = run_first_run_init(
        &prefs,
        &super::skills::global_volvoxcode_home().join("snippets"),
    )
    .err();
    // Resolve saved model IDs to display names before the immutable startup banner.
    state.daemon.catalog = if state.has_provider() {
        runtime
            .block_on(worker_guard.client.rpc.get_catalog(pb::AccountRef {
                account_id: state.session.options.account.clone(),
            }))
            .unwrap_or_default()
    } else {
        pb::ModelCatalog::default()
    };
    let theme_catalog = theme::load_catalog(Some(&root));
    state.theme = theme_catalog
        .find(&prefs.theme())
        .unwrap_or_else(|| theme_catalog.default_theme());
    state.debug.level = prefs.debug_level();
    state.layout.inspector = prefs.inspector_config();
    state.thoughts_config = prefs.thoughts_config();
    if state.layout.inspector.mode != super::layout::InspectorMode::Off {
        state.inspector_last_active_mode = state.layout.inspector.mode;
    }
    state.session.preferences = Some(prefs);
    state.load_model_preference();
    state.load_history();
    let mut sink = TerminalSink {
        commands: &commands,
        mentions: &mention_search,
    };
    if state.has_provider() {
        let account_id = state.session.options.account.clone();
        state.send(
            &mut sink,
            Command::rpc(
                RpcTag::WebHistoryStatus {
                    account_id: account_id.clone(),
                    announce: false,
                    report_error: false,
                },
                RpcRequest::GetWebHistoryCleanup(pb::AccountRef { account_id }),
            ),
        );
    }
    state.log_startup_banner();
    state.init_debug_session();
    if let Some(err) = first_run_warning {
        state.log_warning(&format!("Could not complete first-run setup: {err}"));
    }
    if auto_created {
        state.log(&format!(
            "Created account '{}' for {} — opening Chrome sign-in…",
            state.session.options.account,
            state.provider_name()
        ));
        state.send(
            &mut sink,
            Command::OpenAccountLogin {
                account_id: state.session.options.account.clone(),
            },
        );
    }
    let mut initial = !state.composer.editor.text.is_empty();
    if let Some(id) = state.session.options.resume.clone() {
        state.activity = Activity::Loading;
        let command = if id.is_empty() {
            Command::ListConversations(
                state.session.options.workspace.clone(),
                state.session.options.account.clone(),
            )
        } else {
            Command::LoadConversation(id, state.session.options.clone())
        };
        state.send(&mut sink, command);
    } else if initial {
        state.submit(&mut sink);
        initial = false;
    }

    // Declare `reader` before `input_rx` so that even during a panic unwind,
    // `input_rx` drops first (unblocking any in-flight `blocking_send`), then
    // `reader` wakes and joins cleanly before `terminal` restores raw mode.
    let reader;
    let mut input_rx;
    {
        let (input_tx, rx) = tokio::sync::mpsc::channel::<io::Result<Input>>(64);
        reader = input_reader::InputReaderHandle::spawn(input_tx).map_err(ServiceError::storage)?;
        input_rx = rx;
    }

    let loop_result: Result<()> = runtime.block_on(async {
        #[cfg(unix)]
        let mut sigwinch =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
                .map_err(ServiceError::storage)?;

        // `dirty`: something changed; `urgent`: user input, repaint immediately.
        let mut dirty = true;
        let mut urgent = true;
        let mut last_render = Instant::now();
        let mut last_input_at = Instant::now();
        let mut last_osc_bg: Option<style::Color> = None;
        let mut last_leased_session: Option<String> = None;
        let mut frame_buf = Vec::with_capacity(FRAME_BUF_INIT_CAP);

        loop {
            while let Ok(update) = updates.try_recv() {
                if initial && matches!(&update, Update::Error(_)) {
                    initial = false;
                }
                if state.update(update, &mut sink) {
                    dirty = true;
                }
            }
            sync_active_session_lease(
                &mut last_leased_session,
                &state.session.conversation_id,
                &commands,
            );
            if state.session.exit_requested && state.turn.pending.is_none() {
                break;
            }
            if initial && !state.activity.is_loading() && !state.has_overlay() {
                state.submit(&mut sink);
                initial = false;
                dirty = true;
                urgent = true;
            }
            // Coalesce bursts of background updates (streamed events) into at
            // most one repaint per UPDATE_FRAME; input repaints right away.
            if dirty && (urgent || last_render.elapsed() >= UPDATE_FRAME) {
                sync_terminal_bg(&mut last_osc_bg, state.theme.background)?;
                render_stdout(&mut state, &mut frame_buf)?;
                dirty = false;
                urgent = false;
                last_render = Instant::now();
            }

            let now = Instant::now();
            let dragging = state.frame.is_dragging();
            let anim_flags = state.animated_dirty_flags();
            let animating = !anim_flags.is_empty();
            let toast_expiry = state.alerts.next_toast_expiry();
            let deadline = [
                dirty.then(|| last_render + UPDATE_FRAME),
                animating.then(|| last_render + ANIMATION_FRAME),
                dragging.then(|| now + DRAG_FRAME),
                toast_expiry,
            ]
            .into_iter()
            .flatten()
            .min()
            .map(tokio::time::Instant::from_std);

            tokio::select! {
                _ = async {
                    #[cfg(unix)]
                    {
                        let _ = sigwinch.recv().await;
                    }
                    #[cfg(not(unix))]
                    {
                        std::future::pending::<()>().await;
                    }
                } => {
                    reader.wake_resize();
                }
                _ = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if dragging && state.tick_selection_autoscroll() {
                        dirty = true;
                        urgent = true;
                    }
                    if animating && last_render.elapsed() >= ANIMATION_FRAME {
                        state.dirty |= anim_flags;
                        dirty = true;
                    }
                    if state.alerts.expire_toasts(Instant::now()) {
                        state.dirty |= DirtyFlags::POPUP;
                        dirty = true;
                    }
                }
                maybe_update = updates.recv() => {
                    let Some(update) = maybe_update else {
                        break;
                    };
                    if initial && matches!(&update, Update::Error(_)) {
                        initial = false;
                    }
                    if state.update(update, &mut sink) {
                        dirty = true;
                    }
                }
                maybe_input = input_rx.recv() => {
                    let Some(first) = maybe_input else {
                        break;
                    };
                    let mut should_exit = false;
                    let mut handle_one = |res: io::Result<Input>| -> Result<bool> {
                        let input = res.map_err(ServiceError::storage)?;
                        if is_ignored_input(&input) {
                            return Ok(false);
                        }
                        if matches!(input, Input::FocusGained) {
                            terminal.refresh_input_modes()?;
                            last_input_at = Instant::now();
                            return Ok(false);
                        }
                        if matches!(input, Input::Resize(_, _))
                            || last_input_at.elapsed() >= IDLE_MODE_REFRESH_GAP
                        {
                            terminal.refresh_input_modes()?;
                        }
                        last_input_at = Instant::now();
                        dirty = true;
                        urgent = true;
                        handle_input(&mut state, input, &mut sink)
                    };
                    if handle_one(first)? {
                        should_exit = true;
                    } else {
                        // Drain ALL queued burst input (paste / fast typing / mouse
                        // drags) before repainting. try_recv returns only what is
                        // already buffered, so this cannot loop forever.
                        while let Ok(next) = input_rx.try_recv() {
                            if handle_one(next)? {
                                should_exit = true;
                                break;
                            }
                        }
                    }
                    if should_exit {
                        break;
                    }
                }
            }
        }
        Ok(())
    });

    drop(input_rx);
    // Wakes blocking reader immediately via wake pipe / stop event before raw mode ends.
    reader.shutdown();
    drop(terminal);
    state.highlights.detach_worker();
    drop(mention_search);
    drop(commands);
    drop(updates);
    drop(worker_guard);
    loop_result?;
    if let Some(id) = state.session.conversation_id.clone() {
        eprintln!("{}", exit_conversation_message(&id, &state));
    }
    Ok(())
}

pub(super) fn exit_conversation_message(id: &str, state: &State) -> String {
    let temporary = state
        .session
        .conversation_temporary
        .unwrap_or(state.session.options.temporary);
    if state
        .daemon
        .status
        .as_ref()
        .and_then(|s| s.provider_connection.as_ref())
        .is_some_and(|c| c.transport == "grpc")
    {
        let temp_note = if temporary {
            " (temporary mode: not stored on provider server)"
        } else {
            ""
        };
        format!("Session saved{temp_note}. Continue with: vxc connect --resume {id}")
    } else if temporary {
        format!(
            "Local conversation saved (temporary mode: not stored on provider server). Continue with: vxc --resume {id}"
        )
    } else {
        format!("Session saved. Continue with: vxc --resume {id}")
    }
}

fn run_first_run_init(
    prefs: &Preferences,
    snippets_dir: &std::path::Path,
) -> std::result::Result<(), String> {
    if prefs
        .first_run_done()
        .map_err(|e| format!("Failed to read first-run flag: {e}"))?
    {
        return Ok(());
    }
    super::skills::seed_default_snippets(snippets_dir)?;
    prefs
        .set_first_run_done(true)
        .map_err(|e| format!("Failed to persist first-run flag: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod first_run_tests {
    use super::*;

    #[test]
    fn first_run_init_seeds_once_and_retries_after_failure() {
        let prefs_dir = tempfile::tempdir().unwrap();
        let snippets_dir = tempfile::tempdir().unwrap();
        let prefs = Preferences::open(prefs_dir.path()).unwrap();

        assert!(!prefs.first_run_done().unwrap());
        run_first_run_init(&prefs, snippets_dir.path()).unwrap();
        assert!(prefs.first_run_done().unwrap());

        let staged = snippets_dir.path().join("review-staged.md");
        let diff = snippets_dir.path().join("review-diff.md");
        assert!(staged.exists());
        assert!(diff.exists());

        // Deleting a default snippet must not trigger re-seeding on later runs.
        std::fs::remove_file(&diff).unwrap();
        run_first_run_init(&prefs, snippets_dir.path()).unwrap();
        assert!(!diff.exists());

        // Failure leaves `first_run_done` false so setup retries next launch.
        let fail_prefs_dir = tempfile::tempdir().unwrap();
        let fail_parent = tempfile::tempdir().unwrap();
        let blocker = fail_parent.path().join("not-a-dir");
        std::fs::write(&blocker, "x").unwrap();
        let fail_prefs = Preferences::open(fail_prefs_dir.path()).unwrap();
        assert!(run_first_run_init(&fail_prefs, &blocker).is_err());
        assert!(!fail_prefs.first_run_done().unwrap());
    }
}
