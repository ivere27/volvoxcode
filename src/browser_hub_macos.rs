//! Unified macOS 2-Tier Browser Hub (`vxc __browser-viewer`).
//!
//! Renders a lightweight native AppKit 60px docked 2-tier tab header bar (zero external GUI
//! crate dependencies, pure `libobjc` + `AppKit` FFI) and coordinates native Chrome windows
//! directly underneath without requiring Accessibility or Screen Recording permissions:
//! - **Row 1 (Accounts)**: switch between active provider accounts + `/browser`
//!   (`Click` or `Ctrl/Cmd+1..9`); inactive accounts are hidden via `NSRunningApplication.hide()`.
//! - **Row 2 (Workers)**: dynamically lists every open Chrome window for the active account via
//!   CDP (`Click` or `Alt+1..9`). All worker windows of the active account are stacked at identical
//!   docked bounds `(dock_x, dock_y, W, H)` via `Browser.setWindowBounds` and raised via
//!   `Target.activateTarget`, while staying `document.visibilityState === "visible"` via
//!   `--disable-features=CalculateNativeWinOcclusion`.
//! - **Safe close**: clicking `X` or running `/account hide` hides all managed accounts and exits
//!   the Hub without restarting Chrome.
#![cfg(target_os = "macos")]

use std::env;
use std::ffi::{c_void, CString};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::browser_host::{
    cdp_focus_target, cdp_set_windows_bounds_batch, list_cdp_windows, CdpWindowTab,
};
use crate::browser_surface::{
    clear_hub_viewer_pid_if_matches_in, format_hub_title, hub_header_hit_test, hub_tab_width,
    list_hub_entries_in, take_hub_focus_request_in, take_hub_stop_request_in, truncate_tab_label,
    write_hub_viewer_pid_in, BrowserHubEntry, HubHeaderClick, HUB_ACCOUNT_BAR_HEIGHT,
    HUB_COLOR_ACCOUNT_ACCENT, HUB_COLOR_ACCOUNT_ACTIVE, HUB_COLOR_ACCOUNT_BG,
    HUB_COLOR_ACCOUNT_INACTIVE, HUB_COLOR_BORDER, HUB_COLOR_TEXT_ACTIVE, HUB_COLOR_TEXT_INACTIVE,
    HUB_COLOR_WORKER_ACCENT, HUB_COLOR_WORKER_ACTIVE, HUB_COLOR_WORKER_BG,
    HUB_COLOR_WORKER_INACTIVE, HUB_HEADER_HEIGHT, VIEWER_SUBCOMMAND,
};

type Id = *mut c_void;
type Sel = *mut c_void;
type BoolObjC = i8;

const NO: BoolObjC = 0;
const YES: BoolObjC = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct NSPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct NSSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
struct NSRect {
    origin: NSPoint,
    size: NSSize,
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

#[link(name = "QuartzCore", kind = "framework")]
extern "C" {}

#[link(name = "objc")]
extern "C" {
    fn objc_getClass(name: *const i8) -> Id;
    fn sel_registerName(name: *const i8) -> Sel;
    fn objc_msgSend();
    #[cfg(target_arch = "x86_64")]
    fn objc_msgSend_stret();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

unsafe fn cls(name: &str) -> Id {
    let c = CString::new(name).unwrap();
    objc_getClass(c.as_ptr())
}

unsafe fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    sel_registerName(c.as_ptr())
}

unsafe fn msg0_id(obj: Id, s: &str) -> Id {
    let f: extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s))
}

unsafe fn msg0_void(obj: Id, s: &str) {
    let f: extern "C" fn(Id, Sel) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s));
}

unsafe fn msg0_bool(obj: Id, s: &str) -> bool {
    let f: extern "C" fn(Id, Sel) -> BoolObjC = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s)) != NO
}

unsafe fn msg0_u64(obj: Id, s: &str) -> u64 {
    let f: extern "C" fn(Id, Sel) -> u64 = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s))
}

unsafe fn msg0_point(obj: Id, s: &str) -> NSPoint {
    let f: extern "C" fn(Id, Sel) -> NSPoint = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s))
}

unsafe fn msg0_rect(obj: Id, s: &str) -> NSRect {
    #[cfg(target_arch = "x86_64")]
    {
        let mut out = NSRect {
            origin: NSPoint { x: 0.0, y: 0.0 },
            size: NSSize {
                width: 0.0,
                height: 0.0,
            },
        };
        let f: extern "C" fn(*mut NSRect, Id, Sel) =
            std::mem::transmute(objc_msgSend_stret as *const c_void);
        f(&mut out, obj, sel(s));
        out
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let f: extern "C" fn(Id, Sel) -> NSRect =
            std::mem::transmute(objc_msgSend as *const c_void);
        f(obj, sel(s))
    }
}

unsafe fn msg1_void_id(obj: Id, s: &str, a: Id) {
    let f: extern "C" fn(Id, Sel, Id) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a);
}

unsafe fn msg1_void_bool(obj: Id, s: &str, a: BoolObjC) {
    let f: extern "C" fn(Id, Sel, BoolObjC) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a);
}

unsafe fn msg1_void_i64(obj: Id, s: &str, a: i64) {
    let f: extern "C" fn(Id, Sel, i64) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a);
}

unsafe fn msg1_id_rect(obj: Id, s: &str, r: NSRect) -> Id {
    let f: extern "C" fn(Id, Sel, NSRect) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), r)
}

unsafe fn nsstring(text: &str) -> Id {
    let c = CString::new(text.replace('\0', "")).unwrap_or_else(|_| CString::new("").unwrap());
    let f: extern "C" fn(Id, Sel, *const i8) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(cls("NSString"), sel("stringWithUTF8String:"), c.as_ptr())
}

unsafe fn nsstring_to_rust(ns_str: Id) -> String {
    if ns_str.is_null() {
        return String::new();
    }
    let f: extern "C" fn(Id, Sel) -> *const i8 = std::mem::transmute(objc_msgSend as *const c_void);
    let ptr = f(ns_str, sel("UTF8String"));
    if ptr.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

unsafe fn nscolor_rgb(rgb: u32) -> Id {
    let r = ((rgb >> 16) & 0xFF) as f64 / 255.0;
    let g = ((rgb >> 8) & 0xFF) as f64 / 255.0;
    let b = (rgb & 0xFF) as f64 / 255.0;
    let f: extern "C" fn(Id, Sel, f64, f64, f64, f64) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(
        cls("NSColor"),
        sel("colorWithSRGBRed:green:blue:alpha:"),
        r,
        g,
        b,
        1.0,
    )
}

unsafe fn nsfont(size: f64, bold: bool) -> Id {
    let f: extern "C" fn(Id, Sel, f64) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
    let selector = if bold {
        "boldSystemFontOfSize:"
    } else {
        "systemFontOfSize:"
    };
    f(cls("NSFont"), sel(selector), size)
}

unsafe fn add_colored_box(parent: Id, x: f64, y: f64, w: f64, h: f64, rgb: u32) -> Id {
    let alloc = msg0_id(cls("NSView"), "alloc");
    let view = msg1_id_rect(
        alloc,
        "initWithFrame:",
        NSRect {
            origin: NSPoint { x, y },
            size: NSSize {
                width: w,
                height: h,
            },
        },
    );
    msg1_void_bool(view, "setWantsLayer:", YES);
    let layer = msg0_id(view, "layer");
    if !layer.is_null() {
        let color = nscolor_rgb(rgb);
        let cg_color = msg0_id(color, "CGColor");
        msg1_void_id(layer, "setBackgroundColor:", cg_color);
    }
    msg1_void_id(parent, "addSubview:", view);
    // Balance alloc/initWithFrame (+1) now that parent retains the subview.
    msg0_void(view, "release");
    view
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_label(parent: Id, x: f64, y: f64, w: f64, h: f64, text: &str, rgb: u32, bold: bool) {
    let alloc = msg0_id(cls("NSTextField"), "alloc");
    let field = msg1_id_rect(
        alloc,
        "initWithFrame:",
        NSRect {
            origin: NSPoint { x, y },
            size: NSSize {
                width: w,
                height: h,
            },
        },
    );
    msg1_void_id(field, "setStringValue:", nsstring(text));
    msg1_void_bool(field, "setBezeled:", NO);
    msg1_void_bool(field, "setDrawsBackground:", NO);
    msg1_void_bool(field, "setEditable:", NO);
    msg1_void_bool(field, "setSelectable:", NO);
    msg1_void_id(field, "setTextColor:", nscolor_rgb(rgb));
    msg1_void_id(field, "setFont:", nsfont(12.0, bold));
    // NSLineBreakByTruncatingTail = 4
    msg1_void_i64(field, "setLineBreakMode:", 4);
    msg1_void_id(parent, "addSubview:", field);
    // Balance alloc/initWithFrame (+1) now that parent retains the subview.
    msg0_void(field, "release");
}

/// Returns the height of the primary display (`NSScreen.screens[0]`), which defines the global
/// AppKit `(0, 0)` origin for multi-monitor coordinate conversion.
unsafe fn primary_screen_height() -> f64 {
    let screens = msg0_id(cls("NSScreen"), "screens");
    if !screens.is_null() && msg0_u64(screens, "count") > 0 {
        let obj_at: extern "C" fn(Id, Sel, u64) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let primary = obj_at(screens, sel("objectAtIndex:"), 0);
        if !primary.is_null() {
            return msg0_rect(primary, "frame").size.height.max(480.0);
        }
    }
    let screen = msg0_id(cls("NSScreen"), "mainScreen");
    if screen.is_null() {
        return 1080.0;
    }
    msg0_rect(screen, "frame").size.height.max(480.0)
}

/// Directly hides or unhides a Chrome process via AppKit `NSRunningApplication` without spawning
/// `osascript` subprocesses on the UI thread.
unsafe fn set_running_app_visible(pid: u32, visible: bool, activate: bool) {
    if pid == 0 {
        return;
    }
    let running_app_fn: extern "C" fn(Id, Sel, i32) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    let app = running_app_fn(
        cls("NSRunningApplication"),
        sel("runningApplicationWithProcessIdentifier:"),
        pid as i32,
    );
    if app.is_null() {
        return;
    }
    if visible {
        let _ = msg0_bool(app, "unhide");
        if activate {
            let activate_fn: extern "C" fn(Id, Sel, u64) -> BoolObjC =
                std::mem::transmute(objc_msgSend as *const c_void);
            // NSApplicationActivateAllWindows (1) | NSApplicationActivateIgnoringOtherApps (2)
            let _ = activate_fn(app, sel("activateWithOptions:"), 3);
        }
    } else {
        let _ = msg0_bool(app, "hide");
    }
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
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {VIEWER_SUBCOMMAND}: {e}"))?;
    let pid = child.id();
    let _ = std::thread::Builder::new()
        .name("reap-macos-hub".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(pid)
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

    let res = run_macos_hub(home.clone(), seed, discover_hub);

    if discover_hub {
        clear_hub_viewer_pid_if_matches_in(&home, my_pid);
        crate::browser_host::mark_all_hub_viewers_closed();
    } else {
        crate::browser_host::mark_viewer_closed(port);
    }
    res
}

struct MacHubState {
    home: PathBuf,
    discover_hub: bool,
    window: Id,
    content_view: Id,
    view_w: u16,
    view_h: u16,
    entries: Vec<BrowserHubEntry>,
    active_account: usize,
    workers: Vec<CdpWindowTab>,
    active_worker: usize,
    last_frame: NSRect,
    pending_bounds_sync: Option<Instant>,
    last_refresh: Instant,
}

impl MacHubState {
    unsafe fn dock_bounds_cdp(&self) -> (i32, i32, u32, u32) {
        let frame = msg0_rect(self.window, "frame");
        let primary_h = primary_screen_height();
        let left = frame.origin.x.round() as i32;
        // Global AppKit origin is primary screen bottom-left; CDP top is primary screen top-left.
        // Do not clamp to >= 0 so secondary monitors positioned above primary work accurately.
        let top = (primary_h - frame.origin.y).round() as i32;
        (left, top, u32::from(self.view_w), u32::from(self.view_h))
    }

    unsafe fn update_title(&self) {
        if let Some(entry) = self.entries.get(self.active_account) {
            let title = format_hub_title(&entry.label, self.active_worker, self.workers.len());
            msg1_void_id(self.window, "setTitle:", nsstring(&title));
        }
    }

    unsafe fn rebuild_header_views(&self) {
        let subviews = msg0_id(self.content_view, "subviews");
        let subviews_copy = msg0_id(subviews, "copy");
        let count = msg0_u64(subviews_copy, "count");
        let obj_at: extern "C" fn(Id, Sel, u64) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        for i in 0..count {
            let sub = obj_at(subviews_copy, sel("objectAtIndex:"), i);
            msg0_void(sub, "removeFromSuperview");
        }
        msg0_void(subviews_copy, "release");

        let w = f64::from(self.view_w);
        let acc_h = f64::from(HUB_ACCOUNT_BAR_HEIGHT);
        let wrk_h = f64::from(HUB_HEADER_HEIGHT - HUB_ACCOUNT_BAR_HEIGHT);

        // AppKit Y=0 is bottom: Row 2 is [0..wrk_h], Row 1 is [wrk_h..wrk_h+acc_h].
        add_colored_box(
            self.content_view,
            0.0,
            wrk_h,
            w,
            acc_h,
            HUB_COLOR_ACCOUNT_BG,
        );
        add_colored_box(self.content_view, 0.0, 0.0, w, wrk_h, HUB_COLOR_WORKER_BG);

        // Row 1: Accounts
        let acc_tab_w = f64::from(hub_tab_width(self.view_w, self.entries.len(), 110, 190));
        for (idx, entry) in self.entries.iter().enumerate() {
            let x0 = (idx as f64) * acc_tab_w;
            if x0 >= w {
                break;
            }
            let tw = acc_tab_w.min(w - x0);
            let is_active = idx == self.active_account;
            let bg = if is_active {
                HUB_COLOR_ACCOUNT_ACTIVE
            } else {
                HUB_COLOR_ACCOUNT_INACTIVE
            };
            add_colored_box(
                self.content_view,
                x0,
                wrk_h + 1.0,
                tw - 1.0,
                acc_h - 1.0,
                bg,
            );
            add_colored_box(
                self.content_view,
                x0 + tw - 1.0,
                wrk_h,
                1.0,
                acc_h,
                HUB_COLOR_BORDER,
            );
            if is_active {
                add_colored_box(
                    self.content_view,
                    x0,
                    wrk_h,
                    tw - 1.0,
                    3.0,
                    HUB_COLOR_ACCOUNT_ACCENT,
                );
            }
            let max_chars = ((tw - 16.0) / 7.0).max(4.0) as usize;
            let text = truncate_tab_label(&format!("{}: {}", idx + 1, entry.label), max_chars);
            add_label(
                self.content_view,
                x0 + 8.0,
                wrk_h + 6.0,
                (tw - 14.0).max(20.0),
                18.0,
                &text,
                if is_active {
                    HUB_COLOR_TEXT_ACTIVE
                } else {
                    HUB_COLOR_TEXT_INACTIVE
                },
                is_active,
            );
        }

        // Divider
        add_colored_box(self.content_view, 0.0, wrk_h, w, 1.0, HUB_COLOR_BORDER);

        // Row 2: Workers
        let worker_count = self.workers.len().max(1);
        let worker_tab_w = f64::from(hub_tab_width(self.view_w, worker_count, 84, 160));
        if self.workers.is_empty() {
            add_label(
                self.content_view,
                10.0,
                5.0,
                w - 20.0,
                18.0,
                "Waiting for Chrome window...",
                HUB_COLOR_TEXT_INACTIVE,
                false,
            );
        } else {
            for (idx, win) in self.workers.iter().enumerate() {
                let x0 = (idx as f64) * worker_tab_w;
                if x0 >= w {
                    break;
                }
                let tw = worker_tab_w.min(w - x0);
                let is_active = idx == self.active_worker;
                let bg = if is_active {
                    HUB_COLOR_WORKER_ACTIVE
                } else {
                    HUB_COLOR_WORKER_INACTIVE
                };
                add_colored_box(self.content_view, x0, 1.0, tw - 1.0, wrk_h - 1.0, bg);
                add_colored_box(
                    self.content_view,
                    x0 + tw - 1.0,
                    0.0,
                    1.0,
                    wrk_h,
                    HUB_COLOR_BORDER,
                );
                if is_active {
                    add_colored_box(
                        self.content_view,
                        x0,
                        0.0,
                        tw - 1.0,
                        3.0,
                        HUB_COLOR_WORKER_ACCENT,
                    );
                }
                let max_chars = ((tw - 14.0) / 7.0).max(4.0) as usize;
                let text = truncate_tab_label(&format!("{}: {}", idx + 1, win.label), max_chars);
                add_label(
                    self.content_view,
                    x0 + 8.0,
                    5.0,
                    (tw - 12.0).max(20.0),
                    17.0,
                    &text,
                    if is_active {
                        HUB_COLOR_TEXT_ACTIVE
                    } else {
                        HUB_COLOR_TEXT_INACTIVE
                    },
                    is_active,
                );
            }
        }
        add_colored_box(self.content_view, 0.0, 0.0, w, 1.0, HUB_COLOR_BORDER);
    }

    unsafe fn hide_all_managed(&self) {
        for entry in &self.entries {
            if entry.pid != 0 {
                set_running_app_visible(entry.pid, false, false);
            }
        }
    }

    unsafe fn apply_active_selection(&mut self, activate: bool) {
        let Some(active_entry) = self.entries.get(self.active_account).cloned() else {
            return;
        };

        // Hide inactive accounts directly via AppKit NSRunningApplication.hide()
        for (idx, entry) in self.entries.iter().enumerate() {
            if idx != self.active_account && entry.pid != 0 {
                set_running_app_visible(entry.pid, false, false);
            }
        }
        if active_entry.pid != 0 {
            set_running_app_visible(active_entry.pid, true, activate);
        }

        self.workers = list_cdp_windows(active_entry.port);
        if self.active_worker >= self.workers.len() {
            self.active_worker = 0;
        }

        // Stack all worker windows of the active account at identical docked bounds below the Hub
        // bar in a single batched CDP session so inactive workers stay `visible` yet covered.
        let (left, top, w, h) = self.dock_bounds_cdp();
        let ids: Vec<i64> = self.workers.iter().map(|win| win.window_id).collect();
        let _ = cdp_set_windows_bounds_batch(active_entry.port, &ids, left, top, w, h);
        if let Some(target) = self.workers.get(self.active_worker) {
            let _ = cdp_focus_target(active_entry.port, &target.target_id);
        }

        self.update_title();
        self.rebuild_header_views();
    }

    unsafe fn sync_workers_to_hub_bounds(&self) {
        let Some(active_entry) = self.entries.get(self.active_account) else {
            return;
        };
        let (left, top, w, h) = self.dock_bounds_cdp();
        let ids: Vec<i64> = self.workers.iter().map(|win| win.window_id).collect();
        let _ = cdp_set_windows_bounds_batch(active_entry.port, &ids, left, top, w, h);
    }

    unsafe fn select_account(&mut self, idx: usize) {
        if idx >= self.entries.len() || idx == self.active_account {
            return;
        }
        self.active_account = idx;
        self.active_worker = 0;
        self.apply_active_selection(true);
    }

    unsafe fn select_worker(&mut self, idx: usize) {
        if idx >= self.workers.len() || idx == self.active_worker {
            return;
        }
        self.active_worker = idx;
        if let Some(entry) = self.entries.get(self.active_account) {
            if let Some(target) = self.workers.get(self.active_worker) {
                let _ = cdp_focus_target(entry.port, &target.target_id);
            }
        }
        self.update_title();
        self.rebuild_header_views();
    }
}

fn run_macos_hub(home: PathBuf, seed: BrowserHubEntry, discover_hub: bool) -> Result<(), String> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(libc::SIGTERM, handle_stop_signal as *const () as usize);
        libc::signal(libc::SIGINT, handle_stop_signal as *const () as usize);
    }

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
        let pool = objc_autoreleasePoolPush();
        let app = msg0_id(cls("NSApplication"), "sharedApplication");
        // NSApplicationActivationPolicyAccessory = 1 (no extra Dock icon clutter)
        msg1_void_i64(app, "setActivationPolicy:", 1);
        // Required when pumping AppKit events manually via nextEventMatchingMask instead of [app run].
        msg0_void(app, "finishLaunching");

        let screen_h = primary_screen_height();
        let init_y = (screen_h - 120.0).max(100.0);
        let content_rect = NSRect {
            origin: NSPoint { x: 80.0, y: init_y },
            size: NSSize {
                width: f64::from(view_w),
                height: f64::from(HUB_HEADER_HEIGHT),
            },
        };
        // Titled (1) | Closable (2) — omit Miniaturizable (4) so close (`X`) consistently hides.
        let style_mask: u64 = 1 | 2;
        // NSBackingStoreBuffered = 2
        let backing: u64 = 2;
        let win_alloc = msg0_id(cls("NSWindow"), "alloc");
        let init_win: extern "C" fn(Id, Sel, NSRect, u64, u64, BoolObjC) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let window = init_win(
            win_alloc,
            sel("initWithContentRect:styleMask:backing:defer:"),
            content_rect,
            style_mask,
            backing,
            NO,
        );
        if window.is_null() {
            objc_autoreleasePoolPop(pool);
            return Err("NSWindow creation failed for macOS Browser Hub".into());
        }
        msg1_void_bool(window, "setReleasedWhenClosed:", NO);
        msg1_void_id(window, "makeKeyAndOrderFront:", std::ptr::null_mut());
        msg1_void_bool(app, "activateIgnoringOtherApps:", YES);

        let content_view = msg0_id(window, "contentView");
        let initial_frame = msg0_rect(window, "frame");

        let mut state = MacHubState {
            home,
            discover_hub,
            window,
            content_view,
            view_w,
            view_h,
            entries,
            active_account,
            workers: Vec::new(),
            active_worker: 0,
            last_frame: initial_frame,
            pending_bounds_sync: None,
            last_refresh: Instant::now(),
        };
        state.apply_active_selection(true);

        let default_mode = nsstring("kCFRunLoopDefaultMode");
        let date_cls = cls("NSDate");
        let date_with_interval: extern "C" fn(Id, Sel, f64) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let next_event_fn: extern "C" fn(Id, Sel, u64, Id, Id, BoolObjC) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);

        while !STOP_REQUESTED.load(Ordering::SeqCst) {
            let iter_pool = objc_autoreleasePoolPush();

            if !msg0_bool(state.window, "isVisible") || take_hub_stop_request_in(&state.home) {
                objc_autoreleasePoolPop(iter_pool);
                break;
            }

            let until = date_with_interval(date_cls, sel("dateWithTimeIntervalSinceNow:"), 0.04);
            let event = next_event_fn(
                app,
                sel("nextEventMatchingMask:untilDate:inMode:dequeue:"),
                u64::MAX,
                until,
                default_mode,
                YES,
            );
            if !event.is_null() {
                let ev_type = msg0_u64(event, "type");
                let mut handled = false;
                // NSEventTypeLeftMouseDown = 1
                if ev_type == 1 {
                    let ev_win = msg0_id(event, "window");
                    if ev_win == state.window {
                        let pt = msg0_point(event, "locationInWindow");
                        let y_top = (f64::from(HUB_HEADER_HEIGHT) - pt.y).floor() as i16;
                        match hub_header_hit_test(
                            pt.x.floor() as i16,
                            y_top,
                            state.view_w,
                            state.entries.len(),
                            state.workers.len(),
                        ) {
                            HubHeaderClick::Account(idx) => {
                                state.select_account(idx);
                                handled = true;
                            }
                            HubHeaderClick::Worker(idx) => {
                                state.select_worker(idx);
                                handled = true;
                            }
                            HubHeaderClick::None => {}
                        }
                    }
                } else if ev_type == 10 {
                    // NSEventTypeKeyDown = 10
                    let mods = msg0_u64(event, "modifierFlags");
                    let chars = nsstring_to_rust(msg0_id(event, "charactersIgnoringModifiers"));
                    if let Some(ch) = chars.chars().next() {
                        if ('1'..='9').contains(&ch) {
                            let idx = (ch as u8 - b'1') as usize;
                            // Control (1<<18) or Command (1<<20) => Account; Option/Alt (1<<19) => Worker
                            let is_ctrl_or_cmd = (mods & ((1 << 18) | (1 << 20))) != 0;
                            let is_alt = (mods & (1 << 19)) != 0;
                            if is_ctrl_or_cmd {
                                state.select_account(idx);
                                handled = true;
                            } else if is_alt {
                                state.select_worker(idx);
                                handled = true;
                            }
                        }
                    }
                }
                if !handled {
                    msg1_void_id(app, "sendEvent:", event);
                }
                msg0_void(app, "updateWindows");
            }

            // Debounce drag-move CDP bounds sync (80ms) to avoid blocking the UI thread per frame.
            let cur_frame = msg0_rect(state.window, "frame");
            if cur_frame != state.last_frame {
                state.last_frame = cur_frame;
                state.pending_bounds_sync = Some(Instant::now());
            } else if let Some(since) = state.pending_bounds_sync {
                if since.elapsed() >= Duration::from_millis(80) {
                    state.pending_bounds_sync = None;
                    state.sync_workers_to_hub_bounds();
                }
            }

            // Focus request from `/account view`
            if let Some(focus_port) = take_hub_focus_request_in(&state.home) {
                if state.discover_hub {
                    let refreshed = list_hub_entries_in(&state.home);
                    if !refreshed.is_empty() {
                        state.entries = refreshed;
                    }
                }
                if let Some(idx) = state.entries.iter().position(|e| e.port == focus_port) {
                    state.active_account = idx;
                    state.active_worker = 0;
                    state.apply_active_selection(true);
                }
                msg1_void_id(state.window, "makeKeyAndOrderFront:", std::ptr::null_mut());
            }

            // Periodic account & worker refresh (500ms)
            if state.last_refresh.elapsed() >= Duration::from_millis(500) {
                state.last_refresh = Instant::now();
                if state.discover_hub {
                    let refreshed = list_hub_entries_in(&state.home);
                    if refreshed.is_empty() {
                        objc_autoreleasePoolPop(iter_pool);
                        break;
                    }
                    let active_port = state.entries.get(state.active_account).map(|e| e.port);
                    let ports_changed = refreshed.len() != state.entries.len()
                        || refreshed
                            .iter()
                            .zip(state.entries.iter())
                            .any(|(a, b)| a.port != b.port || a.pid != b.pid);
                    if ports_changed {
                        state.entries = refreshed;
                        if let Some(idx) =
                            active_port.and_then(|p| state.entries.iter().position(|e| e.port == p))
                        {
                            state.active_account = idx;
                            for (i, entry) in state.entries.iter().enumerate() {
                                if i != state.active_account && entry.pid != 0 {
                                    set_running_app_visible(entry.pid, false, false);
                                }
                            }
                            state.update_title();
                            state.rebuild_header_views();
                        } else {
                            state.active_account = 0;
                            state.active_worker = 0;
                            state.apply_active_selection(false);
                        }
                        objc_autoreleasePoolPop(iter_pool);
                        continue;
                    } else if refreshed != state.entries {
                        state.entries = refreshed;
                        state.update_title();
                        state.rebuild_header_views();
                    }
                }
                if let Some(entry) = state.entries.get(state.active_account).cloned() {
                    let latest = list_cdp_windows(entry.port);
                    let wids_changed = latest.len() != state.workers.len()
                        || latest
                            .iter()
                            .zip(state.workers.iter())
                            .any(|(a, b)| a.window_id != b.window_id);
                    if wids_changed {
                        let prev_wid = state.workers.get(state.active_worker).map(|w| w.window_id);
                        let old_ids: std::collections::HashSet<i64> =
                            state.workers.iter().map(|w| w.window_id).collect();
                        state.workers = latest;
                        if let Some(pos) = prev_wid
                            .and_then(|wid| state.workers.iter().position(|w| w.window_id == wid))
                        {
                            // Active worker still exists: align newly opened worker windows at the
                            // docked bounds and keep the active worker on top without stealing OS focus.
                            state.active_worker = pos;
                            let new_ids: Vec<i64> = state
                                .workers
                                .iter()
                                .filter(|w| !old_ids.contains(&w.window_id))
                                .map(|w| w.window_id)
                                .collect();
                            if !new_ids.is_empty() {
                                let (left, top, w, h) = state.dock_bounds_cdp();
                                let _ = cdp_set_windows_bounds_batch(
                                    entry.port, &new_ids, left, top, w, h,
                                );
                                if let Some(active_tab) = state.workers.get(state.active_worker) {
                                    let _ = cdp_focus_target(entry.port, &active_tab.target_id);
                                }
                            }
                            state.update_title();
                            state.rebuild_header_views();
                        } else {
                            state.active_worker = 0;
                            state.apply_active_selection(false);
                        }
                    } else if latest != state.workers {
                        // Title-only change (e.g. SPA page title update): update header only.
                        state.workers = latest;
                        state.update_title();
                        state.rebuild_header_views();
                    }
                }
            }

            objc_autoreleasePoolPop(iter_pool);
        }

        state.hide_all_managed();
        msg0_void(state.window, "close");
        objc_autoreleasePoolPop(pool);
    }

    Ok(())
}
