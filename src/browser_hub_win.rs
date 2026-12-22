//! Unified Windows 2-Tier Browser Hub (`vxc __browser-viewer`).
//!
//! A single native Win32 top-level window (one taskbar entry) with a 60px 2-tier tab header.
//! Chrome windows are **reparented into the Hub as borderless child windows** so every
//! account/worker lives inside one resizable window:
//! - **Row 1 (Accounts)**: switch between active provider accounts + `/browser` (`Click` or `Ctrl+1..9`)
//! - **Row 2 (Workers)**: lists every `Chrome_WidgetWin_1` window for the active account
//!   (`Click` or `Alt+1..9`)
//! - **Viewport**: the active `[Account × Worker]` Chrome window fills the client area below the
//!   header (native GPU, IME, clipboard); inactive windows are parked off-screen inside the Hub so
//!   they stay `document.visibilityState === "visible"` (`--disable-features=CalculateNativeWinOcclusion`).
//! - **Safe close**: closing the Hub or `/account hide` detaches every embedded Chrome window back to
//!   a cloaked top-level window and exits without restarting Chrome.
#![cfg(target_os = "windows")]

use std::cell::RefCell;
use std::env;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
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
    UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
    UI::Input::KeyboardAndMouse::{GetKeyState, SetFocus, VK_CONTROL, VK_MENU, VK_SHIFT},
    UI::WindowsAndMessaging::{
        AdjustWindowRectEx, CreateIconFromResourceEx, CreateWindowExW, DefWindowProcW,
        DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics, GetWindowThreadProcessId,
        KillTimer, LoadCursorW, PostQuitMessage, RegisterClassExW, SetForegroundWindow, SetTimer,
        SetWindowTextW, ShowWindow, TranslateMessage, CHILDID_SELF, CS_HREDRAW, CS_VREDRAW,
        EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, HICON, IDC_ARROW, LR_DEFAULTCOLOR, MSG,
        OBJID_WINDOW, SIZE_MINIMIZED, SM_CXICON, SM_CXSMICON, SM_CYICON, SM_CYSMICON, SW_SHOW,
        WINEVENT_OUTOFCONTEXT, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_PAINT, WM_SIZE,
        WM_SYSKEYDOWN, WM_TIMER, WNDCLASSEXW, WS_CLIPCHILDREN, WS_OVERLAPPEDWINDOW,
    },
};

use crate::browser_surface::{
    clear_hub_viewer_pid_if_matches_in, format_hub_account_tab, format_hub_title_for_entry,
    hub_account_tab_colors, hub_header_hit_test, hub_tab_width, ico_png_frame, list_hub_entries_in,
    take_hub_focus_request_in, take_hub_stop_request_in, truncate_tab_label, windows_cloak_hwnd,
    windows_detach_and_cloak_hwnd, windows_embed_hwnd, windows_is_top_level_chrome_window,
    windows_list_chrome_windows_in, write_hub_viewer_pid_in, BrowserDriverMode, BrowserHubEntry,
    BrowserHubTarget, HubHeaderClick, WinChromeWindow, HUB_ACCOUNT_BAR_HEIGHT,
    HUB_COLOR_ACCOUNT_BG, HUB_COLOR_BORDER, HUB_COLOR_TEXT_ACTIVE, HUB_COLOR_TEXT_INACTIVE,
    HUB_COLOR_WORKER_ACCENT, HUB_COLOR_WORKER_ACTIVE, HUB_COLOR_WORKER_BG,
    HUB_COLOR_WORKER_INACTIVE, HUB_HEADER_HEIGHT, HUB_ICON_ICO, VIEWER_SUBCOMMAND,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMER_POLL_ID: usize = 1;
const TIMER_POLL_MS: u32 = 120;

struct PollAction {
    keep_running: bool,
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
        .args(["--driver", entry.driver.as_str()])
        .args(["--width", &entry.width.to_string()])
        .args(["--height", &entry.height.to_string()]);
    if let Some(ref key) = entry.lease_key {
        cmd.args(["--lease-key", key]);
    }
    cmd.creation_flags(CREATE_NO_WINDOW)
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
    let mut driver = BrowserDriverMode::Cdp;
    let mut lease_key: Option<String> = None;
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
            "--driver" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    driver = BrowserDriverMode::parse(v)
                        .ok_or_else(|| format!("invalid --driver '{v}'"))?;
                }
            }
            "--lease-key" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    if !v.trim().is_empty() {
                        lease_key = Some(v.clone());
                    }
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

    if port == 0 && pid == 0 {
        return Err(format!("{VIEWER_SUBCOMMAND}: missing --port or --pid"));
    }
    if label.is_empty() {
        label = if port != 0 {
            format!("port-{port}")
        } else {
            format!("browser-{pid}")
        };
    }

    let seed = BrowserHubEntry {
        port,
        pid,
        label,
        xvfb_display: String::new(),
        width: width.max(320),
        height: height.max(240),
        driver,
        lease_key,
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
    last_refresh: Instant,
    empty_refresh_streak: u8,
    last_lease_owner: Option<crate::browser_surface::ControlOwner>,
}

thread_local! {
    static HUB_STATE: RefCell<Option<WinHubState>> = const { RefCell::new(None) };
}

impl WinHubState {
    fn parent(&self) -> isize {
        self.hwnd as isize
    }

    /// Top-level Chrome windows of `pid` plus those already embedded in this Hub.
    fn list_windows(&self, pid: u32) -> Vec<WinChromeWindow> {
        if pid == 0 {
            return Vec::new();
        }
        windows_list_chrome_windows_in(pid, Some(self.parent()))
    }

    /// Viewport (client coords) below the header.
    fn viewport(&self) -> (i32, i32, i32, i32) {
        (
            0,
            i32::from(HUB_HEADER_HEIGHT),
            i32::from(self.view_w),
            i32::from(self.view_h),
        )
    }

    /// Embeds `raw` but parks it off-screen (still "visible" to Chrome, clipped by the Hub).
    fn park(&self, raw: isize) {
        let (_x, y, w, h) = self.viewport();
        windows_embed_hwnd(raw, self.parent(), -(w + 64), y, w, h, false);
    }

    fn layout_active(&self) {
        if let Some(raw) = self.active_chrome_hwnd {
            let (x, y, w, h) = self.viewport();
            windows_embed_hwnd(raw, self.parent(), x, y, w, h, true);
        }
    }

    fn park_inactive_accounts(&self) {
        for (idx, entry) in self.entries.iter().enumerate() {
            if idx != self.active_account {
                for win in self.list_windows(entry.pid) {
                    self.park(win.hwnd);
                }
            }
        }
    }

    /// Detaches every embedded Chrome window back to a cloaked top-level window. Must run before
    /// the Hub window is destroyed so child Chrome windows are not destroyed with it.
    fn detach_all(&self) {
        for entry in &self.entries {
            for win in self.list_windows(entry.pid) {
                windows_detach_and_cloak_hwnd(win.hwnd);
            }
        }
    }

    fn update_title(&self) {
        if let Some(entry) = self.entries.get(self.active_account) {
            let title = format_hub_title_for_entry(entry, self.active_worker, self.workers.len());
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

    fn apply_active_selection(&mut self, activate_chrome: bool) {
        let Some(active_entry) = self.entries.get(self.active_account).cloned() else {
            return;
        };

        self.park_inactive_accounts();
        self.workers = self.list_windows(active_entry.pid);

        if self.workers.is_empty() {
            self.active_worker = 0;
            self.active_chrome_hwnd = None;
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
                self.park(win.hwnd);
            }
        }

        let (x, y, w, h) = self.viewport();
        if windows_embed_hwnd(target_hwnd, self.parent(), x, y, w, h, true) {
            self.active_chrome_hwnd = Some(target_hwnd);
            if activate_chrome {
                unsafe {
                    SetFocus(target_hwnd as HWND);
                }
            }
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

    fn on_resize(&mut self, client_w: u16, client_h: u16) {
        self.view_w = client_w.max(1);
        self.view_h = client_h.saturating_sub(HUB_HEADER_HEIGHT).max(1);
        self.layout_active();
        self.repaint();
    }

    fn on_poll_tick(&mut self) -> PollAction {
        let mut action = PollAction {
            keep_running: true,
            focus_hub: false,
        };

        if take_hub_stop_request_in(&self.home) {
            action.keep_running = false;
            return action;
        }

        let cur_owner = self
            .entries
            .get(self.active_account)
            .and_then(|e| e.lease_key.as_deref())
            .map(|k| crate::browser_surface::read_control_lease_in(&self.home, k).owner);
        if cur_owner != self.last_lease_owner {
            self.last_lease_owner = cur_owner;
            self.repaint();
        }

        if let Some(focus_target) = take_hub_focus_request_in(&self.home) {
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if !refreshed.is_empty() {
                    self.entries = refreshed;
                }
            }
            if let Some(idx) = self.entries.iter().position(|e| focus_target.matches(e)) {
                self.active_account = idx;
                self.active_worker = 0;
                self.apply_active_selection(true);
            }
            action.focus_hub = true;
        }

        if self.last_refresh.elapsed() >= Duration::from_millis(500) {
            self.last_refresh = Instant::now();
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if refreshed.is_empty() {
                    self.empty_refresh_streak = self.empty_refresh_streak.saturating_add(1);
                    if self.empty_refresh_streak >= 3 {
                        action.keep_running = false;
                    }
                    return action;
                }
                self.empty_refresh_streak = 0;
                let active_target =
                    self.entries
                        .get(self.active_account)
                        .map(|e| BrowserHubTarget {
                            port: e.port,
                            pid: e.pid,
                        });
                let ports_changed = refreshed.len() != self.entries.len()
                    || refreshed
                        .iter()
                        .zip(self.entries.iter())
                        .any(|(a, b)| a.port != b.port || a.pid != b.pid);
                if ports_changed {
                    self.entries = refreshed;
                    let still_same_active =
                        active_target.and_then(|t| self.entries.iter().position(|e| t.matches(e)));
                    if let Some(idx) = still_same_active {
                        self.active_account = idx;
                        // Pull newly added accounts into the Hub without stealing focus.
                        self.park_inactive_accounts();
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

            if let Some(pid) = self.entries.get(self.active_account).map(|e| e.pid) {
                if pid != 0 {
                    let latest = self.list_windows(pid);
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
                            // Active window still exists: quietly embed newly spawned workers
                            // (parked) without stealing focus from the user.
                            self.active_worker = pos;
                            for (idx, win) in self.workers.iter().enumerate() {
                                if idx != self.active_worker {
                                    self.park(win.hwnd);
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
            // Snap the active window back if Chrome moved/maximized itself inside the Hub.
            self.layout_active();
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
            let is_gui = entry.driver == BrowserDriverMode::Gui;
            let (bg, accent) = hub_account_tab_colors(entry.driver, is_active);
            fill_rect(hdc, x0, 0, x1 - 1, acc_h - 1, bg);
            fill_rect(hdc, x1 - 1, 0, x1, acc_h, HUB_COLOR_BORDER);
            if is_active || is_gui {
                let h = if is_active { 3 } else { 2 };
                fill_rect(hdc, x0, acc_h - h, x1 - 1, acc_h, accent);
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
                rgb_to_colorref(if is_active || is_gui {
                    HUB_COLOR_TEXT_ACTIVE
                } else {
                    HUB_COLOR_TEXT_INACTIVE
                }),
            );
            let max_chars = ((x1 - x0 - 16) / 7).max(4) as usize;
            let text = truncate_tab_label(
                &format_hub_account_tab(idx, &entry.label, entry.driver),
                max_chars,
            );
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

        // Right-side Control Lease badge / toggle chip (Ctrl+Shift+H or click)
        if let Some((lx, ly, lw, lh)) = crate::browser_surface::hub_lease_chip_rect(state.view_w) {
            let owner = state
                .entries
                .get(state.active_account)
                .and_then(|e| e.lease_key.as_deref())
                .map(|k| crate::browser_surface::read_control_lease_in(&state.home, k).owner)
                .unwrap_or(crate::browser_surface::ControlOwner::Agent);
            let (chip_bg, chip_accent, chip_fg) =
                crate::browser_surface::hub_lease_badge_colors(owner);
            fill_rect(
                hdc,
                lx as i32,
                ly as i32,
                (lx + lw) as i32,
                (ly + lh) as i32,
                chip_bg,
            );
            fill_rect(
                hdc,
                lx as i32,
                ly as i32,
                (lx + lw) as i32,
                (ly + 2) as i32,
                chip_accent,
            );
            let old_font = SelectObject(hdc, font_bold as _);
            SetTextColor(hdc, rgb_to_colorref(chip_fg));
            let mut wide = to_wide(crate::browser_surface::hub_lease_badge_text(owner));
            let mut text_rc = RECT {
                left: lx as i32 + 6,
                top: ly as i32,
                right: (lx + lw) as i32 - 4,
                bottom: (ly + lh) as i32,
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
                            HubHeaderClick::LeaseToggle => {
                                if let Some(ref key) = state
                                    .entries
                                    .get(state.active_account)
                                    .and_then(|e| e.lease_key.as_ref())
                                {
                                    let cur = crate::browser_surface::read_control_lease_in(
                                        &state.home,
                                        key,
                                    )
                                    .owner;
                                    let next = match cur {
                                        crate::browser_surface::ControlOwner::Human => {
                                            crate::browser_surface::ControlOwner::Agent
                                        }
                                        crate::browser_surface::ControlOwner::Agent => {
                                            crate::browser_surface::ControlOwner::Human
                                        }
                                    };
                                    let reason = (next
                                        == crate::browser_surface::ControlOwner::Human)
                                        .then_some("user claimed control in Browser Hub");
                                    crate::browser_surface::write_control_lease_in(
                                        &state.home,
                                        key,
                                        next,
                                        reason,
                                    );
                                    state.repaint();
                                }
                            }
                            HubHeaderClick::None => {}
                        }
                    }
                }
            });
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam as u32;
            let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
            let alt = GetKeyState(VK_MENU as i32) < 0;
            let shift = GetKeyState(VK_SHIFT as i32) < 0;
            if ctrl && shift && !alt && vk == u32::from(b'H') {
                HUB_STATE.with(|cell| {
                    if let Ok(guard) = cell.try_borrow() {
                        if let Some(state) = guard.as_ref() {
                            if let Some(ref key) = state
                                .entries
                                .get(state.active_account)
                                .and_then(|e| e.lease_key.as_ref())
                            {
                                crate::browser_surface::write_control_lease_in(
                                    &state.home,
                                    key,
                                    crate::browser_surface::ControlOwner::Agent,
                                    None,
                                );
                                state.repaint();
                            }
                        }
                    }
                });
                return 0;
            }
            if (b'1' as u32..=b'9' as u32).contains(&vk) {
                let idx = (vk - b'1' as u32) as usize;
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
        WM_SIZE => {
            if wparam as u32 != SIZE_MINIMIZED {
                let w = (lparam & 0xFFFF) as u16;
                let h = ((lparam >> 16) & 0xFFFF) as u16;
                HUB_STATE.with(|cell| {
                    if let Ok(mut guard) = cell.try_borrow_mut() {
                        if let Some(state) = guard.as_mut() {
                            state.on_resize(w, h);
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
                // Win32 calls that synchronously dispatch messages run *after* releasing the
                // RefCell borrow to prevent re-entrant BorrowMutError panics.
                if let Some(act) = action {
                    if !act.keep_running {
                        DestroyWindow(hwnd);
                    } else if act.focus_hub {
                        ShowWindow(hwnd, SW_SHOW);
                        SetForegroundWindow(hwnd);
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
            // Detach embedded Chrome windows before the system destroys our children.
            HUB_STATE.with(|cell| {
                if let Ok(guard) = cell.try_borrow() {
                    if let Some(state) = guard.as_ref() {
                        state.detach_all();
                    }
                }
            });
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Intercepts newly created/shown top-level `Chrome_WidgetWin_1` windows belonging to any
/// managed Hub account so they are cloaked before their first frame or taskbar button can flash,
/// then immediately parked or embedded into the Hub without waiting for the 500ms poll tick.
unsafe extern "system" fn hub_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_null() || id_object != OBJID_WINDOW || id_child != CHILDID_SELF as i32 {
        return;
    }
    let raw = hwnd as isize;
    if !windows_is_top_level_chrome_window(raw) {
        return;
    }
    let mut win_pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut win_pid);
    if win_pid == 0 {
        return;
    }

    let managed = HUB_STATE.with(|cell| {
        cell.try_borrow()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|s| {
                    let is_managed = s.entries.iter().any(|e| e.pid == win_pid);
                    let is_active_account = s
                        .entries
                        .get(s.active_account)
                        .is_some_and(|e| e.pid == win_pid);
                    (is_managed, is_active_account)
                })
            })
            .unwrap_or((false, false))
    });
    if !managed.0 {
        return;
    }

    // Cloak immediately outside the RefCell borrow to avoid re-entrant borrows.
    windows_cloak_hwnd(raw);

    if event == EVENT_OBJECT_SHOW {
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    if managed.1 && state.active_chrome_hwnd.is_none() {
                        state.apply_active_selection(false);
                    } else {
                        state.park(raw);
                        if managed.1 {
                            state.workers = state.list_windows(win_pid);
                            state.update_title();
                            state.repaint();
                        }
                    }
                }
            }
        });
    }
}

unsafe fn load_embedded_hicon(cx: i32, cy: i32) -> HICON {
    let target = cx.max(cy).max(16) as u32;
    let Some(png) = ico_png_frame(HUB_ICON_ICO, target) else {
        return std::ptr::null_mut();
    };
    CreateIconFromResourceEx(
        png.as_ptr(),
        png.len() as u32,
        1,
        0x0003_0000,
        cx,
        cy,
        LR_DEFAULTCOLOR,
    )
}

fn run_hub_loop(home: PathBuf, seed: BrowserHubEntry, discover_hub: bool) -> Result<(), String> {
    let mut entries = if discover_hub {
        list_hub_entries_in(&home)
    } else {
        Vec::new()
    };
    let seed_target = BrowserHubTarget {
        port: seed.port,
        pid: seed.pid,
    };
    if let Some(existing) = entries.iter_mut().find(|e| seed_target.matches(e)) {
        if seed.pid != 0 && existing.pid != seed.pid {
            existing.pid = seed.pid;
        }
        if existing.lease_key.is_none() && seed.lease_key.is_some() {
            existing.lease_key = seed.lease_key.clone();
        }
    } else {
        entries.push(seed.clone());
        entries.sort_by_key(|e| (e.port == 0, e.port, e.pid));
    }
    let active_account = entries
        .iter()
        .position(|e| seed_target.matches(e))
        .unwrap_or(0);

    let view_w = seed.width.clamp(320, 3840) as u16;
    let view_h = seed.height.clamp(240, 2160) as u16;

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("VolvoxCodeBrowserHubClass");
        let hicon_big =
            load_embedded_hicon(GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON));
        let hicon_small =
            load_embedded_hicon(GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(hub_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: hicon_big,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: CreateSolidBrush(rgb_to_colorref(HUB_COLOR_WORKER_BG)),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: hicon_small,
        };
        RegisterClassExW(&wc);

        // Create hidden first, embed Chrome, then show so the user never sees an empty Hub flash.
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: i32::from(view_w),
            bottom: i32::from(HUB_HEADER_HEIGHT) + i32::from(view_h),
        };
        AdjustWindowRectEx(&mut rc, style, 0, 0);
        let win_w = rc.right - rc.left;
        let win_h = rc.bottom - rc.top;

        let title = to_wide(&format_hub_title_for_entry(&entries[active_account], 0, 1));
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

        let initial_chrome = HUB_STATE.with(|cell| {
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
                last_refresh: Instant::now(),
                empty_refresh_streak: 0,
                last_lease_owner: None,
            };
            state.apply_active_selection(false);
            let active = state.active_chrome_hwnd;
            *cell.borrow_mut() = Some(state);
            active
        });

        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        if let Some(chrome_hwnd) = initial_chrome {
            SetFocus(chrome_hwnd as HWND);
        }

        let win_event_hook = SetWinEventHook(
            EVENT_OBJECT_CREATE,
            EVENT_OBJECT_SHOW,
            std::ptr::null_mut(),
            Some(hub_win_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );

        SetTimer(hwnd, TIMER_POLL_ID, TIMER_POLL_MS, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if !win_event_hook.is_null() {
            UnhookWinEvent(win_event_hook);
        }

        HUB_STATE.with(|cell| {
            cell.borrow_mut().take();
        });
    }

    Ok(())
}
