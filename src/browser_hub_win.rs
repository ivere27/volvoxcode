//! Unified Windows 2-Tier Browser Hub (`vxc __browser-viewer`).
//!
//! Renders a lightweight native Win32 60px docked 2-tier tab header bar (zero external GUI
//! dependencies) and coordinates native Chrome windows directly underneath:
//! - **Row 1 (Accounts)**: switch between active provider accounts + `/browser` (`Click` or `Ctrl+1..9`)
//! - **Row 2 (Workers)**: dynamically lists every open `Chrome_WidgetWin_1` window for the active account
//!   (`Click` or `Alt+1..9`)
//! - **Viewport**: the single active `[Account × Worker]` Chrome window is uncloaked and docked directly
//!   below the header bar (`native GPU, native IME, native clipboard, zero pixel-copy overhead`);
//!   all inactive accounts and workers remain Win32-cloaked (`WS_EX_TOOLWINDOW | WS_EX_LAYERED alpha=0
//!   | WS_EX_TRANSPARENT`) while staying `document.visibilityState === "visible"` via
//!   `--disable-features=CalculateNativeWinOcclusion`.
//! - **Safe close**: clicking `X` or running `/account hide` re-cloaks all Chrome windows and exits
//!   the Hub without restarting Chrome.
#![cfg(target_os = "windows")]

use std::cell::RefCell;
use std::env;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{
        BeginPaint, CreateFontW, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect,
        InvalidateRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
        CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT,
        DT_SINGLELINE, DT_VCENTER, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, OUT_DEFAULT_PRECIS,
        PAINTSTRUCT, TRANSPARENT,
    },
    System::LibraryLoader::GetModuleHandleW,
    UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU},
    UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GetMessageW, GetWindowRect, IsIconic, KillTimer, LoadCursorW, PostQuitMessage,
        RegisterClassExW, SetForegroundWindow, SetTimer, SetWindowPos, SetWindowTextW, ShowWindow,
        TranslateMessage, CS_HREDRAW, CS_VREDRAW, HWND_TOP, IDC_ARROW, MSG, SWP_NOACTIVATE,
        SWP_NOSIZE, SWP_NOZORDER, SW_SHOW, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN,
        WM_MOVE, WM_PAINT, WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WS_CAPTION, WS_OVERLAPPED,
        WS_SYSMENU, WS_VISIBLE,
    },
};

use crate::browser_surface::{
    clear_hub_viewer_pid_if_matches_in, format_hub_title, hub_header_hit_test, hub_tab_width,
    list_hub_entries_in, take_hub_focus_request_in, take_hub_stop_request_in, truncate_tab_label,
    windows_cloak_hwnd, windows_get_hwnd_rect, windows_list_chrome_windows,
    windows_uncloak_and_dock_hwnd, write_hub_viewer_pid_in, BrowserHubEntry, HubHeaderClick,
    WinChromeWindow, HUB_ACCOUNT_BAR_HEIGHT, HUB_COLOR_ACCOUNT_ACCENT, HUB_COLOR_ACCOUNT_ACTIVE,
    HUB_COLOR_ACCOUNT_BG, HUB_COLOR_ACCOUNT_INACTIVE, HUB_COLOR_BORDER, HUB_COLOR_TEXT_ACTIVE,
    HUB_COLOR_TEXT_INACTIVE, HUB_COLOR_WORKER_ACCENT, HUB_COLOR_WORKER_ACTIVE, HUB_COLOR_WORKER_BG,
    HUB_COLOR_WORKER_INACTIVE, HUB_HEADER_HEIGHT, VIEWER_SUBCOMMAND,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMER_POLL_ID: usize = 1;
const TIMER_POLL_MS: u32 = 120;

static SYNCING_MOVE: AtomicBool = AtomicBool::new(false);

struct PollAction {
    keep_running: bool,
    move_hub_to: Option<(i32, i32)>,
    focus_hub: bool,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Converts 0xRRGGBB into Win32 GDI `COLORREF` (0x00BBGGRR).
fn rgb_to_colorref(rgb: u32) -> u32 {
    let r = (rgb >> 16) & 0xFF;
    let g = (rgb >> 8) & 0xFF;
    let b = rgb & 0xFF;
    (b << 16) | (g << 8) | r
}

/// Spawns the singleton `vxc __browser-viewer` Hub focused on `entry`.
pub fn spawn_viewer(entry: &BrowserHubEntry) -> Result<u32, String> {
    let exe = env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(VIEWER_SUBCOMMAND)
        .args(["--port", &entry.port.to_string()])
        .args(["--pid", &entry.pid.to_string()])
        .args(["--label", &entry.label])
        .args(["--width", &entry.width.to_string()])
        .args(["--height", &entry.height.to_string()])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {VIEWER_SUBCOMMAND}: {e}"))?;
    Ok(child.id())
}

pub fn run_viewer_cli(args: &[String]) -> Result<(), String> {
    let mut port: u16 = 0;
    let mut pid: u32 = 0;
    let mut label = String::new();
    let mut width: u32 = 1280;
    let mut height: u32 = 900;
    let mut discover_hub = true;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--port" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    port = v.parse().map_err(|_| format!("invalid --port '{v}'"))?;
                }
            }
            "--pid" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    pid = v.parse().map_err(|_| format!("invalid --pid '{v}'"))?;
                }
            }
            "--label" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    label = v.clone();
                }
            }
            "--width" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    width = v.parse().map_err(|_| format!("invalid --width '{v}'"))?;
                }
            }
            "--height" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    height = v.parse().map_err(|_| format!("invalid --height '{v}'"))?;
                }
            }
            "--standalone" => {
                discover_hub = false;
            }
            "--xvfb-display" => {
                i += 1;
            }
            other => {
                return Err(format!("unknown {VIEWER_SUBCOMMAND} argument: {other}"));
            }
        }
        i += 1;
    }

    if port == 0 {
        return Err(format!("{VIEWER_SUBCOMMAND}: missing --port"));
    }
    if label.is_empty() {
        label = format!("port-{port}");
    }

    let seed = BrowserHubEntry {
        port,
        pid,
        label,
        xvfb_display: String::new(),
        width: width.max(320),
        height: height.max(240),
    };

    let home = crate::browser_host::volvoxcode_home();
    let my_pid = std::process::id();
    if discover_hub {
        write_hub_viewer_pid_in(&home, my_pid);
    }

    let res = run_hub_loop(home.clone(), seed, discover_hub);

    if discover_hub {
        clear_hub_viewer_pid_if_matches_in(&home, my_pid);
        crate::browser_host::mark_all_hub_viewers_closed();
    } else {
        crate::browser_host::mark_viewer_closed(port);
    }
    res
}

struct WinHubState {
    home: PathBuf,
    discover_hub: bool,
    hwnd: HWND,
    view_w: u16,
    view_h: u16,
    entries: Vec<BrowserHubEntry>,
    active_account: usize,
    workers: Vec<WinChromeWindow>,
    active_worker: usize,
    active_chrome_hwnd: Option<isize>,
    last_docked_chrome_rect: Option<(i32, i32, i32, i32)>,
    last_refresh: Instant,
}

thread_local! {
    static HUB_STATE: RefCell<Option<WinHubState>> = const { RefCell::new(None) };
}

impl WinHubState {
    fn hub_outer_rect(&self) -> (i32, i32, i32, i32) {
        let mut rc: RECT = unsafe { std::mem::zeroed() };
        unsafe {
            GetWindowRect(self.hwnd, &mut rc);
        }
        (rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top)
    }

    fn dock_origin(&self) -> (i32, i32) {
        let (x, y, _w, h) = self.hub_outer_rect();
        (x, y + h)
    }

    fn update_title(&self) {
        if let Some(entry) = self.entries.get(self.active_account) {
            let title = format_hub_title(&entry.label, self.active_worker, self.workers.len());
            let wide = to_wide(&title);
            unsafe {
                SetWindowTextW(self.hwnd, wide.as_ptr());
            }
        }
    }

    fn repaint(&self) {
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    fn cloak_all_managed(&self) {
        for entry in &self.entries {
            if entry.pid == 0 {
                continue;
            }
            for win in windows_list_chrome_windows(entry.pid) {
                windows_cloak_hwnd(win.hwnd);
            }
        }
    }

    fn apply_active_selection(&mut self, activate_chrome: bool) {
        let Some(active_entry) = self.entries.get(self.active_account).cloned() else {
            return;
        };

        // Cloak all inactive accounts so only the active account's selected worker is visible.
        for (idx, entry) in self.entries.iter().enumerate() {
            if idx != self.active_account && entry.pid != 0 {
                for win in windows_list_chrome_windows(entry.pid) {
                    windows_cloak_hwnd(win.hwnd);
                }
            }
        }

        self.workers = if active_entry.pid != 0 {
            windows_list_chrome_windows(active_entry.pid)
        } else {
            Vec::new()
        };

        if self.workers.is_empty() {
            self.active_worker = 0;
            self.active_chrome_hwnd = None;
            self.last_docked_chrome_rect = None;
            self.update_title();
            self.repaint();
            return;
        }

        if self.active_worker >= self.workers.len() {
            self.active_worker = 0;
        }

        let target_hwnd = self.workers[self.active_worker].hwnd;
        for (idx, win) in self.workers.iter().enumerate() {
            if idx != self.active_worker {
                windows_cloak_hwnd(win.hwnd);
            }
        }

        let (dock_x, dock_y) = self.dock_origin();
        let w = i32::from(self.view_w);
        let h = i32::from(self.view_h);
        if windows_uncloak_and_dock_hwnd(target_hwnd, dock_x, dock_y, w, h, activate_chrome) {
            self.active_chrome_hwnd = Some(target_hwnd);
            self.last_docked_chrome_rect = windows_get_hwnd_rect(target_hwnd);
        }
        self.update_title();
        self.repaint();
    }

    fn select_account(&mut self, idx: usize) {
        if idx >= self.entries.len() || idx == self.active_account {
            return;
        }
        self.active_account = idx;
        self.active_worker = 0;
        self.apply_active_selection(true);
    }

    fn select_worker(&mut self, idx: usize) {
        if idx >= self.workers.len() || idx == self.active_worker {
            return;
        }
        self.active_worker = idx;
        self.apply_active_selection(true);
    }

    fn sync_chrome_to_hub(&mut self) {
        if SYNCING_MOVE.load(Ordering::SeqCst) || unsafe { IsIconic(self.hwnd) != 0 } {
            return;
        }
        let Some(chrome_hwnd) = self.active_chrome_hwnd else {
            return;
        };
        let (dock_x, dock_y) = self.dock_origin();
        let w = i32::from(self.view_w);
        let h = i32::from(self.view_h);
        SYNCING_MOVE.store(true, Ordering::SeqCst);
        windows_uncloak_and_dock_hwnd(chrome_hwnd, dock_x, dock_y, w, h, false);
        self.last_docked_chrome_rect = windows_get_hwnd_rect(chrome_hwnd);
        SYNCING_MOVE.store(false, Ordering::SeqCst);
    }

    fn compute_hub_move_if_chrome_dragged(&mut self) -> Option<(i32, i32)> {
        if SYNCING_MOVE.load(Ordering::SeqCst) || unsafe { IsIconic(self.hwnd) != 0 } {
            return None;
        }
        let chrome_hwnd = self.active_chrome_hwnd?;
        let cur_rect = windows_get_hwnd_rect(chrome_hwnd)?;
        if Some(cur_rect) != self.last_docked_chrome_rect {
            let (_hx, _hy, _hw, hub_h) = self.hub_outer_rect();
            let new_hub_x = cur_rect.0;
            // Allow negative Y on multi-monitor setups where a secondary monitor sits above primary.
            let new_hub_y = cur_rect.1 - hub_h;
            self.last_docked_chrome_rect = Some(cur_rect);
            return Some((new_hub_x, new_hub_y));
        }
        None
    }

    fn on_poll_tick(&mut self) -> PollAction {
        let mut action = PollAction {
            keep_running: true,
            move_hub_to: None,
            focus_hub: false,
        };

        if take_hub_stop_request_in(&self.home) {
            action.keep_running = false;
            return action;
        }

        if let Some(focus_port) = take_hub_focus_request_in(&self.home) {
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if !refreshed.is_empty() {
                    self.entries = refreshed;
                }
            }
            if let Some(idx) = self.entries.iter().position(|e| e.port == focus_port) {
                self.active_account = idx;
                self.active_worker = 0;
                self.apply_active_selection(true);
            }
            action.focus_hub = true;
        }

        action.move_hub_to = self.compute_hub_move_if_chrome_dragged();

        if self.last_refresh.elapsed() >= Duration::from_millis(500) {
            self.last_refresh = Instant::now();
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if refreshed.is_empty() {
                    action.keep_running = false;
                    return action;
                }
                let active_port = self.entries.get(self.active_account).map(|e| e.port);
                let ports_changed = refreshed.len() != self.entries.len()
                    || refreshed
                        .iter()
                        .zip(self.entries.iter())
                        .any(|(a, b)| a.port != b.port || a.pid != b.pid);
                if ports_changed {
                    self.entries = refreshed;
                    let still_same_active =
                        active_port.and_then(|p| self.entries.iter().position(|e| e.port == p));
                    if let Some(idx) = still_same_active {
                        self.active_account = idx;
                        // Cloak any newly added inactive accounts without stealing focus or re-docking.
                        for (i, entry) in self.entries.iter().enumerate() {
                            if i != self.active_account && entry.pid != 0 {
                                for win in windows_list_chrome_windows(entry.pid) {
                                    windows_cloak_hwnd(win.hwnd);
                                }
                            }
                        }
                        self.update_title();
                        self.repaint();
                    } else {
                        self.active_account = 0;
                        self.active_worker = 0;
                        self.apply_active_selection(false);
                    }
                    return action;
                } else if refreshed != self.entries {
                    self.entries = refreshed;
                    self.update_title();
                    self.repaint();
                }
            }

            if let Some(entry) = self.entries.get(self.active_account) {
                if entry.pid != 0 {
                    let latest = windows_list_chrome_windows(entry.pid);
                    let hwnds_changed = latest.len() != self.workers.len()
                        || latest
                            .iter()
                            .zip(self.workers.iter())
                            .any(|(a, b)| a.hwnd != b.hwnd);
                    if hwnds_changed {
                        let prev_hwnd = self.active_chrome_hwnd;
                        self.workers = latest;
                        if let Some(pos) =
                            prev_hwnd.and_then(|ph| self.workers.iter().position(|w| w.hwnd == ph))
                        {
                            // Active window still exists: quietly cloak newly spawned background
                            // workers without re-docking or stealing focus from the user.
                            self.active_worker = pos;
                            for (idx, win) in self.workers.iter().enumerate() {
                                if idx != self.active_worker {
                                    windows_cloak_hwnd(win.hwnd);
                                }
                            }
                            self.update_title();
                            self.repaint();
                        } else {
                            self.active_worker = 0;
                            self.apply_active_selection(false);
                        }
                    } else if latest != self.workers {
                        // Title-only change (e.g. SPA page title update): repaint header only.
                        self.workers = latest;
                        self.update_title();
                        self.repaint();
                    }
                }
            }
        }

        action
    }
}

fn paint_header(hwnd: HWND, state: &WinHubState) {
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_null() {
            return;
        }

        let w = i32::from(state.view_w);
        let acc_h = i32::from(HUB_ACCOUNT_BAR_HEIGHT);
        let total_h = i32::from(HUB_HEADER_HEIGHT);

        let fill_rect = |hdc, l, t, r, b, color_rgb: u32| {
            let brush = CreateSolidBrush(rgb_to_colorref(color_rgb));
            let rc = RECT {
                left: l,
                top: t,
                right: r,
                bottom: b,
            };
            FillRect(hdc, &rc, brush);
            DeleteObject(brush as _);
        };

        // Row 1 & Row 2 backgrounds
        fill_rect(hdc, 0, 0, w, acc_h, HUB_COLOR_ACCOUNT_BG);
        fill_rect(hdc, 0, acc_h, w, total_h, HUB_COLOR_WORKER_BG);

        let font_regular = CreateFontW(
            -13,
            0,
            0,
            0,
            FW_NORMAL as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_SWISS) as u32,
            to_wide("Segoe UI").as_ptr(),
        );
        let font_bold = CreateFontW(
            -13,
            0,
            0,
            0,
            FW_SEMIBOLD as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32,
            CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32,
            (DEFAULT_PITCH | FF_SWISS) as u32,
            to_wide("Segoe UI").as_ptr(),
        );
        SetBkMode(hdc, TRANSPARENT as i32);

        // Row 1: Accounts
        let acc_tab_w = i32::from(hub_tab_width(state.view_w, state.entries.len(), 110, 190));
        for (idx, entry) in state.entries.iter().enumerate() {
            let x0 = (idx as i32) * acc_tab_w;
            if x0 >= w {
                break;
            }
            let x1 = (x0 + acc_tab_w).min(w);
            let is_active = idx == state.active_account;
            let bg = if is_active {
                HUB_COLOR_ACCOUNT_ACTIVE
            } else {
                HUB_COLOR_ACCOUNT_INACTIVE
            };
            fill_rect(hdc, x0, 0, x1 - 1, acc_h - 1, bg);
            fill_rect(hdc, x1 - 1, 0, x1, acc_h, HUB_COLOR_BORDER);
            if is_active {
                fill_rect(hdc, x0, acc_h - 3, x1 - 1, acc_h, HUB_COLOR_ACCOUNT_ACCENT);
            }

            let old_font = SelectObject(
                hdc,
                if is_active {
                    font_bold as _
                } else {
                    font_regular as _
                },
            );
            SetTextColor(
                hdc,
                rgb_to_colorref(if is_active {
                    HUB_COLOR_TEXT_ACTIVE
                } else {
                    HUB_COLOR_TEXT_INACTIVE
                }),
            );
            let max_chars = ((x1 - x0 - 16) / 7).max(4) as usize;
            let text = truncate_tab_label(&format!("{}: {}", idx + 1, entry.label), max_chars);
            let mut wide = to_wide(&text);
            let mut text_rc = RECT {
                left: x0 + 10,
                top: 0,
                right: x1 - 6,
                bottom: acc_h - 2,
            };
            DrawTextW(
                hdc,
                wide.as_mut_ptr(),
                (wide.len() - 1) as i32,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            SelectObject(hdc, old_font);
        }

        // Divider between Row 1 and Row 2
        fill_rect(hdc, 0, acc_h - 1, w, acc_h, HUB_COLOR_BORDER);

        // Row 2: Workers / Windows
        let worker_count = state.workers.len().max(1);
        let worker_tab_w = i32::from(hub_tab_width(state.view_w, worker_count, 84, 160));
        if state.workers.is_empty() {
            let old_font = SelectObject(hdc, font_regular as _);
            SetTextColor(hdc, rgb_to_colorref(HUB_COLOR_TEXT_INACTIVE));
            let mut wide = to_wide("Waiting for Chrome window...");
            let mut text_rc = RECT {
                left: 10,
                top: acc_h,
                right: w - 10,
                bottom: total_h,
            };
            DrawTextW(
                hdc,
                wide.as_mut_ptr(),
                (wide.len() - 1) as i32,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            );
            SelectObject(hdc, old_font);
        } else {
            for (idx, win) in state.workers.iter().enumerate() {
                let x0 = (idx as i32) * worker_tab_w;
                if x0 >= w {
                    break;
                }
                let x1 = (x0 + worker_tab_w).min(w);
                let is_active = idx == state.active_worker;
                let bg = if is_active {
                    HUB_COLOR_WORKER_ACTIVE
                } else {
                    HUB_COLOR_WORKER_INACTIVE
                };
                fill_rect(hdc, x0, acc_h, x1 - 1, total_h - 1, bg);
                fill_rect(hdc, x1 - 1, acc_h, x1, total_h, HUB_COLOR_BORDER);
                if is_active {
                    fill_rect(
                        hdc,
                        x0,
                        total_h - 3,
                        x1 - 1,
                        total_h,
                        HUB_COLOR_WORKER_ACCENT,
                    );
                }

                let old_font = SelectObject(
                    hdc,
                    if is_active {
                        font_bold as _
                    } else {
                        font_regular as _
                    },
                );
                SetTextColor(
                    hdc,
                    rgb_to_colorref(if is_active {
                        HUB_COLOR_TEXT_ACTIVE
                    } else {
                        HUB_COLOR_TEXT_INACTIVE
                    }),
                );
                let max_chars = ((x1 - x0 - 16) / 7).max(4) as usize;
                let text = truncate_tab_label(&format!("{}: {}", idx + 1, win.label), max_chars);
                let mut wide = to_wide(&text);
                let mut text_rc = RECT {
                    left: x0 + 8,
                    top: acc_h,
                    right: x1 - 6,
                    bottom: total_h - 2,
                };
                DrawTextW(
                    hdc,
                    wide.as_mut_ptr(),
                    (wide.len() - 1) as i32,
                    &mut text_rc,
                    DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                SelectObject(hdc, old_font);
            }
        }

        // Bottom border
        fill_rect(hdc, 0, total_h - 1, w, total_h, HUB_COLOR_BORDER);

        DeleteObject(font_regular as _);
        DeleteObject(font_bold as _);
        EndPaint(hwnd, &ps);
    }
}

unsafe extern "system" fn hub_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            HUB_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        paint_header(hwnd, state);
                    }
                }
            });
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16;
            let y = ((lparam >> 16) & 0xFFFF) as i16;
            HUB_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(state) = guard.as_mut() {
                        match hub_header_hit_test(
                            x,
                            y,
                            state.view_w,
                            state.entries.len(),
                            state.workers.len(),
                        ) {
                            HubHeaderClick::Account(idx) => state.select_account(idx),
                            HubHeaderClick::Worker(idx) => state.select_worker(idx),
                            HubHeaderClick::None => {}
                        }
                    }
                }
            });
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u32;
            if (b'1' as u32..=b'9' as u32).contains(&vk) {
                let idx = (vk - b'1' as u32) as usize;
                let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
                let alt = GetKeyState(VK_MENU as i32) < 0;
                HUB_STATE.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        if let Some(state) = guard.as_mut() {
                            if ctrl {
                                state.select_account(idx);
                            } else if alt {
                                state.select_worker(idx);
                            }
                        }
                    }
                });
                return 0;
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOVE => {
            if !SYNCING_MOVE.load(Ordering::SeqCst) {
                HUB_STATE.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        if let Some(state) = guard.as_mut() {
                            state.sync_chrome_to_hub();
                        }
                    }
                });
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_POLL_ID {
                let action = HUB_STATE.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        guard.as_mut().map(|s| s.on_poll_tick())
                    } else {
                        None
                    }
                });
                // Execute Win32 calls that synchronously dispatch WM_MOVE/WM_PAINT *after*
                // releasing the RefCell borrow to prevent re-entrant BorrowMutError panics.
                if let Some(act) = action {
                    if !act.keep_running {
                        DestroyWindow(hwnd);
                    } else {
                        if let Some((nx, ny)) = act.move_hub_to {
                            SYNCING_MOVE.store(true, Ordering::SeqCst);
                            SetWindowPos(
                                hwnd,
                                HWND_TOP,
                                nx,
                                ny,
                                0,
                                0,
                                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                            );
                            SYNCING_MOVE.store(false, Ordering::SeqCst);
                        }
                        if act.focus_hub {
                            ShowWindow(hwnd, SW_SHOW);
                            SetForegroundWindow(hwnd);
                        }
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_POLL_ID);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_hub_loop(home: PathBuf, seed: BrowserHubEntry, discover_hub: bool) -> Result<(), String> {
    let mut entries = if discover_hub {
        list_hub_entries_in(&home)
    } else {
        Vec::new()
    };
    if !entries.iter().any(|e| e.port == seed.port) {
        entries.push(seed.clone());
        entries.sort_by_key(|e| e.port);
    }
    let active_account = entries
        .iter()
        .position(|e| e.port == seed.port)
        .unwrap_or(0);

    let view_w = seed.width.clamp(320, 3840) as u16;
    let view_h = seed.height.clamp(240, 2160) as u16;

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("VolvoxCodeBrowserHubClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(hub_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };
        RegisterClassExW(&wc);

        let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: i32::from(view_w),
            bottom: i32::from(HUB_HEADER_HEIGHT),
        };
        AdjustWindowRectEx(&mut rc, style, 0, 0);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        let title = to_wide(&format_hub_title(&entries[active_account].label, 0, 1));
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            80,
            40,
            win_w,
            win_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW failed for Windows Browser Hub".into());
        }

        HUB_STATE.with(|cell| {
            let mut state = WinHubState {
                home,
                discover_hub,
                hwnd,
                view_w,
                view_h,
                entries,
                active_account,
                workers: Vec::new(),
                active_worker: 0,
                active_chrome_hwnd: None,
                last_docked_chrome_rect: None,
                last_refresh: Instant::now(),
            };
            state.apply_active_selection(true);
            *cell.borrow_mut() = Some(state);
        });

        SetTimer(hwnd, TIMER_POLL_ID, TIMER_POLL_MS, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        HUB_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().take() {
                state.cloak_all_managed();
            }
        });
    }

    Ok(())
}
