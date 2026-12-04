//! Cross-platform Browser Display Surface & Unified Browser Hub API.
//!
//! # Architecture Overview (Human & AI Reference)
//!
//! VolvoxCode separates **where Chrome renders** from **what the user sees**:
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────────────────┐
//! │                     VolvoxCode Browser Hub                           │
//! │  Row 1 (Accounts): [● 1: gemini] [ 2: claude ] [ 3: browser ]        │
//! │  Row 2 (Workers):  [ 1: Main ] [ 2: Worker ] [ 3: Worker ] ...       │
//! ├──────────────────────────────────────────────────────────────────────┤
//! │             Live Chrome Viewport (1280x900, 60fps MIT-SHM)           │
//! └──────────────────────────────────────────────────────────────────────┘
//!          ▲                                           ▲
//!          │ Linux: 1x1 Xvfb (4.4 MiB fixed) +         │ Win/macOS:
//!          │        XRaiseWindow per Worker tab        │ Occlusion-disabled
//!          ▼                                           │ + Win32 Cloaking /
//! ┌────────────────────────┐  ┌─────────────────────┐  │   AppKit hide()
//! │ Xvfb :99 (gemini)      │  │ Xvfb :100 (claude)  │  └──────────────────
//! │  Window Stack (1..N)   │  │  Window Stack (1..N)│
//! │  all visible @ 0,0     │  │  all visible @ 0,0  │
//! └────────────────────────┘  └─────────────────────┘
//! ```
//!
//! ## Core Guarantees
//! 1. **Always `visible` to JavaScript**: Every worker opens in its own unminimized Chrome window
//!    (`newWindow: true`). On Linux X11 (`Xvfb`), Chrome does not run native window occlusion, so
//!    stacked `1280×900` windows all stay `visible` with only 4.4 MiB of framebuffer RAM and
//!    unlimited dynamic worker scaling.
//! 2. **Zero-restart View/Hide**: Closing the Hub (`X`) or running `/account hide` never kills
//!    Chrome; open tabs, logins, and active CAPTCHA challenges remain intact.
//! 3. **Single Unified Window (Linux Hub)**: All active accounts + `/browser` share one 2-tier
//!    tabbed window (`Ctrl+1..9` accounts, `Alt+1..9` or click to `XRaiseWindow` any worker).

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::browser_host::RunningCdpMeta;

/// Raw 32-bit BGRX framebuffer snapshot captured from a display surface.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u16,
    pub height: u16,
    pub bgrx: Vec<u8>,
}

/// Mouse buttons supported by [`SurfaceInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

impl MouseButton {
    pub fn to_x11_detail(self) -> u8 {
        match self {
            MouseButton::Left => 1,
            MouseButton::Middle => 2,
            MouseButton::Right => 3,
            MouseButton::WheelUp => 4,
            MouseButton::WheelDown => 5,
        }
    }
}

/// Pixel-level frame capture abstraction (implemented by `XvfbDriver`, and extensible to
/// CDP `Page.captureScreenshot` or Win32/macOS capture backends).
pub trait SurfaceCapture {
    fn capture_rect(
        &self,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<CapturedFrame, String>;
}

/// OS-level input injection abstraction (implemented by `XvfbDriver` via `XTEST`, and
/// extensible to Win32 `SendInput`, macOS `CGEvent`, or humanized motion wrappers).
pub trait SurfaceInput {
    fn move_mouse(&self, x: i16, y: i16) -> Result<(), String>;
    fn mouse_button(
        &self,
        button: MouseButton,
        pressed: bool,
        x: i16,
        y: i16,
    ) -> Result<(), String>;
    fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String>;

    fn click(&self, button: MouseButton, x: i16, y: i16) -> Result<(), String> {
        self.move_mouse(x, y)?;
        self.mouse_button(button, true, x, y)?;
        self.mouse_button(button, false, x, y)
    }

    fn key_tap(&self, keycode: u8) -> Result<(), String> {
        self.key_event(keycode, true)?;
        self.key_event(keycode, false)
    }
}

/// Platform strategy for rendering and hiding/showing managed Chrome windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceKind {
    /// Linux (GNOME/KDE/X11/XWayland): isolated 1x1 `Xvfb` window stack + unified 2-tier Hub.
    LinuxXvfbBridge,
    /// Linux (Hyprland/Sway/i3): native compositor scratchpad workspace.
    LinuxTilingScratchpad,
    /// Linux fallback (no `Xvfb` installed): native X11 unmap / CDP minimize.
    LinuxNativeFallback,
    /// Windows: `--disable-features=CalculateNativeWinOcclusion` + Win32 transparent/toolwindow cloaking.
    WindowsCloakedVisible,
    /// macOS: `--disable-features=CalculateNativeWinOcclusion` + AppKit hide/unhide.
    MacOsOcclusionDisabled,
    /// Headless server/container: `--headless=new`.
    Headless,
}

/// How `create_tab` opens additional worker pages for the active surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetWindowPolicy {
    /// Traditional background tabs inside one Chrome window.
    SingleWindowTabs,
    /// Independent Chrome windows (`newWindow: true`, all simultaneously `visible`).
    SeparateVisibleWindows,
}

/// Structured display-surface metadata persisted inside `RunningCdpMeta`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserSurfaceMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xvfb_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xvfb_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_pid: Option<u32>,
    #[serde(default = "default_width")]
    pub width: u32,
    #[serde(default = "default_height")]
    pub height: u32,
}

fn default_width() -> u32 {
    1280
}
fn default_height() -> u32 {
    900
}

impl Default for BrowserSurfaceMeta {
    fn default() -> Self {
        Self {
            account_label: None,
            xvfb_pid: None,
            xvfb_display: None,
            viewer_pid: None,
            width: default_width(),
            height: default_height(),
        }
    }
}

pub const VIEWER_SUBCOMMAND: &str = "__browser-viewer";

pub const HUB_ACCOUNT_BAR_HEIGHT: u16 = 32;
pub const HUB_WORKER_BAR_HEIGHT: u16 = 28;
pub const HUB_HEADER_HEIGHT: u16 = HUB_ACCOUNT_BAR_HEIGHT + HUB_WORKER_BAR_HEIGHT;

pub const HUB_COLOR_ACCOUNT_BG: u32 = 0x16171D;
pub const HUB_COLOR_ACCOUNT_ACTIVE: u32 = 0x262936;
pub const HUB_COLOR_ACCOUNT_INACTIVE: u32 = 0x1C1E26;
pub const HUB_COLOR_ACCOUNT_ACCENT: u32 = 0x7AA2F7;

pub const HUB_COLOR_WORKER_BG: u32 = 0x1E2029;
pub const HUB_COLOR_WORKER_ACTIVE: u32 = 0x303547;
pub const HUB_COLOR_WORKER_INACTIVE: u32 = 0x242733;
pub const HUB_COLOR_WORKER_ACCENT: u32 = 0x9ECE6A;

pub const HUB_COLOR_BORDER: u32 = 0x323646;
pub const HUB_COLOR_TEXT_ACTIVE: u32 = 0xF5F7FF;
pub const HUB_COLOR_TEXT_INACTIVE: u32 = 0x9AA2B8;

/// Hit-test result for the shared 2-tier Browser Hub header bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HubHeaderClick {
    Account(usize),
    Worker(usize),
    None,
}

pub fn hub_tab_width(view_width: u16, count: usize, min_w: u16, max_w: u16) -> u16 {
    if count == 0 {
        return view_width;
    }
    (view_width / (count as u16)).clamp(min_w, max_w)
}

pub fn hub_header_hit_test(
    x: i16,
    y: i16,
    view_width: u16,
    account_count: usize,
    worker_count: usize,
) -> HubHeaderClick {
    if x < 0 || y < 0 {
        return HubHeaderClick::None;
    }
    let ux = x as u16;
    let uy = y as u16;
    if uy < HUB_ACCOUNT_BAR_HEIGHT {
        let w = hub_tab_width(view_width, account_count, 110, 190);
        let idx = (ux / w.max(1)) as usize;
        if idx < account_count {
            return HubHeaderClick::Account(idx);
        }
        return HubHeaderClick::None;
    }
    if uy < HUB_HEADER_HEIGHT {
        let w = hub_tab_width(view_width, worker_count.max(1), 84, 160);
        let idx = (ux / w.max(1)) as usize;
        if idx < worker_count {
            return HubHeaderClick::Worker(idx);
        }
    }
    HubHeaderClick::None
}

pub fn format_hub_title(label: &str, worker_idx: usize, worker_total: usize) -> String {
    if worker_total > 1 {
        format!(
            "VolvoxCode Browser — {} [Window {}/{}] (close hides)",
            label,
            worker_idx + 1,
            worker_total
        )
    } else {
        format!("VolvoxCode Browser — {} (close hides)", label)
    }
}

pub fn truncate_tab_label(label: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = label.chars().count();
    if count <= max_chars {
        return label.to_string();
    }
    let keep = max_chars.saturating_sub(2);
    let prefix: String = label.chars().take(keep).collect();
    format!("{prefix}..")
}

/// One account/browser entry displayed as a top-level tab in the Unified Browser Hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserHubEntry {
    pub port: u16,
    pub pid: u32,
    pub label: String,
    pub xvfb_display: String,
    pub width: u32,
    pub height: u32,
}

/// Derives a clean, human-readable account label from a managed profile path.
pub fn derive_account_label(user_data_dir: &str, port: u16) -> String {
    Path::new(user_data_dir)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.chars().count() > 18 {
                let prefix: String = s.chars().take(16).collect();
                format!("{prefix}..")
            } else {
                s.to_string()
            }
        })
        .unwrap_or_else(|| format!("port-{port}"))
}

/// Discovers all running Hub-eligible browsers under `home`, sorted deterministically by port.
///
/// - **Linux**: Xvfb-backed browsers whose `Xvfb` process is still alive.
/// - **Windows / macOS**: non-headless GUI browsers with an active process/port metadata entry.
pub fn list_hub_entries_in(home: &Path) -> Vec<BrowserHubEntry> {
    let Ok(entries) = fs::read_dir(home) else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("cdp-port-") && name.ends_with(".json")) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<RunningCdpMeta>(&raw) else {
            continue;
        };
        if meta.port == 0 || meta.headless {
            continue;
        }
        #[cfg(target_os = "linux")]
        let xvfb_display = {
            let Some(display) = meta.surface.xvfb_display.clone() else {
                continue;
            };
            if let Some(xpid) = meta.surface.xvfb_pid {
                if !crate::browser_x11::pid_is_alive_with_cmdline(xpid, "Xvfb") {
                    continue;
                }
            }
            display
        };
        #[cfg(not(target_os = "linux"))]
        let xvfb_display = {
            if meta.pid != 0 && !process_is_alive(meta.pid) {
                continue;
            }
            meta.surface.xvfb_display.clone().unwrap_or_default()
        };
        let label = meta
            .surface
            .account_label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| derive_account_label(&meta.user_data_dir, meta.port));
        result.push(BrowserHubEntry {
            port: meta.port,
            pid: meta.pid,
            label,
            xvfb_display,
            width: meta.surface.width.max(320),
            height: meta.surface.height.max(240),
        });
    }
    result.sort_by_key(|e| e.port);
    result
}

pub fn list_hub_entries() -> Vec<BrowserHubEntry> {
    list_hub_entries_in(&crate::browser_host::volvoxcode_home())
}

// --- Singleton Hub Viewer Coordination Files ---

fn hub_pid_path(home: &Path) -> PathBuf {
    home.join("browser-hub-viewer.pid")
}

fn hub_focus_path(home: &Path) -> PathBuf {
    home.join("browser-hub-focus.port")
}

fn hub_stop_path(home: &Path) -> PathBuf {
    home.join("browser-hub-stop")
}

pub fn read_hub_viewer_pid_in(home: &Path) -> Option<u32> {
    fs::read_to_string(hub_pid_path(home))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&pid| pid > 0)
}

pub fn write_hub_viewer_pid_in(home: &Path, pid: u32) {
    let path = hub_pid_path(home);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, pid.to_string());
}

/// Clears any stale `browser-hub-stop` sentinel. Call only from the parent process right before
/// spawning a fresh Hub viewer so a newly launched child never erases a concurrent `/account hide`.
pub fn clear_hub_stop_request_in(home: &Path) {
    let _ = fs::remove_file(hub_stop_path(home));
}

pub fn clear_hub_viewer_pid_in(home: &Path) {
    let _ = fs::remove_file(hub_pid_path(home));
    let _ = fs::remove_file(hub_focus_path(home));
    let _ = fs::remove_file(hub_stop_path(home));
}

/// Removes the Hub PID file only if it still belongs to `expected_pid`,
/// preventing a closing/duplicate viewer from clobbering a live Hub's PID file.
pub fn clear_hub_viewer_pid_if_matches_in(home: &Path, expected_pid: u32) {
    if read_hub_viewer_pid_in(home) == Some(expected_pid) {
        clear_hub_viewer_pid_in(home);
    }
}

pub fn request_hub_focus_in(home: &Path, port: u16) {
    let path = hub_focus_path(home);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, port.to_string());
}

pub fn take_hub_focus_request_in(home: &Path) -> Option<u16> {
    let path = hub_focus_path(home);
    let port = fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<u16>().ok())
        .filter(|&p| p > 0)?;
    let _ = fs::remove_file(&path);
    Some(port)
}

// --- Embedded App Icons (generated by `make icons` from `src/tui/logo.rs`) ---

/// Multi-size transparent Windows/Linux ICO (16, 32, 48, 64, 128, 256px PNG frames).
pub const HUB_ICON_ICO: &[u8] = include_bytes!("../assets/icons/volvox.ico");

/// Multi-size transparent macOS ICNS (16..1024px PNG frames).
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub const HUB_ICON_ICNS: &[u8] = include_bytes!("../assets/icons/volvox.icns");

/// Extracts the PNG payload from a multi-size ICO matching `target_size` (or the closest
/// available frame if an exact match is absent).
pub fn ico_png_frame(ico: &[u8], target_size: u32) -> Option<&[u8]> {
    if ico.len() < 6 || &ico[0..4] != &[0, 0, 1, 0] {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if ico.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<(u32, &[u8])> = None;
    for idx in 0..count {
        let entry = &ico[6 + idx * 16..6 + (idx + 1) * 16];
        let w = if entry[0] == 0 {
            256u32
        } else {
            u32::from(entry[0])
        };
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        if offset.checked_add(size).is_none_or(|end| end > ico.len()) {
            continue;
        }
        let payload = &ico[offset..offset + size];
        if payload.len() < 8 || &payload[..8] != &[137, 80, 78, 71, 13, 10, 26, 10] {
            continue;
        }
        let diff = w.abs_diff(target_size);
        if best.is_none_or(|(best_diff, _)| diff < best_diff) {
            best = Some((diff, payload));
        }
    }
    best.map(|(_, payload)| payload)
}

/// Decodes an 8-bit RGBA PNG (non-interlaced, filter 0) into X11 `_NET_WM_ICON`
/// `[width, height, ARGB...]` 32-bit words.
#[cfg(any(target_os = "linux", test))]
pub fn png_to_net_wm_icon_words(png: &[u8]) -> Option<Vec<u32>> {
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    if png.len() < 8 || &png[..8] != &[137, 80, 78, 71, 13, 10, 26, 10] {
        return None;
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut idat = Vec::new();
    while pos + 12 <= png.len() {
        let len = u32::from_be_bytes([png[pos], png[pos + 1], png[pos + 2], png[pos + 3]]) as usize;
        let tag = &png[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len)?;
        if data_end + 4 > png.len() {
            return None;
        }
        let data = &png[data_start..data_end];
        match tag {
            b"IHDR" if data.len() == 13 => {
                width = u32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                height = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
                // Require 8-bit RGBA, non-interlaced.
                if data[8] != 8 || data[9] != 6 || data[12] != 0 {
                    return None;
                }
            }
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4;
    }
    if width == 0 || height == 0 || idat.is_empty() {
        return None;
    }
    let stride = (width as usize).checked_mul(4)?;
    let expected = (height as usize).checked_mul(stride + 1)?;
    let mut raw = Vec::with_capacity(expected);
    ZlibDecoder::new(idat.as_slice())
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() != expected {
        return None;
    }

    let mut words = Vec::with_capacity(2 + (width as usize) * (height as usize));
    words.push(width);
    words.push(height);
    for y in 0..(height as usize) {
        let row = &raw[y * (stride + 1)..(y + 1) * (stride + 1)];
        if row[0] != 0 {
            return None;
        }
        for px in row[1..].chunks_exact(4) {
            let argb = (u32::from(px[3]) << 24)
                | (u32::from(px[0]) << 16)
                | (u32::from(px[1]) << 8)
                | u32::from(px[2]);
            words.push(argb);
        }
    }
    Some(words)
}

/// Builds a multi-size X11 `_NET_WM_ICON` payload (32x32 + 64x64) from `HUB_ICON_ICO`.
#[cfg(any(target_os = "linux", test))]
pub fn hub_net_wm_icon_data() -> Vec<u32> {
    let mut combined = Vec::new();
    for size in [32u32, 64u32] {
        if let Some(png) = ico_png_frame(HUB_ICON_ICO, size) {
            if let Some(words) = png_to_net_wm_icon_words(png) {
                combined.extend_from_slice(&words);
            }
        }
    }
    combined
}

pub fn request_hub_stop_in(home: &Path) {
    let path = hub_stop_path(home);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::write(path, "stop");
}

pub fn take_hub_stop_request_in(home: &Path) -> bool {
    let path = hub_stop_path(home);
    if path.exists() {
        let _ = fs::remove_file(&path);
        true
    } else {
        false
    }
}

pub fn process_is_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(target_os = "windows")]
    {
        win32_surface::is_process_alive(pid)
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        let _ = pid;
        false
    }
}

#[cfg(target_os = "macos")]
fn macos_pid_matches_current_exe(pid: u32) -> bool {
    extern "C" {
        fn proc_pidpath(
            pid: libc::c_int,
            buffer: *mut std::ffi::c_void,
            buffersize: u32,
        ) -> libc::c_int;
    }
    let mut buf = [0u8; 4096];
    let len = unsafe {
        proc_pidpath(
            pid as libc::c_int,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
        )
    };
    if len <= 0 {
        return false;
    }
    let proc_path = PathBuf::from(String::from_utf8_lossy(&buf[..len as usize]).into_owned());
    let Some(proc_name) = proc_path.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let Ok(cur_exe) = std::env::current_exe() else {
        return false;
    };
    let Some(cur_name) = cur_exe.file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    proc_name == cur_name
}

pub fn is_hub_viewer_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        crate::browser_x11::pid_is_alive_with_cmdline(pid, VIEWER_SUBCOMMAND)
    }
    #[cfg(target_os = "windows")]
    {
        win32_surface::is_hub_viewer_process(pid)
    }
    #[cfg(target_os = "macos")]
    {
        process_is_alive(pid) && macos_pid_matches_current_exe(pid)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        process_is_alive(pid)
    }
}

pub fn stop_hub_viewer_gracefully(home: &Path, pid: u32) {
    if pid == 0 || !is_hub_viewer_alive(pid) {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = home;
        crate::browser_x11::terminate_pid_if_cmdline_contains(pid, VIEWER_SUBCOMMAND);
    }
    #[cfg(not(target_os = "linux"))]
    {
        request_hub_stop_in(home);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
        while std::time::Instant::now() < deadline {
            if !is_hub_viewer_alive(pid) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        // Re-verify process identity right before forceful termination to prevent PID-reuse kills.
        if !is_hub_viewer_alive(pid) {
            return;
        }
        #[cfg(target_os = "macos")]
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGTERM);
        }
        #[cfg(target_os = "windows")]
        win32_surface::terminate_process_if_hub_viewer(pid);
    }
}

/// Selects the active `SurfaceKind` for the current OS and desktop environment.
pub fn detect_surface_kind(has_gui: bool, explicit_xvfb: bool) -> SurfaceKind {
    #[cfg(target_os = "linux")]
    {
        if explicit_xvfb {
            return SurfaceKind::LinuxXvfbBridge;
        }
        if !has_gui {
            return SurfaceKind::Headless;
        }
        if crate::browser_x11::has_tiling_scratchpad_wm() {
            return SurfaceKind::LinuxTilingScratchpad;
        }
        if crate::browser_x11::has_host_x11_display() && crate::browser_x11::which_xvfb().is_some()
        {
            return SurfaceKind::LinuxXvfbBridge;
        }
        SurfaceKind::LinuxNativeFallback
    }
    #[cfg(target_os = "windows")]
    {
        let _ = explicit_xvfb;
        if has_gui {
            SurfaceKind::WindowsCloakedVisible
        } else {
            SurfaceKind::Headless
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = explicit_xvfb;
        if has_gui {
            SurfaceKind::MacOsOcclusionDisabled
        } else {
            SurfaceKind::Headless
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = (has_gui, explicit_xvfb);
        SurfaceKind::Headless
    }
}

/// Chrome CLI flags required by a `SurfaceKind` to keep backgrounded/stacked windows `visible`
/// to JavaScript without timer throttling.
pub fn chrome_surface_flags(kind: SurfaceKind) -> &'static [&'static str] {
    match kind {
        SurfaceKind::WindowsCloakedVisible | SurfaceKind::MacOsOcclusionDisabled => &[
            "--disable-features=CalculateNativeWinOcclusion",
            "--disable-backgrounding-occluded-windows",
            "--disable-background-timer-throttling",
            "--disable-renderer-backgrounding",
        ],
        SurfaceKind::LinuxXvfbBridge => &[
            "--ozone-platform=x11",
            "--window-position=0,0",
            "--disable-backgrounding-occluded-windows",
            "--disable-background-timer-throttling",
            "--disable-renderer-backgrounding",
        ],
        SurfaceKind::Headless => &["--headless=new"],
        SurfaceKind::LinuxTilingScratchpad | SurfaceKind::LinuxNativeFallback => &[],
    }
}

/// True when the surface keeps Chrome unminimized (`normal` state) and hides it via
/// OS-level cloaking/isolation instead of `--start-minimized`.
pub fn prefers_unminimized_hide(kind: SurfaceKind) -> bool {
    matches!(
        kind,
        SurfaceKind::LinuxXvfbBridge
            | SurfaceKind::WindowsCloakedVisible
            | SurfaceKind::MacOsOcclusionDisabled
    )
}

/// Resolves the target creation policy for an already-running browser instance.
pub fn target_window_policy(meta: Option<&RunningCdpMeta>) -> TargetWindowPolicy {
    let Some(m) = meta else {
        return TargetWindowPolicy::SingleWindowTabs;
    };
    if m.headless {
        return TargetWindowPolicy::SingleWindowTabs;
    }

    #[cfg(target_os = "linux")]
    if m.surface.xvfb_display.is_some() {
        return TargetWindowPolicy::SeparateVisibleWindows;
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        TargetWindowPolicy::SeparateVisibleWindows
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    TargetWindowPolicy::SingleWindowTabs
}

// ============================================================================
// Windows Cloaked-Visible Backend (WS_EX_TOOLWINDOW + WS_EX_LAYERED alpha=0)
// ============================================================================

#[cfg(target_os = "windows")]
mod win32_surface {
    use super::{MouseButton, SurfaceInput};
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT, STILL_ACTIVE},
        System::Threading::{
            GetCurrentThreadId, GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW,
            TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        },
        UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
        UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
            MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
            MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
            MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT,
        },
        UI::WindowsAndMessaging::{
            DispatchMessageW, EnumChildWindows, EnumWindows, GetAncestor, GetClassNameW,
            GetMessageW, GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect,
            GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
            IsWindowVisible, IsZoomed, PeekMessageW, PostThreadMessageW, SetForegroundWindow,
            SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW, SetWindowPos, ShowWindow,
            TranslateMessage, CHILDID_SELF, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, GA_PARENT,
            GWL_EXSTYLE, GWL_STYLE, GW_OWNER, HWND_BOTTOM, HWND_TOP, LWA_ALPHA, MSG, OBJID_WINDOW,
            PM_NOREMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SWP_NOZORDER, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW, WINEVENT_OUTOFCONTEXT, WM_QUIT,
            WM_USER, WS_CAPTION, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_LAYERED,
            WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MAXIMIZEBOX, WS_MINIMIZEBOX,
            WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
        },
    };

    pub struct Win32SendInput;

    fn to_virtual_abs(x: i16, y: i16) -> (i32, i32) {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let ax = ((i32::from(x) - vx) * 65535) / vw;
            let ay = ((i32::from(y) - vy) * 65535) / vh;
            (ax.clamp(0, 65535), ay.clamp(0, 65535))
        }
    }

    impl SurfaceInput for Win32SendInput {
        fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(x, y);
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe {
                SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
            }
            Ok(())
        }

        fn mouse_button(
            &self,
            button: MouseButton,
            pressed: bool,
            x: i16,
            y: i16,
        ) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(x, y);
            let flag = match (button, pressed) {
                (MouseButton::Left, true) => MOUSEEVENTF_LEFTDOWN,
                (MouseButton::Left, false) => MOUSEEVENTF_LEFTUP,
                (MouseButton::Right, true) => MOUSEEVENTF_RIGHTDOWN,
                (MouseButton::Right, false) => MOUSEEVENTF_RIGHTUP,
                (MouseButton::Middle, true) => MOUSEEVENTF_MIDDLEDOWN,
                (MouseButton::Middle, false) => MOUSEEVENTF_MIDDLEUP,
                (MouseButton::WheelUp | MouseButton::WheelDown, _) => {
                    return Err("wheel events are not supported via Win32 mouse_button".into());
                }
            };
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: flag | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe {
                SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
            }
            Ok(())
        }

        fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
            let input = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: u16::from(keycode),
                        wScan: 0,
                        dwFlags: if pressed { 0 } else { KEYEVENTF_KEYUP },
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe {
                SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
            }
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct CloakedWindow {
        hwnd: isize,
        orig_ex_style: isize,
    }

    fn cloaked_windows() -> &'static Mutex<HashMap<u16, Vec<CloakedWindow>>> {
        static CACHE: OnceLock<Mutex<HashMap<u16, Vec<CloakedWindow>>>> = OnceLock::new();
        CACHE.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub fn clear_cache(port: u16) {
        if let Ok(mut map) = cloaked_windows().lock() {
            map.remove(&port);
        }
    }

    fn collect_chrome_windows(pid: u32, only_visible: bool) -> Vec<isize> {
        struct CollectCtx {
            pid: u32,
            only_visible: bool,
            handles: Vec<isize>,
        }

        unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam as *mut CollectCtx);
            let mut win_pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid != ctx.pid || !GetWindow(hwnd, GW_OWNER).is_null() {
                return 1;
            }
            if ctx.only_visible && IsWindowVisible(hwnd) == 0 {
                return 1;
            }
            let mut class_buf = [0u16; 64];
            let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if len <= 0 {
                return 1;
            }
            let class_name = String::from_utf16_lossy(&class_buf[..len as usize]);
            if class_name != "Chrome_WidgetWin_1" {
                return 1;
            }
            if !ctx.only_visible && GetWindowTextLengthW(hwnd) <= 0 {
                return 1;
            }
            ctx.handles.push(hwnd as isize);
            1
        }

        let mut ctx = CollectCtx {
            pid,
            only_visible,
            handles: Vec::new(),
        };
        unsafe {
            EnumWindows(Some(enum_proc), &mut ctx as *mut CollectCtx as LPARAM);
        }
        ctx.handles
    }

    pub fn is_process_alive(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32;
            CloseHandle(handle);
            ok
        }
    }

    fn process_image_matches_current_exe(handle: windows_sys::Win32::Foundation::HANDLE) -> bool {
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 || len == 0 {
            return false;
        }
        let proc_path = std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        let Some(proc_name) = proc_path.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        let Ok(cur_exe) = std::env::current_exe() else {
            return false;
        };
        let Some(cur_name) = cur_exe.file_name().and_then(|s| s.to_str()) else {
            return false;
        };
        proc_name.eq_ignore_ascii_case(cur_name)
    }

    pub fn is_hub_viewer_process(pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return false;
            }
            let mut code = 0u32;
            let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32;
            let matches = alive && process_image_matches_current_exe(handle);
            CloseHandle(handle);
            matches
        }
    }

    pub fn terminate_process_if_hub_viewer(pid: u32) {
        if pid == 0 {
            return;
        }
        unsafe {
            let handle = OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE,
                0,
                pid,
            );
            if !handle.is_null() {
                let mut code = 0u32;
                let alive =
                    GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE as u32;
                if alive && process_image_matches_current_exe(handle) {
                    let _ = TerminateProcess(handle, 0);
                }
                CloseHandle(handle);
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct WinChromeWindow {
        pub hwnd: isize,
        pub label: String,
    }

    pub fn list_chrome_windows_with_titles(pid: u32) -> Vec<WinChromeWindow> {
        list_chrome_windows_with_titles_in(pid, None)
    }

    /// Collects direct `Chrome_WidgetWin_1` children of `parent` owned by `pid` (windows the
    /// Hub has already embedded via `embed_hwnd`).
    fn collect_embedded_chrome_windows(pid: u32, parent: HWND) -> Vec<isize> {
        struct ChildCtx {
            pid: u32,
            parent: HWND,
            handles: Vec<isize>,
        }
        unsafe extern "system" fn child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let ctx = &mut *(lparam as *mut ChildCtx);
            if GetAncestor(hwnd, GA_PARENT) != ctx.parent {
                return 1;
            }
            let mut win_pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid != ctx.pid {
                return 1;
            }
            let mut class_buf = [0u16; 64];
            let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
            if len <= 0
                || String::from_utf16_lossy(&class_buf[..len as usize]) != "Chrome_WidgetWin_1"
            {
                return 1;
            }
            ctx.handles.push(hwnd as isize);
            1
        }
        let mut ctx = ChildCtx {
            pid,
            parent,
            handles: Vec::new(),
        };
        unsafe {
            EnumChildWindows(
                parent,
                Some(child_proc),
                &mut ctx as *mut ChildCtx as LPARAM,
            );
        }
        ctx.handles
    }

    /// Lists top-level Chrome windows of `pid` plus those already embedded in `parent`.
    pub fn list_chrome_windows_with_titles_in(
        pid: u32,
        parent: Option<isize>,
    ) -> Vec<WinChromeWindow> {
        let mut handles = collect_chrome_windows(pid, false);
        if let Some(p) = parent {
            handles.extend(collect_embedded_chrome_windows(pid, p as HWND));
        }
        handles.sort_unstable();
        handles.dedup();
        handles
            .into_iter()
            .enumerate()
            .map(|(idx, raw)| {
                let hwnd = raw as HWND;
                let mut label = String::new();
                unsafe {
                    let len = GetWindowTextLengthW(hwnd);
                    if len > 0 {
                        let mut buf = vec![0u16; (len as usize) + 1];
                        let copied = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                        if copied > 0 {
                            let raw_title = String::from_utf16_lossy(&buf[..copied as usize]);
                            let trimmed = raw_title
                                .strip_suffix(" - Google Chrome")
                                .or_else(|| raw_title.strip_suffix(" - Chromium"))
                                .or_else(|| raw_title.strip_suffix(" - Microsoft Edge"))
                                .or_else(|| raw_title.strip_suffix(" - Brave"))
                                .unwrap_or(&raw_title)
                                .trim();
                            if !trimmed.is_empty() {
                                label = trimmed.to_string();
                            }
                        }
                    }
                }
                if label.is_empty() {
                    label = if idx == 0 {
                        "Main".to_string()
                    } else {
                        format!("Worker {}", idx + 1)
                    };
                }
                WinChromeWindow { hwnd: raw, label }
            })
            .collect()
    }

    /// Returns true if `raw` is an unowned top-level `Chrome_WidgetWin_1` window (not yet
    /// embedded as a `WS_CHILD`).
    pub fn is_top_level_chrome_window(raw: isize) -> bool {
        let hwnd = raw as HWND;
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                return false;
            }
            if (GetWindowLongPtrW(hwnd, GWL_STYLE) & (WS_CHILD as isize)) != 0 {
                return false;
            }
            if !GetWindow(hwnd, GW_OWNER).is_null() {
                return false;
            }
            let mut class_buf = [0u16; 64];
            let len = GetClassNameW(hwnd, class_buf.as_mut_ptr(), class_buf.len() as i32);
            len > 0 && String::from_utf16_lossy(&class_buf[..len as usize]) == "Chrome_WidgetWin_1"
        }
    }

    pub fn cloak_hwnd(raw: isize) {
        let hwnd = raw as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            if (GetWindowLongPtrW(hwnd, GWL_STYLE) & (WS_CHILD as isize)) != 0 {
                return;
            }
            let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let cloaked_ex = (cur_ex & !(WS_EX_APPWINDOW as isize))
                | (WS_EX_TOOLWINDOW as isize)
                | (WS_EX_LAYERED as isize)
                | (WS_EX_TRANSPARENT as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cloaked_ex);
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
            SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    fn cloak_all_top_level_chrome_windows(pid: u32) {
        if pid == 0 {
            return;
        }
        unsafe extern "system" fn sweep_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
            let target_pid = lparam as u32;
            let mut win_pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid == target_pid && is_top_level_chrome_window(hwnd as isize) {
                cloak_hwnd(hwnd as isize);
            }
            1
        }
        unsafe {
            EnumWindows(Some(sweep_proc), pid as LPARAM);
        }
    }

    unsafe extern "system" fn launch_cloak_event_proc(
        _hook: HWINEVENTHOOK,
        _event: u32,
        hwnd: HWND,
        id_object: i32,
        id_child: i32,
        _event_thread: u32,
        _event_time: u32,
    ) {
        if hwnd.is_null() || id_object != OBJID_WINDOW || id_child != CHILDID_SELF as i32 {
            return;
        }
        if is_top_level_chrome_window(hwnd as isize) {
            cloak_hwnd(hwnd as isize);
        }
    }

    /// RAII guard that hooks `EVENT_OBJECT_CREATE` / `EVENT_OBJECT_SHOW` for a freshly spawned
    /// Chrome `pid` so its top-level `Chrome_WidgetWin_1` is cloaked (`WS_EX_TOOLWINDOW` +
    /// `WS_EX_LAYERED` alpha=0) *before* its first frame or taskbar button can appear.
    pub struct WinLaunchCloakGuard {
        thread_id: u32,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl WinLaunchCloakGuard {
        pub fn start(pid: u32) -> Self {
            if pid == 0 {
                return Self {
                    thread_id: 0,
                    handle: None,
                };
            }
            let (tx, rx) = std::sync::mpsc::sync_channel::<u32>(1);
            let handle = std::thread::Builder::new()
                .name("vxc-win-cloak-guard".into())
                .spawn(move || unsafe {
                    let mut msg: MSG = std::mem::zeroed();
                    // Force message queue creation before sending our thread ID to the parent.
                    PeekMessageW(
                        &mut msg,
                        std::ptr::null_mut(),
                        WM_USER,
                        WM_USER,
                        PM_NOREMOVE,
                    );
                    let hook = SetWinEventHook(
                        EVENT_OBJECT_CREATE,
                        EVENT_OBJECT_SHOW,
                        std::ptr::null_mut(),
                        Some(launch_cloak_event_proc),
                        pid,
                        0,
                        WINEVENT_OUTOFCONTEXT,
                    );
                    // Sweep any window already created in the tiny gap after CreateProcess.
                    cloak_all_top_level_chrome_windows(pid);
                    let _ = tx.send(GetCurrentThreadId());
                    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    if !hook.is_null() {
                        UnhookWinEvent(hook);
                    }
                })
                .ok();
            let thread_id = if handle.is_some() {
                rx.recv_timeout(std::time::Duration::from_millis(250))
                    .unwrap_or(0)
            } else {
                0
            };
            Self { thread_id, handle }
        }
    }

    impl Drop for WinLaunchCloakGuard {
        fn drop(&mut self) {
            if self.thread_id != 0 {
                unsafe {
                    PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
                }
            }
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    pub fn start_launch_cloak_guard(pid: u32) -> WinLaunchCloakGuard {
        WinLaunchCloakGuard::start(pid)
    }

    fn original_styles() -> &'static Mutex<HashMap<isize, (isize, isize)>> {
        static MAP: OnceLock<Mutex<HashMap<isize, (isize, isize)>>> = OnceLock::new();
        MAP.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Reparents a Chrome top-level window into `parent` as a borderless child (single
    /// taskbar entry) and positions it at client coords `(x, y, w, h)`. `front` raises it.
    pub fn embed_hwnd(
        raw: isize,
        parent: isize,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        front: bool,
    ) -> bool {
        let hwnd = raw as HWND;
        let parent_hwnd = parent as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return false;
            }
            let z = if front { HWND_TOP } else { HWND_BOTTOM };
            if GetAncestor(hwnd, GA_PARENT) != parent_hwnd {
                if IsZoomed(hwnd) != 0 || IsIconic(hwnd) != 0 {
                    ShowWindow(hwnd, SW_RESTORE);
                }
                let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let clean_ex = (ex
                    & !((WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED) as isize))
                    | (WS_EX_APPWINDOW as isize);
                if let Ok(mut map) = original_styles().lock() {
                    map.entry(raw)
                        .or_insert((style & !(WS_CHILD as isize), clean_ex));
                }
                let child_style = (style
                    & !((WS_POPUP
                        | WS_CAPTION
                        | WS_THICKFRAME
                        | WS_SYSMENU
                        | WS_MINIMIZEBOX
                        | WS_MAXIMIZEBOX) as isize))
                    | ((WS_CHILD | WS_CLIPSIBLINGS) as isize);
                let child_ex = ex
                    & !((WS_EX_APPWINDOW | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED)
                        as isize);
                let was_layered = (ex & (WS_EX_LAYERED as isize)) != 0;

                // Keep any existing WS_EX_LAYERED (alpha=0) cloak intact while reparenting and
                // moving into the Hub viewport so Chrome never flashes opaque at its old coords.
                SetWindowLongPtrW(hwnd, GWL_STYLE, child_style);
                if SetParent(hwnd, parent_hwnd).is_null() {
                    SetWindowLongPtrW(hwnd, GWL_STYLE, style);
                    return false;
                }
                SetWindowPos(
                    hwnd,
                    z,
                    x,
                    y,
                    w.max(1),
                    h.max(1),
                    SWP_SHOWWINDOW | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                if was_layered {
                    SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                }
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, child_ex);
                SetWindowPos(
                    hwnd,
                    z,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
                return true;
            }
            SetWindowPos(
                hwnd,
                z,
                x,
                y,
                w.max(1),
                h.max(1),
                SWP_SHOWWINDOW | SWP_NOACTIVATE,
            );
            true
        }
    }

    /// Detaches an embedded Chrome window back to a cloaked top-level window without flashing
    /// on screen or in the taskbar.
    pub fn detach_and_cloak_hwnd(raw: isize) {
        let hwnd = raw as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let saved = original_styles()
                .lock()
                .ok()
                .and_then(|mut m| m.remove(&raw));
            let (style, orig_ex) = saved.unwrap_or_else(|| {
                let cur = GetWindowLongPtrW(hwnd, GWL_STYLE);
                (
                    (cur & !((WS_CHILD | WS_POPUP) as isize)) | (WS_OVERLAPPEDWINDOW as isize),
                    GetWindowLongPtrW(hwnd, GWL_EXSTYLE) | (WS_EX_APPWINDOW as isize),
                )
            });
            let cloaked_ex = (orig_ex & !(WS_EX_APPWINDOW as isize))
                | (WS_EX_TOOLWINDOW as isize)
                | (WS_EX_LAYERED as isize)
                | (WS_EX_TRANSPARENT as isize);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cloaked_ex);
            SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
            SetParent(hwnd, std::ptr::null_mut());
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    /// Detaches an embedded Chrome window back to a top-level window with its original styles.
    pub fn detach_hwnd(raw: isize) {
        let hwnd = raw as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return;
            }
            let saved = original_styles()
                .lock()
                .ok()
                .and_then(|mut m| m.remove(&raw));
            SetParent(hwnd, std::ptr::null_mut());
            let (style, ex) = saved.unwrap_or_else(|| {
                let cur = GetWindowLongPtrW(hwnd, GWL_STYLE);
                (
                    (cur & !((WS_CHILD | WS_POPUP) as isize)) | (WS_OVERLAPPEDWINDOW as isize),
                    GetWindowLongPtrW(hwnd, GWL_EXSTYLE) | (WS_EX_APPWINDOW as isize),
                )
            });
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
            SetWindowPos(
                hwnd,
                HWND_BOTTOM,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    pub fn uncloak_and_dock_hwnd(
        raw: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        activate: bool,
    ) -> bool {
        let hwnd = raw as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return false;
            }
            let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let restored_ex = (cur
                & !((WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED) as isize))
                | (WS_EX_APPWINDOW as isize);
            SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, restored_ex);
            ShowWindow(
                hwnd,
                if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            let flags =
                SWP_SHOWWINDOW | SWP_FRAMECHANGED | if activate { 0 } else { SWP_NOACTIVATE };
            SetWindowPos(hwnd, HWND_TOP, x, y, width.max(320), height.max(240), flags);
            if activate {
                SetForegroundWindow(hwnd);
            }
            true
        }
    }

    pub fn get_hwnd_rect(raw: isize) -> Option<(i32, i32, i32, i32)> {
        let hwnd = raw as HWND;
        unsafe {
            if IsWindow(hwnd) == 0 {
                return None;
            }
            let mut rc: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rc) == 0 {
                return None;
            }
            Some((rc.left, rc.top, rc.right - rc.left, rc.bottom - rc.top))
        }
    }

    pub fn set_visible(port: u16, pid: u32, visible: bool) -> Result<bool, String> {
        if !visible {
            let handles = collect_chrome_windows(pid, true);
            if handles.is_empty() {
                return Ok(false);
            }
            let mut saved = cloaked_windows()
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&port))
                .unwrap_or_default();
            saved.retain(|w| unsafe { IsWindow(w.hwnd as HWND) != 0 });

            for raw in handles {
                let hwnd = raw as HWND;
                let already_saved = saved.iter().any(|w| w.hwnd == raw);
                unsafe {
                    let cur_ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    if !already_saved {
                        // Strip any pre-existing cloaking bits (e.g. after daemon restart) so
                        // restore never re-applies transparent/toolwindow cloaking.
                        let clean_ex = (cur_ex
                            & !((WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED) as isize))
                            | (WS_EX_APPWINDOW as isize);
                        saved.push(CloakedWindow {
                            hwnd: raw,
                            orig_ex_style: clean_ex,
                        });
                    }
                    let cloaked_ex = (cur_ex & !(WS_EX_APPWINDOW as isize))
                        | (WS_EX_TOOLWINDOW as isize)
                        | (WS_EX_LAYERED as isize)
                        | (WS_EX_TRANSPARENT as isize);
                    SetWindowLongPtrW(hwnd, GWL_EXSTYLE, cloaked_ex);
                    SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA);
                    SetWindowPos(
                        hwnd,
                        HWND_BOTTOM,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                    );
                }
            }
            if let Ok(mut map) = cloaked_windows().lock() {
                map.insert(port, saved);
            }
            return Ok(true);
        }

        let mut entries = cloaked_windows()
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&port))
            .unwrap_or_default();
        if entries.is_empty() {
            entries = collect_chrome_windows(pid, false)
                .into_iter()
                .map(|hwnd| CloakedWindow {
                    hwnd,
                    orig_ex_style: 0,
                })
                .collect();
        }
        if entries.is_empty() {
            return Ok(false);
        }

        let mut shown_any = false;
        for entry in entries {
            let hwnd = entry.hwnd as HWND;
            unsafe {
                if IsWindow(hwnd) == 0 {
                    continue;
                }
                let restored_ex = if entry.orig_ex_style != 0 {
                    entry.orig_ex_style
                } else {
                    let cur = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                    (cur & !((WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT | WS_EX_LAYERED) as isize))
                        | (WS_EX_APPWINDOW as isize)
                };
                SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, restored_ex);
                ShowWindow(
                    hwnd,
                    if IsIconic(hwnd) != 0 {
                        SW_RESTORE
                    } else {
                        SW_SHOW
                    },
                );
                SetWindowPos(
                    hwnd,
                    HWND_TOP,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW | SWP_FRAMECHANGED,
                );
                SetForegroundWindow(hwnd);
                shown_any = true;
            }
        }
        Ok(shown_any)
    }
}

#[cfg(target_os = "windows")]
pub fn windows_set_visible(port: u16, pid: u32, visible: bool) -> Result<bool, String> {
    win32_surface::set_visible(port, pid, visible)
}

#[cfg(target_os = "windows")]
pub fn windows_clear_cache(port: u16) {
    win32_surface::clear_cache(port);
}

#[cfg(target_os = "windows")]
pub use win32_surface::{
    cloak_hwnd as windows_cloak_hwnd, detach_and_cloak_hwnd as windows_detach_and_cloak_hwnd,
    detach_hwnd as windows_detach_hwnd, embed_hwnd as windows_embed_hwnd,
    get_hwnd_rect as windows_get_hwnd_rect,
    is_top_level_chrome_window as windows_is_top_level_chrome_window,
    list_chrome_windows_with_titles as windows_list_chrome_windows,
    list_chrome_windows_with_titles_in as windows_list_chrome_windows_in,
    start_launch_cloak_guard as windows_start_launch_cloak_guard,
    uncloak_and_dock_hwnd as windows_uncloak_and_dock_hwnd, WinChromeWindow, WinLaunchCloakGuard,
};

// ============================================================================
// macOS Backend (Occlusion-Disabled Chrome + AppKit hide/unhide)
// ============================================================================

#[cfg(target_os = "macos")]
pub fn macos_set_visible(pid: u32, visible: bool) -> Result<bool, String> {
    use std::process::Command;
    let script = if visible {
        format!(
            "ObjC.import('AppKit'); var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}); app ? (app.unhide() && (app.activateWithOptions(3), true)) : false;"
        )
    } else {
        format!(
            "ObjC.import('AppKit'); var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier({pid}); app ? app.hide() : false;"
        )
    };
    let output = Command::new("osascript")
        .args(["-l", "JavaScript", "-e", &script])
        .output()
        .map_err(|e| format!("osascript failed: {e}"))?;
    if !output.status.success() {
        return Ok(false);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
}

/// Returns an OS-level [`SurfaceInput`] driver for `port` when `/pace os` is active:
/// - **Linux**: connects `XvfbDriver` (`XTEST`) to the account's isolated `Xvfb` display (does not touch host cursor).
/// - **Windows**: returns Win32 `SendInput` driver (best for dedicated/remote `vxc server` / `mstsc` hosts).
/// - **macOS**: returns CoreGraphics `CGEvent` driver (best for dedicated hosts with Accessibility enabled).
pub fn os_input_for_port(port: u16) -> Option<Box<dyn SurfaceInput>> {
    #[cfg(target_os = "linux")]
    {
        let meta = crate::browser_host::read_cached_meta(port)?;
        let display = meta.surface.xvfb_display?;
        let driver = crate::browser_x11::XvfbDriver::connect(&display, None).ok()?;
        Some(Box::new(driver))
    }
    #[cfg(target_os = "windows")]
    {
        let meta = crate::browser_host::read_cached_meta(port)?;
        if meta.headless || meta.window_hidden {
            return None;
        }
        Some(Box::new(win32_surface::Win32SendInput))
    }
    #[cfg(target_os = "macos")]
    {
        let meta = crate::browser_host::read_cached_meta(port)?;
        if meta.headless || meta.window_hidden {
            return None;
        }
        Some(Box::new(macos_input::MacOsCgEventInput))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = port;
        None
    }
}

#[cfg(target_os = "macos")]
mod macos_input {
    use super::{MouseButton, SurfaceInput};
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGPoint {
        x: f64,
        y: f64,
    }

    const K_CG_EVENT_LEFT_MOUSE_DOWN: u32 = 1;
    const K_CG_EVENT_LEFT_MOUSE_UP: u32 = 2;
    const K_CG_EVENT_RIGHT_MOUSE_DOWN: u32 = 3;
    const K_CG_EVENT_RIGHT_MOUSE_UP: u32 = 4;
    const K_CG_EVENT_MOUSE_MOVED: u32 = 5;
    const K_CG_EVENT_OTHER_MOUSE_DOWN: u32 = 25;
    const K_CG_EVENT_OTHER_MOUSE_UP: u32 = 26;
    const K_CG_HID_EVENT_TAP: u32 = 0;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventCreateMouseEvent(
            source: *const c_void,
            mouse_type: u32,
            mouse_cursor_position: CGPoint,
            mouse_button: u32,
        ) -> *mut c_void;
        fn CGEventCreateKeyboardEvent(
            source: *const c_void,
            virtual_key: u16,
            key_down: bool,
        ) -> *mut c_void;
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CFRelease(cf: *mut c_void);
    }

    pub struct MacOsCgEventInput;

    impl SurfaceInput for MacOsCgEventInput {
        fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
            unsafe {
                let ev = CGEventCreateMouseEvent(
                    std::ptr::null(),
                    K_CG_EVENT_MOUSE_MOVED,
                    CGPoint {
                        x: f64::from(x),
                        y: f64::from(y),
                    },
                    0,
                );
                if ev.is_null() {
                    return Err("CGEventCreateMouseEvent returned null".into());
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            Ok(())
        }

        fn mouse_button(
            &self,
            button: MouseButton,
            pressed: bool,
            x: i16,
            y: i16,
        ) -> Result<(), String> {
            let (ev_type, btn_code) = match (button, pressed) {
                (MouseButton::Left, true) => (K_CG_EVENT_LEFT_MOUSE_DOWN, 0),
                (MouseButton::Left, false) => (K_CG_EVENT_LEFT_MOUSE_UP, 0),
                (MouseButton::Right, true) => (K_CG_EVENT_RIGHT_MOUSE_DOWN, 1),
                (MouseButton::Right, false) => (K_CG_EVENT_RIGHT_MOUSE_UP, 1),
                (MouseButton::Middle, true) => (K_CG_EVENT_OTHER_MOUSE_DOWN, 2),
                (MouseButton::Middle, false) => (K_CG_EVENT_OTHER_MOUSE_UP, 2),
                (MouseButton::WheelUp | MouseButton::WheelDown, _) => {
                    return Err("wheel events are not supported via macOS mouse_button".into());
                }
            };
            unsafe {
                let ev = CGEventCreateMouseEvent(
                    std::ptr::null(),
                    ev_type,
                    CGPoint {
                        x: f64::from(x),
                        y: f64::from(y),
                    },
                    btn_code,
                );
                if ev.is_null() {
                    return Err("CGEventCreateMouseEvent returned null".into());
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            Ok(())
        }

        fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
            unsafe {
                let ev = CGEventCreateKeyboardEvent(std::ptr::null(), u16::from(keycode), pressed);
                if ev.is_null() {
                    return Err("CGEventCreateKeyboardEvent returned null".into());
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_surface_flags_disable_occlusion_on_windows_and_macos() {
        let win_flags = chrome_surface_flags(SurfaceKind::WindowsCloakedVisible);
        assert!(win_flags.contains(&"--disable-features=CalculateNativeWinOcclusion"));
        assert!(win_flags.contains(&"--disable-background-timer-throttling"));
        assert!(prefers_unminimized_hide(SurfaceKind::WindowsCloakedVisible));

        let mac_flags = chrome_surface_flags(SurfaceKind::MacOsOcclusionDisabled);
        assert!(mac_flags.contains(&"--disable-features=CalculateNativeWinOcclusion"));
        assert!(prefers_unminimized_hide(
            SurfaceKind::MacOsOcclusionDisabled
        ));

        assert!(prefers_unminimized_hide(SurfaceKind::LinuxXvfbBridge));
        let linux_flags = chrome_surface_flags(SurfaceKind::LinuxXvfbBridge);
        assert!(linux_flags.contains(&"--disable-backgrounding-occluded-windows"));
        assert!(!prefers_unminimized_hide(SurfaceKind::LinuxNativeFallback));
    }

    #[test]
    fn target_window_policy_selects_separate_windows_for_xvfb_meta() {
        let meta = RunningCdpMeta {
            port: 9222,
            user_data_dir: "/tmp/gemini-main".into(),
            profile_dir: "Default".into(),
            mode: "hidden".into(),
            headless: false,
            window_hidden: true,
            xvfb: true,
            pid: 100,
            surface: BrowserSurfaceMeta {
                account_label: Some("gemini-main".into()),
                xvfb_pid: Some(101),
                xvfb_display: Some(":110".into()),
                viewer_pid: None,
                width: 1280,
                height: 900,
            },
        };
        #[cfg(target_os = "linux")]
        assert_eq!(
            target_window_policy(Some(&meta)),
            TargetWindowPolicy::SeparateVisibleWindows
        );
        #[cfg(not(target_os = "linux"))]
        let _ = meta;
    }

    #[test]
    fn hub_focus_and_pid_coordination_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_hub_viewer_pid_in(dir.path()), None);
        write_hub_viewer_pid_in(dir.path(), 4242);
        assert_eq!(read_hub_viewer_pid_in(dir.path()), Some(4242));

        request_hub_focus_in(dir.path(), 9333);
        assert_eq!(take_hub_focus_request_in(dir.path()), Some(9333));
        assert_eq!(take_hub_focus_request_in(dir.path()), None);

        assert!(!take_hub_stop_request_in(dir.path()));
        request_hub_stop_in(dir.path());
        assert!(take_hub_stop_request_in(dir.path()));
        assert!(!take_hub_stop_request_in(dir.path()));

        clear_hub_viewer_pid_if_matches_in(dir.path(), 9999);
        assert_eq!(read_hub_viewer_pid_in(dir.path()), Some(4242));

        clear_hub_viewer_pid_if_matches_in(dir.path(), 4242);
        assert_eq!(read_hub_viewer_pid_in(dir.path()), None);
    }

    #[test]
    fn shared_hub_header_hit_test_and_formatting_work_cross_platform() {
        assert_eq!(
            hub_header_hit_test(10, 12, 1280, 3, 2),
            HubHeaderClick::Account(0)
        );
        assert_eq!(
            hub_header_hit_test(200, 12, 1280, 3, 2),
            HubHeaderClick::Account(1)
        );
        assert_eq!(
            hub_header_hit_test(20, 42, 1280, 3, 2),
            HubHeaderClick::Worker(0)
        );
        assert_eq!(
            hub_header_hit_test(180, 42, 1280, 3, 2),
            HubHeaderClick::Worker(1)
        );
        assert_eq!(
            hub_header_hit_test(20, 70, 1280, 3, 2),
            HubHeaderClick::None
        );
        assert_eq!(
            format_hub_title("gemini", 1, 3),
            "VolvoxCode Browser — gemini [Window 2/3] (close hides)"
        );
        assert_eq!(truncate_tab_label("abcdef", 10), "abcdef");
        assert_eq!(truncate_tab_label("abcdefghijk", 8), "abcdef..");
    }

    #[test]
    fn derive_account_label_formats_clean_names() {
        assert_eq!(
            derive_account_label("/home/u/.volvoxcode/profiles/gemini-work", 9222),
            "gemini-work"
        );
        assert_eq!(derive_account_label("", 9222), "port-9222");
        // Multibyte UTF-8 profile names must not panic on byte boundaries.
        let korean_short =
            derive_account_label("/home/u/.volvoxcode/profiles/한글계정테스트", 9222);
        assert_eq!(korean_short, "한글계정테스트");
        let korean_long = derive_account_label(
            "/home/u/.volvoxcode/profiles/아주긴한글계정이름테스트입니다만열여덟글자초과",
            9222,
        );
        assert!(korean_long.ends_with(".."));
        assert_eq!(korean_long.chars().count(), 18);
    }

    #[test]
    fn embedded_hub_icons_decode_for_linux_windows_and_macos() {
        assert_eq!(&HUB_ICON_ICNS[..4], b"icns");
        let png32 = ico_png_frame(HUB_ICON_ICO, 32).expect("32x32 PNG in ICO");
        let words32 = png_to_net_wm_icon_words(png32).expect("decode 32x32 PNG");
        assert_eq!(words32[0], 32);
        assert_eq!(words32[1], 32);
        assert_eq!(words32.len(), 2 + 32 * 32);
        // Corner pixel is transparent; interior contains visible non-zero pixels.
        assert_eq!(words32[2] >> 24, 0);
        assert!(words32[2..].iter().any(|&argb| (argb >> 24) > 200));

        let combined = hub_net_wm_icon_data();
        assert_eq!(combined.len(), (2 + 32 * 32) + (2 + 64 * 64));
    }
}
