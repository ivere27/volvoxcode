//! Unified macOS 2-Tier Native-Docking Browser Hub (`vxc __browser-viewer`).
//!
//! Renders a compact 60px-tall native AppKit 2-tier tab header window (`NSWindow`, zero external
//! GUI crate dependencies, pure `libobjc` + `AppKit` + `QuartzCore` FFI) docked directly above
//! the active native Chrome window:
//! - **Row 1 (Accounts)**: switch between active provider accounts + `/browser`
//!   (`Click` or `Ctrl/Cmd+1..9`).
//! - **Row 2 (Workers)**: dynamically lists every open Chrome window for the active account via
//!   browser-level CDP (`Click` or `Alt+1..9`).
//! - **Native Chrome Viewport**: all open worker windows of the active account are stacked flush
//!   beneath the header via `Browser.setWindowBounds` (100% native GPU, IME, clipboard, and zero
//!   page-level CDP/screencast/input-emulation footprint). Inactive accounts stay hidden via
//!   `NSRunningApplication.hide()` while remaining `document.visibilityState === "visible"`
//!   (`--disable-features=CalculateNativeWinOcclusion`).
//! - **Bidirectional sync**: moving/resizing the header moves/resizes all docked Chrome windows
//!   beneath it; moving or resizing Chrome pulls the header along without requiring macOS
//!   Accessibility permissions.
//! - **Safe close**: clicking `X`, `Cmd+Q`, `/account hide`, or `SIGTERM` hides all managed
//!   Chrome apps without restarting them and exits the Hub.
#![cfg(target_os = "macos")]

use std::cell::RefCell;
use std::env;
use std::ffi::{c_void, CStr, CString};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::browser_host::{
    fetch_version, list_cdp_windows, ws_path_from_url, CdpClient, CdpWindowTab,
};
use crate::browser_surface::{
    clear_hub_viewer_pid_if_matches_in, format_hub_account_tab, format_hub_title_for_entry,
    hub_account_tab_colors, hub_header_hit_test, hub_lease_badge_colors, hub_lease_badge_text,
    hub_lease_chip_rect, hub_tab_width, list_hub_entries_in, read_control_lease_in,
    take_hub_focus_request_in, take_hub_stop_request_in, truncate_tab_label,
    write_control_lease_in, write_hub_viewer_pid_in, BrowserDriverMode, BrowserHubEntry,
    BrowserHubTarget, ControlOwner, HubHeaderClick, HUB_ACCOUNT_BAR_HEIGHT, HUB_COLOR_ACCOUNT_BG,
    HUB_COLOR_BORDER, HUB_COLOR_TEXT_ACTIVE, HUB_COLOR_TEXT_INACTIVE, HUB_COLOR_WORKER_ACCENT,
    HUB_COLOR_WORKER_ACTIVE, HUB_COLOR_WORKER_BG, HUB_COLOR_WORKER_INACTIVE, HUB_HEADER_HEIGHT,
    HUB_ICON_ICNS, VIEWER_SUBCOMMAND,
};

type Id = *mut c_void;
type Sel = *mut c_void;
type BoolObjC = i8;

const NO: BoolObjC = 0;
const YES: BoolObjC = 1;

const MOD_SHIFT: u64 = 1 << 17;
const MOD_CONTROL: u64 = 1 << 18;
const MOD_OPTION: u64 = 1 << 19;
const MOD_COMMAND: u64 = 1 << 20;

const MIN_HUB_WIDTH: i32 = 320;
const MAX_HUB_WIDTH: i32 = 3840;
const MIN_DOCK_HEIGHT: i32 = 240;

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChromeBounds {
    left: i32,
    top: i32,
    width: i32,
    height: i32,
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
    fn objc_allocateClassPair(superclass: Id, name: *const i8, extra_bytes: usize) -> Id;
    fn objc_registerClassPair(cls: Id);
    fn class_addMethod(cls: Id, name: Sel, imp: *const c_void, types: *const i8) -> BoolObjC;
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

// ============================================================================
// Pure Coordinate Helpers (AppKit bottom-left <-> Chrome CDP top-left)
// ============================================================================

/// Converts the Hub header window's AppKit `frame` (bottom-left origin) into Chrome CDP
/// window bounds (top-left origin) docked flush underneath the header.
fn appkit_header_to_chrome_bounds(
    header_frame: NSRect,
    primary_screen_h: f64,
    dock_h: i32,
) -> ChromeBounds {
    let left = header_frame.origin.x.round() as i32;
    let top = (primary_screen_h - header_frame.origin.y).round() as i32;
    let width = (header_frame.size.width.round() as i32).clamp(MIN_HUB_WIDTH, MAX_HUB_WIDTH);
    let height = dock_h.max(MIN_DOCK_HEIGHT);
    ChromeBounds {
        left,
        top,
        width,
        height,
    }
}

/// Converts Chrome CDP window bounds (top-left origin) into the Hub header window's AppKit
/// `frame` (bottom-left origin) docked flush on top of Chrome.
///
/// If Chrome was dragged too close to the macOS menu bar so the header would overflow above
/// `visible_top`, clamps the header below the menu bar and returns `Some(adjusted_chrome)` so
/// the caller can nudge Chrome down beneath the header instead of overlapping Chrome's tab bar.
fn chrome_bounds_to_appkit_header(
    chrome: ChromeBounds,
    primary_screen_h: f64,
    visible_top: f64,
    header_frame_h: f64,
) -> (NSRect, Option<ChromeBounds>) {
    let raw_y = primary_screen_h - f64::from(chrome.top);
    let max_y = visible_top - header_frame_h;
    let clamped_y = raw_y.min(max_y);
    let width = chrome.width.clamp(MIN_HUB_WIDTH, MAX_HUB_WIDTH);
    let header = NSRect {
        origin: NSPoint {
            x: f64::from(chrome.left),
            y: clamped_y,
        },
        size: NSSize {
            width: f64::from(width),
            height: header_frame_h,
        },
    };
    let adjusted_chrome = if (raw_y - clamped_y).abs() >= 1.0 {
        Some(ChromeBounds {
            left: chrome.left,
            top: (primary_screen_h - clamped_y).round() as i32,
            width,
            height: chrome.height.max(MIN_DOCK_HEIGHT),
        })
    } else {
        None
    };
    (header, adjusted_chrome)
}

// ============================================================================
// Minimal Objective-C / AppKit FFI Helpers
// ============================================================================

unsafe fn cls(name: &str) -> Id {
    let c = CString::new(name).unwrap();
    objc_getClass(c.as_ptr())
}

unsafe fn sel(name: &str) -> Sel {
    let c = CString::new(name).unwrap();
    sel_registerName(c.as_ptr())
}

unsafe fn add_method(class: Id, name: &str, imp: *const c_void, types: &str) {
    let t = CString::new(types).unwrap();
    let _ = class_addMethod(class, sel(name), imp, t.as_ptr());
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

unsafe fn msg1_bool_id(obj: Id, s: &str, a: Id) -> bool {
    let f: extern "C" fn(Id, Sel, Id) -> BoolObjC =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a) != NO
}

unsafe fn msg1_void_bool(obj: Id, s: &str, a: BoolObjC) {
    let f: extern "C" fn(Id, Sel, BoolObjC) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a);
}

unsafe fn msg1_void_i64(obj: Id, s: &str, a: i64) {
    let f: extern "C" fn(Id, Sel, i64) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), a);
}

unsafe fn msg1_void_size(obj: Id, s: &str, sz: NSSize) {
    let f: extern "C" fn(Id, Sel, NSSize) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), sz);
}

unsafe fn msg1_void_rect(obj: Id, s: &str, r: NSRect) {
    let f: extern "C" fn(Id, Sel, NSRect) = std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), r);
}

unsafe fn msg1_id_rect(obj: Id, s: &str, r: NSRect) -> Id {
    let f: extern "C" fn(Id, Sel, NSRect) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(obj, sel(s), r)
}

unsafe fn set_window_frame(window: Id, frame: NSRect, display: bool) {
    let f: extern "C" fn(Id, Sel, NSRect, BoolObjC) =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(
        window,
        sel("setFrame:display:"),
        frame,
        if display { YES } else { NO },
    );
}

unsafe fn convert_point_from_window(view: Id, pt: NSPoint) -> NSPoint {
    let f: extern "C" fn(Id, Sel, NSPoint, Id) -> NSPoint =
        std::mem::transmute(objc_msgSend as *const c_void);
    f(
        view,
        sel("convertPoint:fromView:"),
        pt,
        std::ptr::null_mut(),
    )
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
    CStr::from_ptr(ptr).to_string_lossy().into_owned()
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
                width: w.max(0.0),
                height: h.max(0.0),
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
                width: w.max(1.0),
                height: h.max(1.0),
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
    msg0_void(field, "release");
}

unsafe fn main_screen_visible_frame() -> NSRect {
    let screen = msg0_id(cls("NSScreen"), "mainScreen");
    if !screen.is_null() {
        return msg0_rect(screen, "visibleFrame");
    }
    NSRect {
        origin: NSPoint { x: 0.0, y: 0.0 },
        size: NSSize {
            width: 1440.0,
            height: 900.0,
        },
    }
}

/// Returns the visible frame of the screen currently hosting `window`, falling back to `mainScreen`.
unsafe fn window_screen_visible_frame(window: Id) -> NSRect {
    if !window.is_null() {
        let screen = msg0_id(window, "screen");
        if !screen.is_null() {
            return msg0_rect(screen, "visibleFrame");
        }
    }
    main_screen_visible_frame()
}

/// Returns the full height of the primary display (`NSScreen.screens[0].frame.size.height`),
/// which is the reference origin for converting AppKit bottom-left Y to Chrome top-left Y.
unsafe fn primary_screen_height() -> f64 {
    let screens = msg0_id(cls("NSScreen"), "screens");
    if !screens.is_null() && msg0_u64(screens, "count") > 0 {
        let obj_at: extern "C" fn(Id, Sel, u64) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let primary = obj_at(screens, sel("objectAtIndex:"), 0);
        if !primary.is_null() {
            let h = msg0_rect(primary, "frame").size.height;
            if h.is_finite() && h > 100.0 {
                return h;
            }
        }
    }
    let main = msg0_id(cls("NSScreen"), "mainScreen");
    if !main.is_null() {
        let h = msg0_rect(main, "frame").size.height;
        if h.is_finite() && h > 100.0 {
            return h;
        }
    }
    900.0
}

unsafe fn running_app_for_pid(pid: u32) -> Id {
    if pid == 0 {
        return std::ptr::null_mut();
    }
    let f: extern "C" fn(Id, Sel, i32) -> Id = std::mem::transmute(objc_msgSend as *const c_void);
    f(
        cls("NSRunningApplication"),
        sel("runningApplicationWithProcessIdentifier:"),
        pid as i32,
    )
}

/// Directly hides a managed Chrome process via AppKit `NSRunningApplication.hide()`.
unsafe fn hide_running_app(pid: u32) {
    let app = running_app_for_pid(pid);
    if !app.is_null() {
        let _ = msg0_bool(app, "hide");
    }
}

/// Unhides and optionally activates a managed Chrome process via AppKit `NSRunningApplication`.
unsafe fn show_running_app(pid: u32, activate: bool) {
    let app = running_app_for_pid(pid);
    if !app.is_null() {
        let _ = msg0_bool(app, "unhide");
        if activate {
            // NSApplicationActivateAllWindows (1) | NSApplicationActivateIgnoringOtherApps (2) = 3
            let act_fn: extern "C" fn(Id, Sel, u64) -> BoolObjC =
                std::mem::transmute(objc_msgSend as *const c_void);
            let _ = act_fn(app, sel("activateWithOptions:"), 3);
        }
    }
}

unsafe fn stop_nsapp_immediately() {
    let app = msg0_id(cls("NSApplication"), "sharedApplication");
    msg1_void_id(app, "stop:", std::ptr::null_mut());
    // Post a synthetic NSEventTypeApplicationDefined (15) event so `[NSApp run]` wakes up now.
    let ev_fn: extern "C" fn(Id, Sel, u64, NSPoint, u64, f64, i64, Id, i16, i64, i64) -> Id =
        std::mem::transmute(objc_msgSend as *const c_void);
    let ev = ev_fn(
        cls("NSEvent"),
        sel("otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:"),
        15,
        NSPoint { x: 0.0, y: 0.0 },
        0,
        0.0,
        0,
        std::ptr::null_mut(),
        0,
        0,
        0,
    );
    if !ev.is_null() {
        let post_fn: extern "C" fn(Id, Sel, Id, BoolObjC) =
            std::mem::transmute(objc_msgSend as *const c_void);
        post_fn(app, sel("postEvent:atStart:"), ev, YES);
    }
}

// ============================================================================
// Off-Thread Browser-Level CDP Docking Bridge (Zero Page-Level CDP Footprint)
// ============================================================================

enum DockCmd {
    /// Stacks all open worker windows of `port` into `bounds` beneath the Hub header and
    /// optionally focuses `target_id`.
    DockWindows {
        port: u16,
        window_ids: Vec<i64>,
        target_id: Option<String>,
        bounds: ChromeBounds,
    },
    /// Refreshes the list of open Chrome windows for `port` off the main AppKit thread.
    RefreshWorkers {
        port: u16,
        activate_after: bool,
    },
    /// Queries `Browser.getWindowBounds` for the active Chrome window so the header can follow.
    PollBounds {
        port: u16,
        window_id: i64,
        generation: u64,
    },
    /// Native macOS GUI-mode (`port == 0`) window docking/resize/bounds sync via AXUIElement.
    DockNativeGui {
        pid: u32,
        bounds: ChromeBounds,
        generation: u64,
    },
    Shutdown,
}

type WorkersSlot = Arc<Mutex<Option<(u16, bool, Vec<CdpWindowTab>)>>>;
type BoundsSlot = Arc<Mutex<Option<(u16, i64, u64, ChromeBounds)>>>;

struct DockBridge {
    tx: mpsc::Sender<DockCmd>,
    workers_out: WorkersSlot,
    bounds_out: BoundsSlot,
    worker: Option<JoinHandle<()>>,
}

impl DockBridge {
    fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        let workers_out: WorkersSlot = Arc::new(Mutex::new(None));
        let bounds_out: BoundsSlot = Arc::new(Mutex::new(None));
        let w_slot = workers_out.clone();
        let b_slot = bounds_out.clone();

        let worker = std::thread::Builder::new()
            .name("macos-hub-dock".into())
            .spawn(move || run_dock_worker(rx, w_slot, b_slot))
            .ok();

        Self {
            tx,
            workers_out,
            bounds_out,
            worker,
        }
    }

    fn send(&self, cmd: DockCmd) {
        let _ = self.tx.send(cmd);
    }

    fn take_refreshed_workers(&self) -> Option<(u16, bool, Vec<CdpWindowTab>)> {
        self.workers_out.lock().ok().and_then(|mut g| g.take())
    }

    fn take_polled_bounds(&self) -> Option<(u16, i64, u64, ChromeBounds)> {
        self.bounds_out.lock().ok().and_then(|mut g| g.take())
    }

    fn shutdown(&mut self) {
        let _ = self.tx.send(DockCmd::Shutdown);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// Persistent single-port browser-level CDP connection cache owned by `run_dock_worker` so
/// periodic `PollBounds` / drag updates reuse one WebSocket instead of spawning threads every tick.
struct CachedBrowserCdp {
    conn: Option<(u16, CdpClient)>,
}

impl CachedBrowserCdp {
    fn new() -> Self {
        Self { conn: None }
    }

    fn invalidate(&mut self) {
        self.conn = None;
    }

    fn get_or_connect(&mut self, port: u16) -> Option<&mut CdpClient> {
        let needs_reconnect = match self.conn.as_ref() {
            Some((p, c)) => *p != port || c.is_invalid(),
            None => true,
        };
        if needs_reconnect {
            self.conn = None;
            let ver = fetch_version(port).ok()?;
            let ws_path = ws_path_from_url(&ver.ws_url).ok()?;
            let client = CdpClient::connect(port, &ws_path).ok()?;
            self.conn = Some((port, client));
        }
        let (_, client) = self.conn.as_mut()?;
        client.set_control(
            crate::agent::CancelToken::new(),
            Instant::now() + Duration::from_millis(1200),
        );
        Some(client)
    }

    fn set_windows_bounds(
        &mut self,
        port: u16,
        window_ids: &[i64],
        target_id: Option<&str>,
        b: ChromeBounds,
    ) {
        if window_ids.is_empty() && target_id.is_none() {
            return;
        }
        let bounds_val = json!({
            "left": b.left,
            "top": b.top,
            "width": b.width.clamp(MIN_HUB_WIDTH, MAX_HUB_WIDTH),
            "height": b.height.max(MIN_DOCK_HEIGHT),
            "windowState": "normal"
        });
        for attempt in 0..2 {
            let Some(cdp) = self.get_or_connect(port) else {
                return;
            };
            let mut failed = false;
            for &window_id in window_ids {
                if cdp
                    .call(
                        "Browser.setWindowBounds",
                        json!({ "windowId": window_id, "bounds": bounds_val }),
                    )
                    .is_err()
                {
                    failed = true;
                    break;
                }
            }
            if !failed {
                if let Some(tid) = target_id {
                    if cdp
                        .call("Target.activateTarget", json!({ "targetId": tid }))
                        .is_err()
                    {
                        failed = true;
                    }
                }
            }
            if !failed {
                return;
            }
            self.invalidate();
            if attempt == 1 {
                return;
            }
        }
    }

    fn get_window_bounds(&mut self, port: u16, window_id: i64) -> Option<ChromeBounds> {
        for attempt in 0..2 {
            let cdp = self.get_or_connect(port)?;
            match cdp.call("Browser.getWindowBounds", json!({ "windowId": window_id })) {
                Ok(res) => {
                    let bounds = res.get("bounds")?;
                    let state = bounds
                        .get("windowState")
                        .and_then(|v| v.as_str())
                        .unwrap_or("normal");
                    if state == "minimized" || state == "fullscreen" {
                        return None;
                    }
                    let left = bounds.get("left")?.as_i64()? as i32;
                    let top = bounds.get("top")?.as_i64()? as i32;
                    let width = bounds.get("width")?.as_i64()? as i32;
                    let height = bounds.get("height")?.as_i64()? as i32;
                    if width < 100 || height < 100 {
                        return None;
                    }
                    return Some(ChromeBounds {
                        left,
                        top,
                        width,
                        height,
                    });
                }
                Err(_) => {
                    self.invalidate();
                    if attempt == 1 {
                        return None;
                    }
                }
            }
        }
        None
    }
}

fn apply_native_macos_dock(pid: u32, bounds: ChromeBounds) {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
        fn AXUIElementCopyAttributeValue(
            element: *mut c_void,
            attribute: *const c_void,
            value: *mut *mut c_void,
        ) -> i32;
        fn AXUIElementSetAttributeValue(
            element: *mut c_void,
            attribute: *const c_void,
            value: *const c_void,
        ) -> i32;
        fn AXValueCreate(value_type: u32, value_ptr: *const c_void) -> *mut c_void;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const std::ffi::c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFRelease(cf: *mut c_void);
    }
    const K_AX_VALUE_CGPOINT_TYPE: u32 = 1;
    const K_AX_VALUE_CGSIZE_TYPE: u32 = 2;
    const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    #[repr(C)]
    struct AxPoint {
        x: f64,
        y: f64,
    }
    #[repr(C)]
    struct AxSize {
        width: f64,
        height: f64,
    }
    unsafe {
        let app = AXUIElementCreateApplication(pid as i32);
        if app.is_null() {
            return;
        }
        let attr_windows = CFStringCreateWithCString(
            std::ptr::null(),
            b"AXWindows\0".as_ptr() as *const _,
            K_CF_STRING_ENCODING_UTF8,
        );
        let attr_pos = CFStringCreateWithCString(
            std::ptr::null(),
            b"AXPosition\0".as_ptr() as *const _,
            K_CF_STRING_ENCODING_UTF8,
        );
        let attr_size = CFStringCreateWithCString(
            std::ptr::null(),
            b"AXSize\0".as_ptr() as *const _,
            K_CF_STRING_ENCODING_UTF8,
        );
        let mut wins_ref: *mut c_void = std::ptr::null_mut();
        if AXUIElementCopyAttributeValue(app, attr_windows, &mut wins_ref) == 0
            && !wins_ref.is_null()
        {
            let count = CFArrayGetCount(wins_ref);
            let pos = AxPoint {
                x: f64::from(bounds.left),
                y: f64::from(bounds.top),
            };
            let size = AxSize {
                width: f64::from(bounds.width.clamp(MIN_HUB_WIDTH, MAX_HUB_WIDTH)),
                height: f64::from(bounds.height.max(MIN_DOCK_HEIGHT)),
            };
            let pos_val = AXValueCreate(K_AX_VALUE_CGPOINT_TYPE, (&pos as *const AxPoint).cast());
            let size_val = AXValueCreate(K_AX_VALUE_CGSIZE_TYPE, (&size as *const AxSize).cast());
            for i in 0..count {
                let win = CFArrayGetValueAtIndex(wins_ref, i) as *mut c_void;
                if win.is_null() {
                    continue;
                }
                if !pos_val.is_null() {
                    let _ = AXUIElementSetAttributeValue(win, attr_pos, pos_val);
                }
                if !size_val.is_null() {
                    let _ = AXUIElementSetAttributeValue(win, attr_size, size_val);
                }
            }
            if !pos_val.is_null() {
                CFRelease(pos_val);
            }
            if !size_val.is_null() {
                CFRelease(size_val);
            }
            CFRelease(wins_ref);
        }
        for k in [attr_windows, attr_pos, attr_size] {
            if !k.is_null() {
                CFRelease(k as *mut c_void);
            }
        }
        CFRelease(app);
    }
}

fn run_dock_worker(rx: mpsc::Receiver<DockCmd>, workers_out: WorkersSlot, bounds_out: BoundsSlot) {
    let mut cached_cdp = CachedBrowserCdp::new();

    while let Ok(first) = rx.recv() {
        // Coalesce bursty drag/resize commands so we only send the latest bounds to Chrome.
        let mut latest_dock: Option<(u16, Vec<i64>, Option<String>, ChromeBounds)> = None;
        let mut refresh_req: Option<(u16, bool)> = None;
        let mut poll_bounds: Option<(u16, i64, u64)> = None;
        let mut native_gui_dock: Option<(u32, ChromeBounds, u64)> = None;
        let mut shutdown = false;

        let mut consume = |cmd: DockCmd| match cmd {
            DockCmd::DockWindows {
                port,
                window_ids,
                target_id,
                bounds,
            } => {
                let merged_target = target_id.or_else(|| {
                    latest_dock
                        .as_ref()
                        .filter(|(p, _, _, _)| *p == port)
                        .and_then(|(_, _, tid, _)| tid.clone())
                });
                latest_dock = Some((port, window_ids, merged_target, bounds));
            }
            DockCmd::RefreshWorkers {
                port,
                activate_after,
            } => {
                let merged_activate = activate_after
                    || refresh_req
                        .as_ref()
                        .is_some_and(|(p, act)| *p == port && *act);
                refresh_req = Some((port, merged_activate));
            }
            DockCmd::PollBounds {
                port,
                window_id,
                generation,
            } => {
                poll_bounds = Some((port, window_id, generation));
            }
            DockCmd::DockNativeGui {
                pid,
                bounds,
                generation,
            } => {
                native_gui_dock = Some((pid, bounds, generation));
            }
            DockCmd::Shutdown => {
                shutdown = true;
            }
        };

        consume(first);
        while let Ok(next) = rx.try_recv() {
            consume(next);
        }

        if shutdown {
            break;
        }

        if let Some((port, window_ids, target_id, bounds)) = latest_dock {
            cached_cdp.set_windows_bounds(port, &window_ids, target_id.as_deref(), bounds);
        }
        if let Some((port, activate_after)) = refresh_req {
            let list = list_cdp_windows(port);
            if let Ok(mut g) = workers_out.lock() {
                *g = Some((port, activate_after, list));
            }
        }
        if let Some((port, window_id, generation)) = poll_bounds {
            if let Some(bounds) = cached_cdp.get_window_bounds(port, window_id) {
                if let Ok(mut g) = bounds_out.lock() {
                    *g = Some((port, window_id, generation, bounds));
                }
            }
        }
        if let Some((pid, bounds, _generation)) = native_gui_dock {
            if pid != 0 {
                apply_native_macos_dock(pid, bounds);
            }
        }
    }
}

// ============================================================================
// Hub State & AppKit Event Handlers
// ============================================================================

struct MacHubState {
    home: PathBuf,
    discover_hub: bool,
    window: Id,
    header_view: Id,
    header_w: u16,
    dock_h: i32,
    entries: Vec<BrowserHubEntry>,
    active_account: usize,
    workers: Vec<CdpWindowTab>,
    active_worker: usize,
    active_window_id: Option<i64>,
    last_docked_bounds: Option<ChromeBounds>,
    dock_generation: u64,
    suppress_header_move_until: Instant,
    suppress_poll_until: Instant,
    bridge: DockBridge,
    last_refresh: Instant,
    last_bounds_poll: Instant,
    last_lease_owner: Option<ControlOwner>,
    closing: bool,
}

thread_local! {
    static HUB_STATE: RefCell<Option<MacHubState>> = const { RefCell::new(None) };
}

impl MacHubState {
    unsafe fn hide_all_managed(&self) {
        for entry in &self.entries {
            if entry.pid != 0 {
                hide_running_app(entry.pid);
            }
        }
    }

    unsafe fn hide_inactive_accounts(&self) {
        for (idx, entry) in self.entries.iter().enumerate() {
            if idx != self.active_account && entry.pid != 0 {
                hide_running_app(entry.pid);
            }
        }
    }

    unsafe fn update_title(&self) {
        if let Some(entry) = self.entries.get(self.active_account) {
            let title = format_hub_title_for_entry(entry, self.active_worker, self.workers.len());
            msg1_void_id(self.window, "setTitle:", nsstring(&title));
        }
    }

    unsafe fn sync_header_view_width_from_window(&mut self) {
        let content = msg0_rect(msg0_id(self.window, "contentView"), "bounds");
        let new_w = (content.size.width.round() as i32).clamp(MIN_HUB_WIDTH, MAX_HUB_WIDTH) as u16;
        if new_w != self.header_w {
            self.header_w = new_w;
            msg1_void_rect(
                self.header_view,
                "setFrame:",
                NSRect {
                    origin: NSPoint { x: 0.0, y: 0.0 },
                    size: NSSize {
                        width: f64::from(self.header_w),
                        height: f64::from(HUB_HEADER_HEIGHT),
                    },
                },
            );
            self.rebuild_header_views();
        }
    }

    unsafe fn rebuild_header_views(&self) {
        let subviews = msg0_id(self.header_view, "subviews");
        let subviews_copy = msg0_id(subviews, "copy");
        let count = msg0_u64(subviews_copy, "count");
        let obj_at: extern "C" fn(Id, Sel, u64) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        for i in 0..count {
            let sub = obj_at(subviews_copy, sel("objectAtIndex:"), i);
            msg0_void(sub, "removeFromSuperview");
        }
        msg0_void(subviews_copy, "release");

        let w = f64::from(self.header_w);
        let acc_h = f64::from(HUB_ACCOUNT_BAR_HEIGHT);
        let wrk_h = f64::from(HUB_HEADER_HEIGHT - HUB_ACCOUNT_BAR_HEIGHT);

        // AppKit Y=0 is bottom of header_view: Row 2 is [0..wrk_h], Row 1 is [wrk_h..wrk_h+acc_h].
        add_colored_box(self.header_view, 0.0, wrk_h, w, acc_h, HUB_COLOR_ACCOUNT_BG);
        add_colored_box(self.header_view, 0.0, 0.0, w, wrk_h, HUB_COLOR_WORKER_BG);

        // Row 1: Accounts
        let acc_tab_w = f64::from(hub_tab_width(self.header_w, self.entries.len(), 110, 190));
        for (idx, entry) in self.entries.iter().enumerate() {
            let x0 = (idx as f64) * acc_tab_w;
            if x0 >= w {
                break;
            }
            let tw = acc_tab_w.min(w - x0);
            let is_active = idx == self.active_account;
            let is_gui = entry.driver == BrowserDriverMode::Gui;
            let (bg, accent) = hub_account_tab_colors(entry.driver, is_active);
            add_colored_box(self.header_view, x0, wrk_h + 1.0, tw - 1.0, acc_h - 1.0, bg);
            add_colored_box(
                self.header_view,
                x0 + tw - 1.0,
                wrk_h,
                1.0,
                acc_h,
                HUB_COLOR_BORDER,
            );
            if is_active || is_gui {
                add_colored_box(
                    self.header_view,
                    x0,
                    wrk_h,
                    tw - 1.0,
                    if is_active { 3.0 } else { 2.0 },
                    accent,
                );
            }
            let max_chars = ((tw - 16.0) / 7.0).max(4.0) as usize;
            let text = truncate_tab_label(
                &format_hub_account_tab(idx, &entry.label, entry.driver),
                max_chars,
            );
            add_label(
                self.header_view,
                x0 + 8.0,
                wrk_h + 6.0,
                (tw - 14.0).max(20.0),
                18.0,
                &text,
                if is_active || is_gui {
                    HUB_COLOR_TEXT_ACTIVE
                } else {
                    HUB_COLOR_TEXT_INACTIVE
                },
                is_active,
            );
        }

        // Right-side Control Lease badge / toggle chip (Ctrl+Shift+H or click)
        if let Some((lx, ly, lw, lh)) = hub_lease_chip_rect(self.header_w) {
            let owner = self
                .entries
                .get(self.active_account)
                .and_then(|e| e.lease_key.as_deref())
                .map(|k| read_control_lease_in(&self.home, k).owner)
                .unwrap_or(ControlOwner::Agent);
            let (chip_bg, chip_accent, chip_fg) = hub_lease_badge_colors(owner);
            let appkit_y = f64::from(HUB_HEADER_HEIGHT - (ly + lh));
            add_colored_box(
                self.header_view,
                f64::from(lx),
                appkit_y,
                f64::from(lw),
                f64::from(lh),
                chip_bg,
            );
            add_colored_box(
                self.header_view,
                f64::from(lx),
                appkit_y,
                f64::from(lw),
                2.0,
                chip_accent,
            );
            add_label(
                self.header_view,
                f64::from(lx + 6),
                appkit_y + 3.0,
                f64::from(lw.saturating_sub(10)),
                f64::from(lh.saturating_sub(4)),
                hub_lease_badge_text(owner),
                chip_fg,
                true,
            );
        }

        // Divider
        add_colored_box(self.header_view, 0.0, wrk_h, w, 1.0, HUB_COLOR_BORDER);

        // Row 2: Workers
        let worker_count = self.workers.len().max(1);
        let worker_tab_w = f64::from(hub_tab_width(self.header_w, worker_count, 84, 160));
        if self.workers.is_empty() {
            let is_gui_active = self
                .entries
                .get(self.active_account)
                .is_some_and(|e| e.port == 0);
            let msg = if is_gui_active {
                "CDP-free GUI session · Click chip or press Ctrl+Shift+H to toggle control"
            } else {
                "Waiting for Chrome window..."
            };
            add_label(
                self.header_view,
                10.0,
                5.0,
                w - 20.0,
                18.0,
                msg,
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
                add_colored_box(self.header_view, x0, 1.0, tw - 1.0, wrk_h - 1.0, bg);
                add_colored_box(
                    self.header_view,
                    x0 + tw - 1.0,
                    0.0,
                    1.0,
                    wrk_h,
                    HUB_COLOR_BORDER,
                );
                if is_active {
                    add_colored_box(
                        self.header_view,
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
                    self.header_view,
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
        add_colored_box(self.header_view, 0.0, 0.0, w, 1.0, HUB_COLOR_BORDER);
    }

    unsafe fn current_dock_bounds(&self) -> ChromeBounds {
        let frame = msg0_rect(self.window, "frame");
        let primary_h = primary_screen_height();
        appkit_header_to_chrome_bounds(frame, primary_h, self.dock_h)
    }

    unsafe fn dock_active_chrome(&mut self, activate_chrome: bool, activate_target: bool) {
        let Some(entry) = self.entries.get(self.active_account).cloned() else {
            return;
        };
        let Some(worker) = self.workers.get(self.active_worker).cloned() else {
            self.active_window_id = None;
            return;
        };
        let bounds = self.current_dock_bounds();
        let all_window_ids: Vec<i64> = self.workers.iter().map(|w| w.window_id).collect();
        self.active_window_id = Some(worker.window_id);
        self.last_docked_bounds = Some(bounds);
        self.dock_generation = self.dock_generation.wrapping_add(1);
        self.suppress_poll_until = Instant::now() + Duration::from_millis(500);

        if entry.port != 0 {
            self.bridge.send(DockCmd::DockWindows {
                port: entry.port,
                window_ids: all_window_ids,
                target_id: activate_target.then_some(worker.target_id),
                bounds,
            });
        } else if entry.pid != 0 {
            self.bridge.send(DockCmd::DockNativeGui {
                pid: entry.pid,
                bounds,
                generation: self.dock_generation,
            });
        }
        if entry.pid != 0 {
            show_running_app(entry.pid, activate_chrome);
        }
        // Keep the 60px header visible right above Chrome instead of getting buried behind it.
        msg0_void(self.window, "orderFrontRegardless");
    }

    /// Switches to the active account asynchronously (never blocks the AppKit main thread on CDP).
    unsafe fn apply_active_selection(&mut self, activate_chrome: bool) {
        let Some(active_entry) = self.entries.get(self.active_account).cloned() else {
            return;
        };
        self.hide_inactive_accounts();
        self.workers.clear();
        self.active_window_id = None;
        self.dock_generation = self.dock_generation.wrapping_add(1);
        self.suppress_poll_until = Instant::now() + Duration::from_millis(500);
        if active_entry.pid != 0 {
            show_running_app(active_entry.pid, activate_chrome);
        }
        if active_entry.port != 0 {
            self.bridge.send(DockCmd::RefreshWorkers {
                port: active_entry.port,
                activate_after: activate_chrome,
            });
        } else if active_entry.pid != 0 {
            let bounds = self.current_dock_bounds();
            self.last_docked_bounds = Some(bounds);
            self.bridge.send(DockCmd::DockNativeGui {
                pid: active_entry.pid,
                bounds,
                generation: self.dock_generation,
            });
        }
        self.update_title();
        self.rebuild_header_views();
        msg0_void(self.window, "orderFrontRegardless");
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
        self.dock_active_chrome(true, true);
        self.update_title();
        self.rebuild_header_views();
    }

    unsafe fn on_header_moved_or_resized(&mut self, resized: bool) {
        if Instant::now() < self.suppress_header_move_until {
            return;
        }
        if resized {
            self.sync_header_view_width_from_window();
        }
        self.dock_active_chrome(false, false);
    }

    unsafe fn follow_chrome_bounds(&mut self, bounds: ChromeBounds) {
        if self.last_docked_bounds == Some(bounds) {
            return;
        }
        self.dock_h = bounds.height.max(MIN_DOCK_HEIGHT);

        let cur_frame = msg0_rect(self.window, "frame");
        let primary_h = primary_screen_height();
        let visible = window_screen_visible_frame(self.window);
        let visible_top = visible.origin.y + visible.size.height;
        let (target_frame, adjusted_chrome) =
            chrome_bounds_to_appkit_header(bounds, primary_h, visible_top, cur_frame.size.height);

        let changed = (cur_frame.origin.x - target_frame.origin.x).abs() >= 2.0
            || (cur_frame.origin.y - target_frame.origin.y).abs() >= 2.0
            || (cur_frame.size.width - target_frame.size.width).abs() >= 2.0;
        if changed {
            self.suppress_header_move_until = Instant::now() + Duration::from_millis(250);
            set_window_frame(self.window, target_frame, true);
            self.sync_header_view_width_from_window();
        }

        if let Some(nudged) = adjusted_chrome {
            // Chrome was dragged right under the menu bar; nudge Chrome down so the header does
            // not cover Chrome's tab bar.
            self.last_docked_bounds = Some(nudged);
            if let Some(entry) = self.entries.get(self.active_account).cloned() {
                self.dock_generation = self.dock_generation.wrapping_add(1);
                self.suppress_poll_until = Instant::now() + Duration::from_millis(500);
                if entry.port != 0 {
                    let all_wids: Vec<i64> = self.workers.iter().map(|w| w.window_id).collect();
                    self.bridge.send(DockCmd::DockWindows {
                        port: entry.port,
                        window_ids: all_wids,
                        target_id: None,
                        bounds: nudged,
                    });
                } else if entry.pid != 0 {
                    self.bridge.send(DockCmd::DockNativeGui {
                        pid: entry.pid,
                        bounds: nudged,
                        generation: self.dock_generation,
                    });
                }
            }
        } else {
            self.last_docked_bounds = Some(bounds);
        }
    }

    unsafe fn on_timer_tick(&mut self) {
        if self.closing {
            return;
        }
        if STOP_REQUESTED.load(Ordering::SeqCst) || take_hub_stop_request_in(&self.home) {
            self.closing = true;
            stop_nsapp_immediately();
            return;
        }

        // Apply async worker refresh results.
        if let Some((port, activate_after, latest)) = self.bridge.take_refreshed_workers() {
            if self.entries.get(self.active_account).map(|e| e.port) == Some(port) {
                let ids_changed = latest.len() != self.workers.len()
                    || latest
                        .iter()
                        .zip(self.workers.iter())
                        .any(|(a, b)| a.window_id != b.window_id || a.target_id != b.target_id);
                if ids_changed || activate_after {
                    let prev_wid = self.active_window_id;
                    self.workers = latest;
                    if self.workers.is_empty() {
                        self.active_worker = 0;
                        self.active_window_id = None;
                    } else if let Some(pos) = prev_wid
                        .and_then(|wid| self.workers.iter().position(|w| w.window_id == wid))
                    {
                        self.active_worker = pos;
                        // Re-stack all worker windows so newly spawned workers align under the header.
                        self.dock_active_chrome(activate_after, activate_after);
                    } else {
                        self.active_worker = 0;
                        self.dock_active_chrome(activate_after, true);
                    }
                    self.update_title();
                    self.rebuild_header_views();
                } else if latest != self.workers {
                    self.workers = latest;
                    self.update_title();
                    self.rebuild_header_views();
                }
            }
        }

        // Apply async Chrome bounds poll only when it matches the latest dock generation and
        // the user is not currently dragging/resizing the header bar.
        let in_live_resize = msg0_bool(self.window, "inLiveResize");
        if let Some((port, wid, gen, bounds)) = self.bridge.take_polled_bounds() {
            if !in_live_resize
                && gen == self.dock_generation
                && Instant::now() >= self.suppress_poll_until
                && self.entries.get(self.active_account).map(|e| e.port) == Some(port)
                && self.active_window_id == Some(wid)
            {
                self.follow_chrome_bounds(bounds);
            }
        }

        // Refresh lease badge promptly when external `handoff`/`hand_back` changes owner.
        let cur_owner = self
            .entries
            .get(self.active_account)
            .and_then(|e| e.lease_key.as_deref())
            .map(|k| read_control_lease_in(&self.home, k).owner);
        if cur_owner != self.last_lease_owner {
            self.last_lease_owner = cur_owner;
            self.rebuild_header_views();
        }

        // Handle `/account show` / `/browser view` focus requests.
        if let Some(focus_target) = take_hub_focus_request_in(&self.home) {
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if !refreshed.is_empty() {
                    self.entries = refreshed;
                }
            }
            if let Some(idx) = self.entries.iter().position(|e| focus_target.matches(e)) {
                if idx == self.active_account && !self.workers.is_empty() {
                    // Already on this account: preserve current active worker and raise both.
                    self.dock_active_chrome(true, true);
                } else {
                    self.active_account = idx;
                    self.active_worker = 0;
                    self.apply_active_selection(true);
                }
            }
            msg0_void(self.window, "orderFrontRegardless");
        }

        // Periodic Chrome bounds poll (every 250ms, off-thread, paused during header drag/dock).
        if !in_live_resize
            && Instant::now() >= self.suppress_poll_until
            && self.last_bounds_poll.elapsed() >= Duration::from_millis(250)
        {
            self.last_bounds_poll = Instant::now();
            if let Some(entry) = self.entries.get(self.active_account).cloned() {
                if entry.port != 0 {
                    if let Some(wid) = self.active_window_id {
                        self.bridge.send(DockCmd::PollBounds {
                            port: entry.port,
                            window_id: wid,
                            generation: self.dock_generation,
                        });
                    }
                } else if entry.pid != 0 {
                    let bounds = self.current_dock_bounds();
                    self.bridge.send(DockCmd::DockNativeGui {
                        pid: entry.pid,
                        bounds,
                        generation: self.dock_generation,
                    });
                }
            }
        }

        // Periodic account & worker list discovery (every 600ms).
        if self.last_refresh.elapsed() >= Duration::from_millis(600) {
            self.last_refresh = Instant::now();
            if self.discover_hub {
                let refreshed = list_hub_entries_in(&self.home);
                if refreshed.is_empty() {
                    self.closing = true;
                    stop_nsapp_immediately();
                    return;
                }
                let prev_active = self.entries.get(self.active_account).map(|e| {
                    (
                        BrowserHubTarget {
                            port: e.port,
                            pid: e.pid,
                        },
                        e.pid,
                    )
                });
                let ports_changed = refreshed.len() != self.entries.len()
                    || refreshed
                        .iter()
                        .zip(self.entries.iter())
                        .any(|(a, b)| a.port != b.port || a.pid != b.pid);
                if ports_changed {
                    self.entries = refreshed;
                    if let Some((prev_target, prev_pid)) = prev_active {
                        if let Some(idx) = self.entries.iter().position(|e| prev_target.matches(e))
                        {
                            self.active_account = idx;
                            if self.entries[idx].pid != prev_pid {
                                // Chrome restarted on the same port: re-show and re-dock it.
                                self.active_worker = 0;
                                self.apply_active_selection(false);
                            } else {
                                self.hide_inactive_accounts();
                                self.update_title();
                                self.rebuild_header_views();
                            }
                            return;
                        }
                    }
                    self.active_account = 0;
                    self.active_worker = 0;
                    self.apply_active_selection(false);
                    return;
                } else if refreshed != self.entries {
                    self.entries = refreshed;
                    self.update_title();
                    self.rebuild_header_views();
                }
            }
            if let Some(port) = self
                .entries
                .get(self.active_account)
                .map(|e| e.port)
                .filter(|&p| p != 0)
            {
                self.bridge.send(DockCmd::RefreshWorkers {
                    port,
                    activate_after: false,
                });
            }
        }
    }
}

// ============================================================================
// Objective-C Callbacks (Header View + Window Delegate)
// ============================================================================

extern "C" fn header_accepts_first_responder(_this: Id, _cmd: Sel) -> BoolObjC {
    YES
}

extern "C" fn header_mouse_down(this: Id, _cmd: Sel, event: Id) {
    unsafe {
        let win_pt = msg0_point(event, "locationInWindow");
        let pt = convert_point_from_window(this, win_pt);
        // Convert AppKit bottom-left Y in header_view to top-down Y for hub_header_hit_test.
        let top_y = (f64::from(HUB_HEADER_HEIGHT) - pt.y).round() as i16;
        let x = pt.x.round() as i16;
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    match hub_header_hit_test(
                        x,
                        top_y,
                        state.header_w,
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
                                let cur = read_control_lease_in(&state.home, key).owner;
                                let next = match cur {
                                    ControlOwner::Human => ControlOwner::Agent,
                                    ControlOwner::Agent => ControlOwner::Human,
                                };
                                let reason = (next == ControlOwner::Human)
                                    .then_some("user claimed control in Browser Hub");
                                write_control_lease_in(&state.home, key, next, reason);
                                state.rebuild_header_views();
                            }
                        }
                        HubHeaderClick::None => {}
                    }
                }
            }
        });
    }
}

extern "C" fn header_key_down(_this: Id, _cmd: Sel, event: Id) {
    unsafe {
        let mods = msg0_u64(event, "modifierFlags");
        let chars = nsstring_to_rust(msg0_id(event, "charactersIgnoringModifiers"));
        let Some(ch) = chars.chars().next() else {
            return;
        };
        if (mods & MOD_COMMAND) != 0 && matches!(ch, 'q' | 'Q' | 'w' | 'W') {
            HUB_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(state) = guard.as_mut() {
                        state.closing = true;
                    }
                }
            });
            stop_nsapp_immediately();
            return;
        }
        if (mods & MOD_CONTROL) != 0
            && (mods & MOD_SHIFT) != 0
            && (mods & MOD_OPTION) == 0
            && matches!(ch, 'h' | 'H')
        {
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
                            state.rebuild_header_views();
                        }
                    }
                }
            });
            return;
        }
        if ('1'..='9').contains(&ch) {
            let idx = (ch as u8 - b'1') as usize;
            let ctrl_or_cmd = (mods & (MOD_CONTROL | MOD_COMMAND)) != 0;
            let opt = (mods & MOD_OPTION) != 0;
            HUB_STATE.with(|cell| {
                if let Ok(mut guard) = cell.try_borrow_mut() {
                    if let Some(state) = guard.as_mut() {
                        if ctrl_or_cmd {
                            state.select_account(idx);
                        } else if opt {
                            state.select_worker(idx);
                        }
                    }
                }
            });
        }
    }
}

extern "C" fn delegate_window_did_move(_this: Id, _cmd: Sel, _notif: Id) {
    unsafe {
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    state.on_header_moved_or_resized(false);
                }
            }
        });
    }
}

extern "C" fn delegate_window_did_resize(_this: Id, _cmd: Sel, _notif: Id) {
    unsafe {
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    state.on_header_moved_or_resized(true);
                }
            }
        });
    }
}

extern "C" fn delegate_window_will_close(_this: Id, _cmd: Sel, _notif: Id) {
    unsafe {
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    state.closing = true;
                }
            }
        });
        stop_nsapp_immediately();
    }
}

extern "C" fn delegate_on_hub_timer(_this: Id, _cmd: Sel, _timer: Id) {
    unsafe {
        HUB_STATE.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                if let Some(state) = guard.as_mut() {
                    state.on_timer_tick();
                }
            }
        });
    }
}

unsafe fn register_hub_classes() -> Result<(Id, Id), String> {
    let header_cls = {
        let existing = cls("VolvoxHubHeaderView");
        if !existing.is_null() {
            existing
        } else {
            let c_name = CString::new("VolvoxHubHeaderView").unwrap();
            let c = objc_allocateClassPair(cls("NSView"), c_name.as_ptr(), 0);
            if c.is_null() {
                return Err("objc_allocateClassPair failed for VolvoxHubHeaderView".into());
            }
            #[cfg(target_arch = "aarch64")]
            let bool_getter_types = "B@:";
            #[cfg(not(target_arch = "aarch64"))]
            let bool_getter_types = "c@:";
            add_method(
                c,
                "acceptsFirstResponder",
                header_accepts_first_responder as *const c_void,
                bool_getter_types,
            );
            add_method(c, "mouseDown:", header_mouse_down as *const c_void, "v@:@");
            add_method(c, "keyDown:", header_key_down as *const c_void, "v@:@");
            objc_registerClassPair(c);
            c
        }
    };

    let delegate_cls = {
        let existing = cls("VolvoxHubWindowDelegate");
        if !existing.is_null() {
            existing
        } else {
            let c_name = CString::new("VolvoxHubWindowDelegate").unwrap();
            let c = objc_allocateClassPair(cls("NSObject"), c_name.as_ptr(), 0);
            if c.is_null() {
                return Err("objc_allocateClassPair failed for VolvoxHubWindowDelegate".into());
            }
            add_method(
                c,
                "windowDidMove:",
                delegate_window_did_move as *const c_void,
                "v@:@",
            );
            add_method(
                c,
                "windowDidResize:",
                delegate_window_did_resize as *const c_void,
                "v@:@",
            );
            add_method(
                c,
                "windowWillClose:",
                delegate_window_will_close as *const c_void,
                "v@:@",
            );
            add_method(
                c,
                "onHubTimer:",
                delegate_on_hub_timer as *const c_void,
                "v@:@",
            );
            objc_registerClassPair(c);
            c
        }
    };

    Ok((header_cls, delegate_cls))
}

// ============================================================================
// Public Entrypoints
// ============================================================================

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
    cmd.stdin(Stdio::null())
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

    let res = run_macos_hub(home.clone(), seed, discover_hub);

    if discover_hub {
        clear_hub_viewer_pid_if_matches_in(&home, my_pid);
        crate::browser_host::mark_all_hub_viewers_closed();
    } else {
        crate::browser_host::mark_viewer_closed(port);
    }
    res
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
    let seed_target = BrowserHubTarget {
        port: seed.port,
        pid: seed.pid,
    };
    if let Some(existing) = entries.iter_mut().find(|e| seed_target.matches(e)) {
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

    unsafe {
        let pool = objc_autoreleasePoolPush();
        let (header_cls, delegate_cls) = match register_hub_classes() {
            Ok(c) => c,
            Err(e) => {
                objc_autoreleasePoolPop(pool);
                return Err(e);
            }
        };

        let app = msg0_id(cls("NSApplication"), "sharedApplication");
        // NSApplicationActivationPolicyAccessory = 1 (no extra Dock icon for the 60px header bar).
        msg1_void_i64(app, "setActivationPolicy:", 1);
        // Set transparent Volvox app icon (used in Mission Control / dialogs / Switcher).
        let data_with_bytes: extern "C" fn(Id, Sel, *const c_void, usize) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let icon_data = data_with_bytes(
            cls("NSData"),
            sel("dataWithBytes:length:"),
            HUB_ICON_ICNS.as_ptr() as *const c_void,
            HUB_ICON_ICNS.len(),
        );
        if !icon_data.is_null() {
            let init_with_data: extern "C" fn(Id, Sel, Id) -> Id =
                std::mem::transmute(objc_msgSend as *const c_void);
            let icon_img = init_with_data(
                msg0_id(cls("NSImage"), "alloc"),
                sel("initWithData:"),
                icon_data,
            );
            if !icon_img.is_null() {
                msg1_void_id(app, "setApplicationIconImage:", icon_img);
                msg0_void(icon_img, "release");
            }
        }

        let visible = main_screen_visible_frame();
        let header_h = f64::from(HUB_HEADER_HEIGHT);
        let max_w = (visible.size.width - 40.0).max(f64::from(MIN_HUB_WIDTH));
        let header_w = (f64::from(seed.width)
            .min(max_w)
            .clamp(f64::from(MIN_HUB_WIDTH), f64::from(MAX_HUB_WIDTH)))
        .round() as u16;
        // Reserve ~28px for the macOS window titlebar + 60px header content above Chrome.
        let approx_bar_h = header_h + 28.0;
        let max_dock_h =
            (visible.size.height - approx_bar_h - 24.0).max(f64::from(MIN_DOCK_HEIGHT));
        let dock_h = (f64::from(seed.height)
            .min(max_dock_h)
            .clamp(f64::from(MIN_DOCK_HEIGHT), 2160.0))
        .round() as i32;

        let origin_x =
            visible.origin.x + ((visible.size.width - f64::from(header_w)) * 0.5).max(0.0);
        let origin_y = visible.origin.y + f64::from(dock_h);

        let content_rect = NSRect {
            origin: NSPoint {
                x: origin_x.round(),
                y: origin_y.round(),
            },
            size: NSSize {
                width: f64::from(header_w),
                height: header_h,
            },
        };
        // Titled (1) | Closable (2) | Resizable (8)
        let style_mask: u64 = 1 | 2 | 8;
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
        // Lock content height to HUB_HEADER_HEIGHT while allowing horizontal width resize.
        msg1_void_size(
            window,
            "setContentMinSize:",
            NSSize {
                width: f64::from(MIN_HUB_WIDTH),
                height: header_h,
            },
        );
        msg1_void_size(
            window,
            "setContentMaxSize:",
            NSSize {
                width: f64::from(MAX_HUB_WIDTH),
                height: header_h,
            },
        );

        let content_view = msg0_id(window, "contentView");
        let header_view = msg1_id_rect(
            msg0_id(header_cls, "alloc"),
            "initWithFrame:",
            NSRect {
                origin: NSPoint { x: 0.0, y: 0.0 },
                size: NSSize {
                    width: f64::from(header_w),
                    height: header_h,
                },
            },
        );
        msg1_void_id(content_view, "addSubview:", header_view);
        msg0_void(header_view, "release");

        let delegate = msg0_id(msg0_id(delegate_cls, "alloc"), "init");
        msg1_void_id(window, "setDelegate:", delegate);

        let _ = msg1_bool_id(window, "makeFirstResponder:", header_view);
        msg1_void_id(window, "makeKeyAndOrderFront:", std::ptr::null_mut());

        let bridge = DockBridge::spawn();
        let mut state = MacHubState {
            home,
            discover_hub,
            window,
            header_view,
            header_w,
            dock_h,
            entries,
            active_account,
            workers: Vec::new(),
            active_worker: 0,
            active_window_id: None,
            last_docked_bounds: None,
            dock_generation: 0,
            suppress_header_move_until: Instant::now(),
            suppress_poll_until: Instant::now(),
            bridge,
            last_refresh: Instant::now(),
            last_bounds_poll: Instant::now(),
            last_lease_owner: None,
            closing: false,
        };
        state.apply_active_selection(true);

        HUB_STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

        let timer_fn: extern "C" fn(Id, Sel, f64, Id, Sel, Id, BoolObjC) -> Id =
            std::mem::transmute(objc_msgSend as *const c_void);
        let timer = timer_fn(
            cls("NSTimer"),
            sel("timerWithTimeInterval:target:selector:userInfo:repeats:"),
            0.12,
            delegate,
            sel("onHubTimer:"),
            std::ptr::null_mut(),
            YES,
        );
        let run_loop = msg0_id(cls("NSRunLoop"), "mainRunLoop");
        let add_timer_fn: extern "C" fn(Id, Sel, Id, Id) =
            std::mem::transmute(objc_msgSend as *const c_void);
        add_timer_fn(
            run_loop,
            sel("addTimer:forMode:"),
            timer,
            nsstring("kCFRunLoopCommonModes"),
        );

        msg0_void(app, "run");

        // Teardown: stop timer, shut down CDP dock worker, keep Chrome hidden, close Hub bar.
        msg0_void(timer, "invalidate");
        msg1_void_id(window, "setDelegate:", std::ptr::null_mut());

        HUB_STATE.with(|cell| {
            if let Some(mut st) = cell.borrow_mut().take() {
                st.bridge.shutdown();
                st.hide_all_managed();
            }
        });

        msg0_void(window, "close");
        msg0_void(window, "release");
        msg0_void(delegate, "release");
        objc_autoreleasePoolPop(pool);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_chrome_bounds_roundtrip_cleanly() {
        let primary_h = 900.0;
        let visible_top = 875.0;
        let header_frame_h = 88.0;
        let header = NSRect {
            origin: NSPoint { x: 80.0, y: 780.0 },
            size: NSSize {
                width: 1280.0,
                height: header_frame_h,
            },
        };
        let chrome = appkit_header_to_chrome_bounds(header, primary_h, 740);
        assert_eq!(
            chrome,
            ChromeBounds {
                left: 80,
                top: 120,
                width: 1280,
                height: 740,
            }
        );
        let (roundtrip, adjusted) =
            chrome_bounds_to_appkit_header(chrome, primary_h, visible_top, header_frame_h);
        assert_eq!(roundtrip, header);
        assert_eq!(adjusted, None);
    }

    #[test]
    fn chrome_near_menubar_clamps_header_and_nudges_chrome_down() {
        let primary_h = 900.0;
        let visible_top = 875.0;
        let header_frame_h = 88.0;
        let chrome_at_top = ChromeBounds {
            left: 100,
            top: 25,
            width: 1200,
            height: 700,
        };
        let (header, adjusted) =
            chrome_bounds_to_appkit_header(chrome_at_top, primary_h, visible_top, header_frame_h);
        assert_eq!(header.origin.y, visible_top - header_frame_h);
        let nudged = adjusted.expect("Chrome should be nudged below clamped header");
        assert_eq!(nudged.top, (primary_h - header.origin.y) as i32);
        assert_eq!(nudged.width, 1200);
    }
}
