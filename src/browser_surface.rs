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
pub use crate::domain::BrowserDriverMode;

/// Raw 32-bit BGRX framebuffer snapshot captured from a display surface.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub width: u16,
    pub height: u16,
    pub bgrx: Vec<u8>,
}

/// Optional viewport sub-rectangle in surface pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SurfaceRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One OS-level browser window visible on a display surface (CDP-free equivalent of tabs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurfaceWindow {
    pub id: String,
    pub title: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Current controller of an interactive browser surface (prevents human/AI cursor contention).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ControlOwner {
    #[default]
    Agent,
    Human,
}

/// Cross-process control lease persisted under `<VOLVOXCODE_HOME>/browser-lease-<key>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ControlLease {
    pub owner: ControlOwner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub updated_ms: i64,
    #[serde(default)]
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

impl Default for ControlLease {
    fn default() -> Self {
        Self {
            owner: ControlOwner::Agent,
            reason: None,
            updated_ms: 0,
            generation: 0,
            token: None,
        }
    }
}

/// Identifies a running browser surface across Linux, Windows, and macOS (with or without CDP).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserSurfaceTarget {
    pub port: u16,
    pub pid: u32,
    pub xvfb_display: Option<String>,
    pub driver: BrowserDriverMode,
    pub lease_key: Option<String>,
}

/// Identifies a Hub tab to focus (matches CDP `port` when nonzero, otherwise `pid`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserHubTarget {
    pub port: u16,
    pub pid: u32,
}

impl BrowserHubTarget {
    pub fn matches(self, entry: &BrowserHubEntry) -> bool {
        if self.port != 0 {
            entry.port == self.port
        } else {
            self.pid != 0 && entry.pid == self.pid
        }
    }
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

/// Pixel-level frame capture abstraction (implemented by Linux `XvfbDriver`, Windows
/// `PrintWindow`/`BitBlt`, and macOS `CGWindowListCreateImage`).
pub trait SurfaceCapture {
    fn capture_rect(
        &self,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<CapturedFrame, String>;
}

/// OS-level input injection abstraction shared across Linux (`XTEST`), Windows (`SendInput`),
/// and macOS (`CGEvent`).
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

    fn wheel(&self, _x: i16, _y: i16, _delta_x: f64, _delta_y: f64) -> Result<(), String> {
        Err("wheel input is not implemented for this surface".into())
    }

    fn press_key(&self, _key: &str, _modifiers: &[String]) -> Result<(), String> {
        Err("named key input is not implemented for this surface".into())
    }

    fn type_text(&self, _text: &str) -> Result<(), String> {
        Err("Unicode text input is not implemented for this surface".into())
    }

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

/// Shared cross-platform browser GUI backend used by both `browser_control` (`driver = "gui"`)
/// and future CDP-free web provider adapters.
pub trait BrowserSurfaceBackend: Send + Sync {
    fn kind(&self) -> SurfaceKind;
    fn driver_mode(&self) -> BrowserDriverMode;
    fn windows(&self) -> Result<Vec<SurfaceWindow>, String>;
    fn focus_window(&self, window_id: &str) -> Result<(), String>;
    fn viewport_size(&self) -> Result<(u32, u32), String>;
    fn capture(&self, region: Option<SurfaceRegion>) -> Result<CapturedFrame, String>;
    fn with_input(
        &self,
        f: &mut dyn FnMut(&dyn SurfaceInput) -> Result<(), String>,
    ) -> Result<(), String>;
}

/// Encodes a BGRX frame (optionally cropped to `region`) as an RGB PNG without extra crates.
pub fn encode_bgrx_to_png(
    frame: &CapturedFrame,
    region: Option<SurfaceRegion>,
) -> Result<(u32, u32, Vec<u8>), String> {
    let fw = u32::from(frame.width);
    let fh = u32::from(frame.height);
    if fw == 0 || fh == 0 || frame.bgrx.len() < (fw as usize) * (fh as usize) * 4 {
        return Err("invalid BGRX framebuffer dimensions".into());
    }
    let reg = region.unwrap_or(SurfaceRegion {
        x: 0,
        y: 0,
        width: fw,
        height: fh,
    });
    if reg.width == 0
        || reg.height == 0
        || reg.width > 4096
        || reg.height > 4096
        || reg.x.saturating_add(reg.width) > fw
        || reg.y.saturating_add(reg.height) > fh
    {
        return Err("capture region must lie inside the current viewport (max 4096x4096)".into());
    }
    let mut raw = Vec::with_capacity((reg.height as usize) * (1 + (reg.width as usize) * 3));
    for row in 0..reg.height {
        raw.push(0); // PNG filter type: None
        let src_row = ((reg.y + row) as usize) * (fw as usize) * 4;
        for col in 0..reg.width {
            let off = src_row + ((reg.x + col) as usize) * 4;
            raw.push(frame.bgrx[off + 2]); // R
            raw.push(frame.bgrx[off + 1]); // G
            raw.push(frame.bgrx[off]); // B
        }
    }
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut encoder, &raw)
        .map_err(|e| format!("compress PNG scanlines: {e}"))?;
    let idat = encoder
        .finish()
        .map_err(|e| format!("finish PNG zlib stream: {e}"))?;

    let mut png = Vec::with_capacity(64 + idat.len());
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&reg.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&reg.height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 2; // RGB color type
    write_png_chunk(&mut png, b"IHDR", &ihdr);
    write_png_chunk(&mut png, b"IDAT", &idat);
    write_png_chunk(&mut png, b"IEND", &[]);
    Ok((reg.width, reg.height, png))
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut crc = crc32_update(!0u32, kind);
    crc = crc32_update(crc, data);
    out.extend_from_slice(&(!crc).to_be_bytes());
}

fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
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
    #[serde(default, skip_serializing_if = "BrowserDriverMode::is_default")]
    pub driver: BrowserDriverMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_key: Option<String>,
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
            driver: BrowserDriverMode::Cdp,
            lease_key: None,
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

// Distinct teal palette so CDP-free (`driver = "gui"`) tabs stand out immediately.
pub const HUB_COLOR_GUI_ACTIVE: u32 = 0x20332C;
pub const HUB_COLOR_GUI_INACTIVE: u32 = 0x1A2622;
pub const HUB_COLOR_GUI_ACCENT: u32 = 0x2EC4B6;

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
    LeaseToggle,
    None,
}

pub const HUB_LEASE_CHIP_WIDTH: u16 = 96;

pub fn hub_lease_chip_rect(view_width: u16) -> Option<(u16, u16, u16, u16)> {
    if view_width < HUB_LEASE_CHIP_WIDTH.saturating_add(160) {
        return None;
    }
    let w = HUB_LEASE_CHIP_WIDTH;
    let x = view_width.saturating_sub(w.saturating_add(6));
    Some((x, 4, w, HUB_ACCOUNT_BAR_HEIGHT.saturating_sub(8)))
}

pub fn hub_lease_badge_text(owner: ControlOwner) -> &'static str {
    match owner {
        ControlOwner::Human => "HUMAN [H]",
        ControlOwner::Agent => "AGENT [GUI]",
    }
}

pub fn hub_lease_badge_colors(owner: ControlOwner) -> (u32, u32, u32) {
    match owner {
        ControlOwner::Human => (0x3A2416, 0xF59E0B, 0xFDE68A),
        ControlOwner::Agent => (0x172E2A, 0x2EC4B6, 0xCCFBF1),
    }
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
        if let Some((lx, ly, lw, lh)) = hub_lease_chip_rect(view_width) {
            if ux >= lx && ux < lx.saturating_add(lw) && uy >= ly && uy < ly.saturating_add(lh) {
                return HubHeaderClick::LeaseToggle;
            }
        }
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

/// Returns `(background_rgb, accent_rgb)` for a Row 1 Hub tab.
/// CDP-free (`BrowserDriverMode::Gui`) tabs use a distinct teal palette even when inactive.
pub fn hub_account_tab_colors(driver: BrowserDriverMode, active: bool) -> (u32, u32) {
    match (driver, active) {
        (BrowserDriverMode::Gui, true) => (HUB_COLOR_GUI_ACTIVE, HUB_COLOR_GUI_ACCENT),
        (BrowserDriverMode::Gui, false) => (HUB_COLOR_GUI_INACTIVE, HUB_COLOR_GUI_ACCENT),
        (BrowserDriverMode::Cdp, true) => (HUB_COLOR_ACCOUNT_ACTIVE, HUB_COLOR_ACCOUNT_ACCENT),
        (BrowserDriverMode::Cdp, false) => (HUB_COLOR_ACCOUNT_INACTIVE, HUB_COLOR_ACCOUNT_ACCENT),
    }
}

/// Formats a Row 1 Hub tab label, tagging CDP-free (`BrowserDriverMode::Gui`) tabs explicitly.
pub fn format_hub_account_tab(idx: usize, label: &str, driver: BrowserDriverMode) -> String {
    if driver == BrowserDriverMode::Gui {
        format!("{}: {} [CDP-free]", idx + 1, label)
    } else {
        format!("{}: {}", idx + 1, label)
    }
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

pub fn format_hub_title_for_entry(
    entry: &BrowserHubEntry,
    worker_idx: usize,
    worker_total: usize,
) -> String {
    if entry.driver == BrowserDriverMode::Gui {
        format_hub_title(
            &format!("{} [CDP-free]", entry.label),
            worker_idx,
            worker_total,
        )
    } else {
        format_hub_title(&entry.label, worker_idx, worker_total)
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
    pub driver: BrowserDriverMode,
    pub lease_key: Option<String>,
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
        let is_cdp = name.starts_with("cdp-port-") && name.ends_with(".json");
        let is_gui = name.starts_with("browser-surface-") && name.ends_with(".json");
        if !(is_cdp || is_gui) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(meta) = serde_json::from_str::<RunningCdpMeta>(&raw) else {
            continue;
        };
        if (meta.port == 0 && meta.pid == 0) || meta.headless {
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
            driver: meta.surface.driver,
            lease_key: meta.surface.lease_key,
        });
    }
    result.sort_by_key(|e| (e.port == 0, e.port, e.pid));
    result
}

pub fn list_hub_entries() -> Vec<BrowserHubEntry> {
    list_hub_entries_in(&crate::browser_host::volvoxcode_home())
}

// --- Cross-Process Control Lease (`Agent` <-> `Human`) ---

pub fn sanitize_lease_key(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    for ch in raw.chars().take(64) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

fn control_lease_path_in(home: &Path, key: &str) -> PathBuf {
    home.join(format!("browser-lease-{}.json", sanitize_lease_key(key)))
}

fn control_lease_lock_path_in(home: &Path, key: &str) -> PathBuf {
    home.join(format!(".browser-lease-{}.lock", sanitize_lease_key(key)))
}

fn with_control_lease_lock<T>(home: &Path, key: &str, f: impl FnOnce() -> T) -> T {
    use fs2::FileExt;
    let _ = fs::create_dir_all(home);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(control_lease_lock_path_in(home, key))
        .ok();
    if let Some(ref file) = lock_file {
        let _ = file.lock_exclusive();
    }
    let out = f();
    if let Some(ref file) = lock_file {
        let _ = file.unlock();
    }
    out
}

pub fn read_control_lease_in(home: &Path, key: &str) -> ControlLease {
    let path = control_lease_path_in(home, key);
    let raw = match fs::read_to_string(&path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ControlLease::default(),
        Err(_) => {
            // Fail closed when a lease file exists but cannot be read.
            return ControlLease {
                owner: ControlOwner::Human,
                reason: Some("control lease file unreadable".to_string()),
                updated_ms: 0,
                generation: 0,
                token: None,
            };
        }
    };
    serde_json::from_str::<ControlLease>(&raw).unwrap_or_else(|_| ControlLease {
        owner: ControlOwner::Human,
        reason: Some("control lease file corrupt".to_string()),
        updated_ms: 0,
        generation: 0,
        token: None,
    })
}

pub fn write_control_lease_in(
    home: &Path,
    key: &str,
    owner: ControlOwner,
    reason: Option<&str>,
) -> ControlLease {
    with_control_lease_lock(home, key, || {
        let prev = read_control_lease_in(home, key);
        let lease = ControlLease {
            owner,
            reason: reason.map(str::to_owned),
            updated_ms: crate::domain::now_ms(),
            generation: prev.generation.saturating_add(1),
            token: Some(uuid::Uuid::new_v4().simple().to_string()),
        };
        let path = control_lease_path_in(home, key);
        let tmp = home.join(format!(
            ".browser-lease-{}.{}.{}.tmp",
            sanitize_lease_key(key),
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        if let Ok(json) = serde_json::to_vec(&lease) {
            if fs::write(&tmp, &json).is_ok() {
                if fs::rename(&tmp, &path).is_err() {
                    let _ = fs::remove_file(&tmp);
                    // Fallback direct write when atomic rename fails (e.g. antivirus/Windows lock).
                    let _ = fs::write(&path, &json);
                }
            }
        }
        lease
    })
}

pub fn clear_control_lease_in(home: &Path, key: &str) {
    with_control_lease_lock(home, key, || {
        let _ = fs::remove_file(control_lease_path_in(home, key));
    });
}

pub fn clear_control_lease_if_matches_in(
    home: &Path,
    key: &str,
    expected_generation: u64,
    expected_token: Option<&str>,
) {
    if expected_generation == 0 {
        return;
    }
    with_control_lease_lock(home, key, || {
        let path = control_lease_path_in(home, key);
        let Ok(raw) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(lease) = serde_json::from_str::<ControlLease>(&raw) else {
            return;
        };
        if lease.generation == expected_generation && lease.token.as_deref() == expected_token {
            let _ = fs::remove_file(path);
        }
    });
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

pub fn request_hub_focus_in(home: &Path, target: BrowserHubTarget) {
    let path = hub_focus_path(home);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(raw) = serde_json::to_string(&target) {
        let _ = fs::write(path, raw);
    }
}

pub fn take_hub_focus_request_in(home: &Path) -> Option<BrowserHubTarget> {
    let path = hub_focus_path(home);
    let raw = fs::read_to_string(&path).ok()?;
    let target = serde_json::from_str::<BrowserHubTarget>(&raw)
        .ok()
        .filter(|t| t.port > 0 || t.pid > 0)?;
    let _ = fs::remove_file(&path);
    Some(target)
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
    if ico.len() < 6 || ico[0..4] != [0, 0, 1, 0] {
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
        if payload.len() < 8 || payload[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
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

    if png.len() < 8 || png[..8] != [137, 80, 78, 71, 13, 10, 26, 10] {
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
    use super::{windows_list_chrome_windows_in, BrowserDriverMode, MouseButton, SurfaceInput};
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
            DispatchMessageW, EnumChildWindows, EnumWindows, FindWindowW, GetAncestor,
            GetClassNameW, GetMessageW, GetSystemMetrics, GetWindow, GetWindowLongPtrW,
            GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
            IsIconic, IsWindow, IsWindowVisible, IsZoomed, PeekMessageW, PostThreadMessageW,
            SetForegroundWindow, SetLayeredWindowAttributes, SetParent, SetWindowLongPtrW,
            SetWindowPos, ShowWindow, TranslateMessage, CHILDID_SELF, EVENT_OBJECT_CREATE,
            EVENT_OBJECT_SHOW, GA_PARENT, GA_ROOT, GWL_EXSTYLE, GWL_STYLE, GW_OWNER, HWND_BOTTOM,
            HWND_TOP, LWA_ALPHA, MSG, OBJID_WINDOW, PM_NOREMOVE, SM_CXVIRTUALSCREEN,
            SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SWP_FRAMECHANGED,
            SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SW_RESTORE,
            SW_SHOW, WINEVENT_OUTOFCONTEXT, WM_QUIT, WM_USER, WS_CAPTION, WS_CHILD,
            WS_CLIPSIBLINGS, WS_EX_APPWINDOW, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
            WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_OVERLAPPEDWINDOW, WS_POPUP, WS_SYSMENU,
            WS_THICKFRAME,
        },
    };

    pub struct Win32SendInput;

    fn to_virtual_abs(x: i32, y: i32) -> (i32, i32) {
        unsafe {
            let vx = i64::from(GetSystemMetrics(SM_XVIRTUALSCREEN));
            let vy = i64::from(GetSystemMetrics(SM_YVIRTUALSCREEN));
            let vw = i64::from(GetSystemMetrics(SM_CXVIRTUALSCREEN) - 1).max(1);
            let vh = i64::from(GetSystemMetrics(SM_CYVIRTUALSCREEN) - 1).max(1);
            let ax = ((i64::from(x) - vx) * 65535) / vw;
            let ay = ((i64::from(y) - vy) * 65535) / vh;
            (ax.clamp(0, 65535) as i32, ay.clamp(0, 65535) as i32)
        }
    }

    fn send_mouse_abs(dx: i32, dy: i32, flag: u32) {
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
    }

    struct Win32WindowInput {
        origin_x: i32,
        origin_y: i32,
    }

    impl SurfaceInput for Win32WindowInput {
        fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(
                self.origin_x.saturating_add(i32::from(x)),
                self.origin_y.saturating_add(i32::from(y)),
            );
            send_mouse_abs(dx, dy, MOUSEEVENTF_MOVE);
            Ok(())
        }

        fn mouse_button(
            &self,
            button: MouseButton,
            pressed: bool,
            x: i16,
            y: i16,
        ) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(
                self.origin_x.saturating_add(i32::from(x)),
                self.origin_y.saturating_add(i32::from(y)),
            );
            let flag = match (button, pressed) {
                (MouseButton::Left, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTDOWN,
                (MouseButton::Left, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTUP,
                (MouseButton::Right, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_RIGHTDOWN,
                (MouseButton::Right, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_RIGHTUP,
                (MouseButton::Middle, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_MIDDLEDOWN,
                (MouseButton::Middle, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_MIDDLEUP,
                (MouseButton::WheelUp | MouseButton::WheelDown, _) => {
                    return Err("wheel events are not supported via Win32 mouse_button".into());
                }
            };
            send_mouse_abs(dx, dy, flag);
            Ok(())
        }

        fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
            Win32SendInput.key_event(keycode, pressed)
        }

        fn wheel(&self, x: i16, y: i16, delta_x: f64, delta_y: f64) -> Result<(), String> {
            self.move_mouse(x, y)?;
            Win32SendInput.wheel_at_current(delta_x, delta_y)
        }

        fn press_key(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
            Win32SendInput.press_key(key, modifiers)
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            Win32SendInput.type_text(text)
        }
    }

    impl Win32SendInput {
        fn wheel_at_current(&self, delta_x: f64, delta_y: f64) -> Result<(), String> {
            let send = |flag: u32, amount: f64| {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: (-amount.round() as i32) as u32,
                            dwFlags: flag,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                unsafe {
                    SendInput(1, &input, std::mem::size_of::<INPUT>() as i32);
                }
            };
            if delta_y != 0.0 {
                send(0x0800, delta_y); // MOUSEEVENTF_WHEEL
            }
            if delta_x != 0.0 {
                send(0x1000, -delta_x); // MOUSEEVENTF_HWHEEL
            }
            Ok(())
        }
    }

    impl SurfaceInput for Win32SendInput {
        fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(i32::from(x), i32::from(y));
            send_mouse_abs(dx, dy, MOUSEEVENTF_MOVE);
            Ok(())
        }

        fn mouse_button(
            &self,
            button: MouseButton,
            pressed: bool,
            x: i16,
            y: i16,
        ) -> Result<(), String> {
            let (dx, dy) = to_virtual_abs(i32::from(x), i32::from(y));
            let flag = match (button, pressed) {
                (MouseButton::Left, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTDOWN,
                (MouseButton::Left, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_LEFTUP,
                (MouseButton::Right, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_RIGHTDOWN,
                (MouseButton::Right, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_RIGHTUP,
                (MouseButton::Middle, true) => MOUSEEVENTF_MOVE | MOUSEEVENTF_MIDDLEDOWN,
                (MouseButton::Middle, false) => MOUSEEVENTF_MOVE | MOUSEEVENTF_MIDDLEUP,
                (MouseButton::WheelUp | MouseButton::WheelDown, _) => {
                    return Err("wheel events are not supported via Win32 mouse_button".into());
                }
            };
            send_mouse_abs(dx, dy, flag);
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

        fn wheel(&self, x: i16, y: i16, delta_x: f64, delta_y: f64) -> Result<(), String> {
            self.move_mouse(x, y)?;
            self.wheel_at_current(delta_x, delta_y)
        }

        fn press_key(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
            let vk = win32_vk(key).ok_or_else(|| format!("unsupported Win32 key '{key}'"))?;
            let mods: Vec<u8> = modifiers.iter().filter_map(|m| win32_mod_vk(m)).collect();
            for &m in &mods {
                self.key_event(m, true)?;
            }
            self.key_event(vk, true)?;
            self.key_event(vk, false)?;
            for &m in mods.iter().rev() {
                self.key_event(m, false)?;
            }
            Ok(())
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            const KEYEVENTF_UNICODE: u32 = 0x0004;
            let units: Vec<u16> = text.encode_utf16().collect();
            for chunk in units.chunks(32) {
                let mut inputs = Vec::with_capacity(chunk.len() * 2);
                for &unit in chunk {
                    for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
                        inputs.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: 0,
                                    wScan: unit,
                                    dwFlags: flags,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                }
                if !inputs.is_empty() {
                    unsafe {
                        SendInput(
                            inputs.len() as u32,
                            inputs.as_ptr(),
                            std::mem::size_of::<INPUT>() as i32,
                        );
                    }
                }
                if units.len() > 32 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            Ok(())
        }
    }

    fn win32_mod_vk(name: &str) -> Option<u8> {
        match name {
            "Alt" => Some(0x12),
            "Control" => Some(0x11),
            "Meta" => Some(0x5B),
            "Shift" => Some(0x10),
            _ => None,
        }
    }

    fn win32_vk(key: &str) -> Option<u8> {
        match key {
            "Enter" => Some(0x0D),
            "Tab" => Some(0x09),
            "Escape" => Some(0x1B),
            "Backspace" => Some(0x08),
            "Delete" => Some(0x2E),
            "Home" => Some(0x24),
            "End" => Some(0x23),
            "PageUp" => Some(0x21),
            "PageDown" => Some(0x22),
            "ArrowLeft" => Some(0x25),
            "ArrowUp" => Some(0x26),
            "ArrowRight" => Some(0x27),
            "ArrowDown" => Some(0x28),
            "Space" | " " => Some(0x20),
            ";" | ":" => Some(0xBA),
            "=" | "+" => Some(0xBB),
            "," | "<" => Some(0xBC),
            "-" | "_" => Some(0xBD),
            "." | ">" => Some(0xBE),
            "/" | "?" => Some(0xBF),
            "`" | "~" => Some(0xC0),
            "[" | "{" => Some(0xDB),
            "\\" | "|" => Some(0xDC),
            "]" | "}" => Some(0xDD),
            "'" | "\"" => Some(0xDE),
            s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
                Some(s.as_bytes()[0].to_ascii_uppercase())
            }
            _ => None,
        }
    }

    fn find_hub_hwnd() -> Option<isize> {
        let class_name: Vec<u16> = "VolvoxCodeBrowserHubClass"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let hwnd = unsafe { FindWindowW(class_name.as_ptr(), std::ptr::null()) };
        if hwnd.is_null() {
            None
        } else {
            Some(hwnd as isize)
        }
    }

    pub struct Win32SurfaceBackend {
        pid: u32,
        driver: BrowserDriverMode,
    }

    impl Win32SurfaceBackend {
        pub fn new(pid: u32, driver: BrowserDriverMode) -> Self {
            Self { pid, driver }
        }

        fn active_hwnd(&self) -> Result<isize, String> {
            let list = windows_list_chrome_windows_in(self.pid, find_hub_hwnd());
            list.first()
                .map(|w| w.hwnd)
                .ok_or_else(|| format!("no visible Chrome window found for PID {}", self.pid))
        }
    }

    extern "system" {
        fn PrintWindow(hwnd: HWND, hdc: *mut std::ffi::c_void, flags: u32) -> BOOL;
    }

    impl super::BrowserSurfaceBackend for Win32SurfaceBackend {
        fn kind(&self) -> super::SurfaceKind {
            super::SurfaceKind::WindowsCloakedVisible
        }

        fn driver_mode(&self) -> BrowserDriverMode {
            self.driver
        }

        fn windows(&self) -> Result<Vec<super::SurfaceWindow>, String> {
            Ok(windows_list_chrome_windows_in(self.pid, find_hub_hwnd())
                .into_iter()
                .map(|w| {
                    let mut r = RECT {
                        left: 0,
                        top: 0,
                        right: 0,
                        bottom: 0,
                    };
                    unsafe {
                        GetWindowRect(w.hwnd as HWND, &mut r);
                    }
                    super::SurfaceWindow {
                        id: w.hwnd.to_string(),
                        title: w.label,
                        x: r.left,
                        y: r.top,
                        width: (r.right - r.left).max(0) as u32,
                        height: (r.bottom - r.top).max(0) as u32,
                    }
                })
                .collect())
        }

        fn focus_window(&self, window_id: &str) -> Result<(), String> {
            let hwnd: isize = window_id
                .parse()
                .map_err(|_| format!("invalid window id '{window_id}'"))?;
            unsafe {
                let target = hwnd as HWND;
                let root = GetAncestor(target, GA_ROOT);
                let activate = if root.is_null() { target } else { root };
                if IsIconic(activate) != 0 {
                    ShowWindow(activate, SW_RESTORE);
                }
                SetForegroundWindow(activate);
            }
            Ok(())
        }

        fn viewport_size(&self) -> Result<(u32, u32), String> {
            let hwnd = self.active_hwnd()?;
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            unsafe {
                GetWindowRect(hwnd as HWND, &mut r);
            }
            Ok((
                (r.right - r.left).max(1) as u32,
                (r.bottom - r.top).max(1) as u32,
            ))
        }

        fn capture(
            &self,
            region: Option<super::SurfaceRegion>,
        ) -> Result<super::CapturedFrame, String> {
            use windows_sys::Win32::Graphics::Gdi::{
                CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC,
                GetDIBits, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
                DIB_RGB_COLORS,
            };
            let hwnd = self.active_hwnd()? as HWND;
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
                return Err("GetWindowRect failed for browser window".into());
            }
            let w = r.right.saturating_sub(r.left);
            let h = r.bottom.saturating_sub(r.top);
            if w <= 0 || h <= 0 || w > i32::from(u16::MAX) || h > i32::from(u16::MAX) {
                return Err(format!(
                    "invalid browser window bounds for capture: {w}x{h}"
                ));
            }
            let byte_len = (w as usize)
                .checked_mul(h as usize)
                .and_then(|px| px.checked_mul(4))
                .ok_or("browser window capture buffer overflow")?;
            let full = unsafe {
                let hdc_screen = GetDC(std::ptr::null_mut());
                if hdc_screen.is_null() {
                    return Err("GetDC failed for browser window capture".into());
                }
                let hdc_mem = CreateCompatibleDC(hdc_screen);
                if hdc_mem.is_null() {
                    ReleaseDC(std::ptr::null_mut(), hdc_screen);
                    return Err("CreateCompatibleDC failed for browser window capture".into());
                }
                let bmp = CreateCompatibleBitmap(hdc_screen, w, h);
                if bmp.is_null() {
                    DeleteDC(hdc_mem);
                    ReleaseDC(std::ptr::null_mut(), hdc_screen);
                    return Err("CreateCompatibleBitmap failed for browser window capture".into());
                }
                let prev = SelectObject(hdc_mem, bmp);
                if prev.is_null() || prev == (-1isize as *mut _) {
                    DeleteObject(bmp);
                    DeleteDC(hdc_mem);
                    ReleaseDC(std::ptr::null_mut(), hdc_screen);
                    return Err("SelectObject failed for browser window capture".into());
                }
                let ok = PrintWindow(hwnd, hdc_mem, 2) != 0; // PW_RENDERFULLCONTENT
                let mut bi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: w,
                        biHeight: -h,
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        biSizeImage: 0,
                        biXPelsPerMeter: 0,
                        biYPelsPerMeter: 0,
                        biClrUsed: 0,
                        biClrImportant: 0,
                    },
                    bmiColors: [std::mem::zeroed(); 1],
                };
                let mut buf = vec![0u8; byte_len];
                let rows = if ok {
                    GetDIBits(
                        hdc_mem,
                        bmp,
                        0,
                        h as u32,
                        buf.as_mut_ptr() as *mut _,
                        &mut bi,
                        DIB_RGB_COLORS,
                    )
                } else {
                    0
                };
                SelectObject(hdc_mem, prev);
                DeleteObject(bmp);
                DeleteDC(hdc_mem);
                ReleaseDC(std::ptr::null_mut(), hdc_screen);
                if !ok {
                    return Err("PrintWindow failed to capture browser window".into());
                }
                if rows == 0 {
                    return Err("GetDIBits failed to read browser window pixels".into());
                }
                super::CapturedFrame {
                    width: w as u16,
                    height: h as u16,
                    bgrx: buf,
                }
            };
            match region {
                None => Ok(full),
                Some(reg) => super::crop_bgrx(&full, reg),
            }
        }

        fn with_input(
            &self,
            f: &mut dyn FnMut(&dyn SurfaceInput) -> Result<(), String>,
        ) -> Result<(), String> {
            let hwnd = self.active_hwnd()? as HWND;
            unsafe {
                let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                if (ex_style & (WS_EX_TRANSPARENT as isize)) != 0 {
                    return Err(
                        "Windows browser window is currently cloaked/hidden; open it with view before injecting OS input"
                            .into(),
                    );
                }
                let root = GetAncestor(hwnd, GA_ROOT);
                let activate = if root.is_null() { hwnd } else { root };
                if IsIconic(activate) != 0 {
                    ShowWindow(activate, SW_RESTORE);
                }
                SetForegroundWindow(activate);
            }
            std::thread::sleep(std::time::Duration::from_millis(35));
            let mut r = RECT {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            };
            if unsafe { GetWindowRect(hwnd, &mut r) } == 0 {
                return Err("GetWindowRect failed for browser window".into());
            }
            let input = Win32WindowInput {
                origin_x: r.left,
                origin_y: r.top,
            };
            f(&input)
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

pub fn crop_bgrx(frame: &CapturedFrame, reg: SurfaceRegion) -> Result<CapturedFrame, String> {
    let fw = u32::from(frame.width);
    let fh = u32::from(frame.height);
    if reg.width == 0
        || reg.height == 0
        || reg.x.saturating_add(reg.width) > fw
        || reg.y.saturating_add(reg.height) > fh
    {
        return Err("capture region must lie inside the current viewport".into());
    }
    let mut out = Vec::with_capacity((reg.width as usize) * (reg.height as usize) * 4);
    for row in 0..reg.height {
        let start = ((reg.y + row) as usize * fw as usize + reg.x as usize) * 4;
        let end = start + (reg.width as usize) * 4;
        out.extend_from_slice(&frame.bgrx[start..end]);
    }
    Ok(CapturedFrame {
        width: reg.width.min(u32::from(u16::MAX)) as u16,
        height: reg.height.min(u32::from(u16::MAX)) as u16,
        bgrx: out,
    })
}

/// Opens the shared cross-platform [`BrowserSurfaceBackend`] for a running browser target.
pub fn open_surface_backend(
    target: &BrowserSurfaceTarget,
) -> Result<Box<dyn BrowserSurfaceBackend>, String> {
    #[cfg(target_os = "linux")]
    {
        let display = target
            .xvfb_display
            .as_deref()
            .ok_or("Linux GUI browser backend requires an Xvfb display")?;
        let driver = crate::browser_x11::XvfbDriver::connect(display, None)?;
        return Ok(Box::new(crate::browser_x11::XvfbSurfaceBackend::new(
            driver,
            target.driver,
        )));
    }
    #[cfg(target_os = "windows")]
    {
        if target.pid == 0 {
            return Err("Windows GUI browser backend requires a live browser PID".into());
        }
        return Ok(Box::new(win32_surface::Win32SurfaceBackend::new(
            target.pid,
            target.driver,
        )));
    }
    #[cfg(target_os = "macos")]
    {
        if target.pid == 0 {
            return Err("macOS GUI browser backend requires a live browser PID".into());
        }
        return Ok(Box::new(macos_input::MacOsSurfaceBackend::new(
            target.pid,
            target.driver,
        )));
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        let _ = target;
        Err("GUI browser surface backend is not supported on this OS".into())
    }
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
    const K_CG_SCROLL_EVENT_UNIT_PIXEL: u32 = 0;
    const K_CG_EVENT_FLAG_MASK_SHIFT: u64 = 1 << 17;
    const K_CG_EVENT_FLAG_MASK_CONTROL: u64 = 1 << 18;
    const K_CG_EVENT_FLAG_MASK_ALTERNATE: u64 = 1 << 19;
    const K_CG_EVENT_FLAG_MASK_COMMAND: u64 = 1 << 20;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGSize {
        width: f64,
        height: f64,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CGRect {
        origin: CGPoint,
        size: CGSize,
    }

    #[allow(dead_code)]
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
        fn CGEventCreateScrollWheelEvent(
            source: *const c_void,
            units: u32,
            wheel_count: u32,
            wheel1: i32,
            wheel2: i32,
        ) -> *mut c_void;
        fn CGEventKeyboardSetUnicodeString(
            event: *mut c_void,
            string_length: usize,
            unicode_string: *const u16,
        );
        fn CGEventSetFlags(event: *mut c_void, flags: u64);
        fn CGEventPost(tap: u32, event: *mut c_void);
        fn CGWindowListCreateImage(
            screen_bounds: CGRect,
            list_option: u32,
            window_id: u32,
            image_option: u32,
        ) -> *mut c_void;
        fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
        fn CGImageGetWidth(image: *const c_void) -> usize;
        fn CGImageGetHeight(image: *const c_void) -> usize;
        fn CGImageGetBytesPerRow(image: *const c_void) -> usize;
        fn CGImageGetDataProvider(image: *const c_void) -> *const c_void;
        fn CGDataProviderCopyData(provider: *const c_void) -> *const c_void;
        fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
        fn CFDataGetLength(data: *const c_void) -> isize;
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

        fn wheel(&self, x: i16, y: i16, delta_x: f64, delta_y: f64) -> Result<(), String> {
            self.move_mouse(x, y)?;
            unsafe {
                let ev = CGEventCreateScrollWheelEvent(
                    std::ptr::null(),
                    K_CG_SCROLL_EVENT_UNIT_PIXEL,
                    2,
                    -delta_y.round() as i32,
                    -delta_x.round() as i32,
                );
                if ev.is_null() {
                    return Err("CGEventCreateScrollWheelEvent returned null".into());
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            Ok(())
        }

        fn press_key(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
            let code =
                macos_keycode(key).ok_or_else(|| format!("unsupported macOS key '{key}'"))?;
            let flags = modifiers.iter().fold(0u64, |acc, m| {
                acc | match m.as_str() {
                    "Shift" => K_CG_EVENT_FLAG_MASK_SHIFT,
                    "Control" => K_CG_EVENT_FLAG_MASK_CONTROL,
                    "Alt" => K_CG_EVENT_FLAG_MASK_ALTERNATE,
                    "Meta" => K_CG_EVENT_FLAG_MASK_COMMAND,
                    _ => 0,
                }
            });
            for down in [true, false] {
                unsafe {
                    let ev = CGEventCreateKeyboardEvent(std::ptr::null(), code, down);
                    if ev.is_null() {
                        return Err("CGEventCreateKeyboardEvent returned null".into());
                    }
                    CGEventSetFlags(ev, flags);
                    CGEventPost(K_CG_HID_EVENT_TAP, ev);
                    CFRelease(ev);
                }
            }
            Ok(())
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            // CoreGraphics truncates CGEventKeyboardSetUnicodeString payloads above ~20 UTF-16
            // code units. Chunk into <= 16-unit slices without splitting surrogate pairs.
            let utf16: Vec<u16> = text.encode_utf16().collect();
            let mut start = 0usize;
            while start < utf16.len() {
                let mut end = (start + 16).min(utf16.len());
                if end < utf16.len() && (0xD800..=0xDBFF).contains(&utf16[end - 1]) {
                    end = (end - 1).max(start + 1);
                }
                let slice = &utf16[start..end];
                for down in [true, false] {
                    unsafe {
                        let ev = CGEventCreateKeyboardEvent(std::ptr::null(), 0, down);
                        if ev.is_null() {
                            return Err("CGEventCreateKeyboardEvent returned null".into());
                        }
                        CGEventSetFlags(ev, 0);
                        CGEventKeyboardSetUnicodeString(ev, slice.len(), slice.as_ptr());
                        CGEventPost(K_CG_HID_EVENT_TAP, ev);
                        CFRelease(ev);
                    }
                }
                start = end;
                if start < utf16.len() {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                }
            }
            Ok(())
        }
    }

    struct MacOsWindowInput {
        origin_x: f64,
        origin_y: f64,
    }

    impl MacOsWindowInput {
        fn screen_point(&self, x: i16, y: i16) -> CGPoint {
            CGPoint {
                x: self.origin_x + f64::from(x),
                y: self.origin_y + f64::from(y),
            }
        }
    }

    impl SurfaceInput for MacOsWindowInput {
        fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
            unsafe {
                let ev = CGEventCreateMouseEvent(
                    std::ptr::null(),
                    K_CG_EVENT_MOUSE_MOVED,
                    self.screen_point(x, y),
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
                    self.screen_point(x, y),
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
            MacOsCgEventInput.key_event(keycode, pressed)
        }

        fn wheel(&self, x: i16, y: i16, delta_x: f64, delta_y: f64) -> Result<(), String> {
            self.move_mouse(x, y)?;
            unsafe {
                let ev = CGEventCreateScrollWheelEvent(
                    std::ptr::null(),
                    K_CG_SCROLL_EVENT_UNIT_PIXEL,
                    2,
                    -delta_y.round() as i32,
                    -delta_x.round() as i32,
                );
                if ev.is_null() {
                    return Err("CGEventCreateScrollWheelEvent returned null".into());
                }
                CGEventPost(K_CG_HID_EVENT_TAP, ev);
                CFRelease(ev);
            }
            Ok(())
        }

        fn press_key(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
            MacOsCgEventInput.press_key(key, modifiers)
        }

        fn type_text(&self, text: &str) -> Result<(), String> {
            MacOsCgEventInput.type_text(text)
        }
    }

    fn macos_keycode(key: &str) -> Option<u16> {
        match key {
            "Enter" => Some(36),
            "Tab" => Some(48),
            "Escape" => Some(53),
            "Backspace" => Some(51),
            "Delete" => Some(117),
            "Home" => Some(115),
            "End" => Some(119),
            "PageUp" => Some(116),
            "PageDown" => Some(121),
            "ArrowLeft" => Some(123),
            "ArrowRight" => Some(124),
            "ArrowDown" => Some(125),
            "ArrowUp" => Some(126),
            "Space" | " " => Some(49),
            "a" | "A" => Some(0),
            "s" | "S" => Some(1),
            "d" | "D" => Some(2),
            "f" | "F" => Some(3),
            "h" | "H" => Some(4),
            "g" | "G" => Some(5),
            "z" | "Z" => Some(6),
            "x" | "X" => Some(7),
            "c" | "C" => Some(8),
            "v" | "V" => Some(9),
            "b" | "B" => Some(11),
            "q" | "Q" => Some(12),
            "w" | "W" => Some(13),
            "e" | "E" => Some(14),
            "r" | "R" => Some(15),
            "y" | "Y" => Some(16),
            "t" | "T" => Some(17),
            "1" | "!" => Some(18),
            "2" | "@" => Some(19),
            "3" | "#" => Some(20),
            "4" | "$" => Some(21),
            "6" | "^" => Some(22),
            "5" | "%" => Some(23),
            "=" | "+" => Some(24),
            "9" | "(" => Some(25),
            "7" | "&" => Some(26),
            "-" | "_" => Some(27),
            "8" | "*" => Some(28),
            "0" | ")" => Some(29),
            "]" | "}" => Some(30),
            "o" | "O" => Some(31),
            "u" | "U" => Some(32),
            "[" | "{" => Some(33),
            "i" | "I" => Some(34),
            "p" | "P" => Some(35),
            "l" | "L" => Some(37),
            "j" | "J" => Some(38),
            "'" | "\"" => Some(39),
            "k" | "K" => Some(40),
            ";" | ":" => Some(41),
            "\\" | "|" => Some(42),
            "," | "<" => Some(43),
            "/" | "?" => Some(44),
            "n" | "N" => Some(45),
            "m" | "M" => Some(46),
            "." | ">" => Some(47),
            "`" | "~" => Some(50),
            _ => None,
        }
    }

    #[derive(Clone, Copy)]
    struct MacWindowInfo {
        wid: u32,
        bounds: CGRect,
    }

    fn find_macos_windows(pid: u32) -> Result<Vec<MacWindowInfo>, String> {
        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFArrayGetCount(array: *const c_void) -> isize;
            fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
            fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
            fn CFNumberGetValue(num: *const c_void, num_type: i32, value_ptr: *mut c_void) -> bool;
            fn CFStringCreateWithCString(
                alloc: *const c_void,
                c_str: *const std::ffi::c_char,
                encoding: u32,
            ) -> *const c_void;
        }
        const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
        const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
        const K_CG_NULL_WINDOW_ID: u32 = 0;
        const K_CF_NUMBER_SINT32_TYPE: i32 = 3;
        const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

        unsafe {
            let list = CGWindowListCopyWindowInfo(
                K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
                K_CG_NULL_WINDOW_ID,
            );
            if list.is_null() {
                return Err(format!("CGWindowListCopyWindowInfo failed for PID {pid}"));
            }
            let k_pid = CFStringCreateWithCString(
                std::ptr::null(),
                b"kCGWindowOwnerPID\0".as_ptr() as *const _,
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_num = CFStringCreateWithCString(
                std::ptr::null(),
                b"kCGWindowNumber\0".as_ptr() as *const _,
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_layer = CFStringCreateWithCString(
                std::ptr::null(),
                b"kCGWindowLayer\0".as_ptr() as *const _,
                K_CF_STRING_ENCODING_UTF8,
            );
            let k_bounds = CFStringCreateWithCString(
                std::ptr::null(),
                b"kCGWindowBounds\0".as_ptr() as *const _,
                K_CF_STRING_ENCODING_UTF8,
            );
            let count = CFArrayGetCount(list);
            let mut out = Vec::new();
            for i in 0..count {
                let dict = CFArrayGetValueAtIndex(list, i);
                if dict.is_null() {
                    continue;
                }
                let pid_ref = CFDictionaryGetValue(dict, k_pid);
                if pid_ref.is_null() {
                    continue;
                }
                let mut owner_pid: i32 = 0;
                if !CFNumberGetValue(
                    pid_ref,
                    K_CF_NUMBER_SINT32_TYPE,
                    (&mut owner_pid as *mut i32).cast(),
                ) || owner_pid != pid as i32
                {
                    continue;
                }
                let mut layer: i32 = 0;
                let layer_ref = CFDictionaryGetValue(dict, k_layer);
                if !layer_ref.is_null() {
                    let _ = CFNumberGetValue(
                        layer_ref,
                        K_CF_NUMBER_SINT32_TYPE,
                        (&mut layer as *mut i32).cast(),
                    );
                }
                if layer != 0 {
                    continue;
                }
                let wid_ref = CFDictionaryGetValue(dict, k_num);
                if wid_ref.is_null() {
                    continue;
                }
                let mut wid: i32 = 0;
                if !CFNumberGetValue(
                    wid_ref,
                    K_CF_NUMBER_SINT32_TYPE,
                    (&mut wid as *mut i32).cast(),
                ) || wid <= 0
                {
                    continue;
                }
                let mut bounds = CGRect {
                    origin: CGPoint { x: 0.0, y: 0.0 },
                    size: CGSize {
                        width: 0.0,
                        height: 0.0,
                    },
                };
                let bounds_ref = CFDictionaryGetValue(dict, k_bounds);
                if bounds_ref.is_null()
                    || !CGRectMakeWithDictionaryRepresentation(bounds_ref, &mut bounds)
                {
                    continue;
                }
                // Skip tiny utility/status windows.
                if bounds.size.width < 200.0 || bounds.size.height < 150.0 {
                    continue;
                }
                out.push(MacWindowInfo {
                    wid: wid as u32,
                    bounds,
                });
            }
            if !k_pid.is_null() {
                CFRelease(k_pid as *mut c_void);
            }
            if !k_num.is_null() {
                CFRelease(k_num as *mut c_void);
            }
            if !k_layer.is_null() {
                CFRelease(k_layer as *mut c_void);
            }
            if !k_bounds.is_null() {
                CFRelease(k_bounds as *mut c_void);
            }
            CFRelease(list as *mut c_void);
            Ok(out)
        }
    }

    fn capture_macos_pid_frame(pid: u32) -> Result<(super::CapturedFrame, f64, f64), String> {
        const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
        const K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;

        let wins = find_macos_windows(pid)?;
        let Some(win) = wins.first().copied() else {
            return Err(format!(
                "no on-screen macOS window found for PID {pid} (ensure Screen Recording permission is granted and the window is not hidden)"
            ));
        };
        let wid = win.wid;
        let logical_w = win.bounds.size.width.max(1.0);
        let logical_h = win.bounds.size.height.max(1.0);
        unsafe {
            // CGRectNull tells CoreGraphics to use the exact tight bounds of the single window.
            let cg_rect_null = CGRect {
                origin: CGPoint {
                    x: f64::INFINITY,
                    y: f64::INFINITY,
                },
                size: CGSize {
                    width: 0.0,
                    height: 0.0,
                },
            };
            let img = CGWindowListCreateImage(
                cg_rect_null,
                K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW,
                wid,
                K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING,
            );
            if img.is_null() {
                return Err(format!(
                    "CGWindowListCreateImage failed for PID {pid} window {wid} (check macOS Screen Recording permission)"
                ));
            }
            let w = CGImageGetWidth(img);
            let h = CGImageGetHeight(img);
            let bpr = CGImageGetBytesPerRow(img);
            let provider = CGImageGetDataProvider(img);
            if provider.is_null() {
                CFRelease(img);
                return Err(format!(
                    "CGImageGetDataProvider returned null for PID {pid} window {wid}"
                ));
            }
            let data = CGDataProviderCopyData(provider);
            if data.is_null() {
                CFRelease(img);
                return Err(format!(
                    "CGDataProviderCopyData returned null for PID {pid} window {wid}"
                ));
            }
            let ptr = CFDataGetBytePtr(data);
            let len = CFDataGetLength(data);
            let out_w = w.min(usize::from(u16::MAX));
            let out_h = h.min(usize::from(u16::MAX));
            let mut bgrx = vec![0u8; out_w.saturating_mul(out_h).saturating_mul(4)];
            if !ptr.is_null() && len > 0 && out_w > 0 && out_h > 0 && bpr > 0 {
                let src = std::slice::from_raw_parts(ptr, len as usize);
                for y in 0..out_h {
                    let row_off = y.saturating_mul(bpr);
                    for x in 0..out_w {
                        let s = row_off.saturating_add(x.saturating_mul(4));
                        let d = (y.saturating_mul(out_w).saturating_add(x)).saturating_mul(4);
                        if s + 3 < src.len() && d + 3 < bgrx.len() {
                            bgrx[d] = src[s];
                            bgrx[d + 1] = src[s + 1];
                            bgrx[d + 2] = src[s + 2];
                            bgrx[d + 3] = 0xFF;
                        }
                    }
                }
            }
            CFRelease(data as *mut c_void);
            CFRelease(img);
            Ok((
                super::CapturedFrame {
                    width: out_w as u16,
                    height: out_h as u16,
                    bgrx,
                },
                logical_w,
                logical_h,
            ))
        }
    }

    extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *const c_void;
    }

    pub struct MacOsSurfaceBackend {
        pid: u32,
        driver: super::BrowserDriverMode,
    }

    impl MacOsSurfaceBackend {
        pub fn new(pid: u32, driver: super::BrowserDriverMode) -> Self {
            Self { pid, driver }
        }
    }

    impl super::BrowserSurfaceBackend for MacOsSurfaceBackend {
        fn kind(&self) -> super::SurfaceKind {
            super::SurfaceKind::MacOsOcclusionDisabled
        }

        fn driver_mode(&self) -> super::BrowserDriverMode {
            self.driver
        }

        fn windows(&self) -> Result<Vec<super::SurfaceWindow>, String> {
            let wins = find_macos_windows(self.pid)?;
            Ok(wins
                .into_iter()
                .enumerate()
                .map(|(idx, w)| super::SurfaceWindow {
                    id: w.wid.to_string(),
                    title: if idx == 0 {
                        "1: Main".into()
                    } else {
                        format!("{}: Worker", idx + 1)
                    },
                    x: w.bounds.origin.x.round() as i32,
                    y: w.bounds.origin.y.round() as i32,
                    width: w.bounds.size.width.round().max(1.0) as u32,
                    height: w.bounds.size.height.round().max(1.0) as u32,
                })
                .collect())
        }

        fn focus_window(&self, _window_id: &str) -> Result<(), String> {
            let _ = super::macos_set_visible(self.pid, true)?;
            Ok(())
        }

        fn viewport_size(&self) -> Result<(u32, u32), String> {
            let wins = find_macos_windows(self.pid)?;
            let Some(win) = wins.first() else {
                return Err(format!(
                    "no on-screen macOS window found for PID {}",
                    self.pid
                ));
            };
            Ok((
                win.bounds.size.width.round().max(1.0) as u32,
                win.bounds.size.height.round().max(1.0) as u32,
            ))
        }

        fn capture(
            &self,
            region: Option<super::SurfaceRegion>,
        ) -> Result<super::CapturedFrame, String> {
            let (frame, logical_w, logical_h) = capture_macos_pid_frame(self.pid)?;
            match region {
                None => Ok(frame),
                Some(reg) => {
                    let fw = u32::from(frame.width);
                    let fh = u32::from(frame.height);
                    let sx = f64::from(fw) / logical_w.max(1.0);
                    let sy = f64::from(fh) / logical_h.max(1.0);
                    let x = ((reg.x as f64) * sx)
                        .round()
                        .clamp(0.0, f64::from(fw.saturating_sub(1)))
                        as u32;
                    let y = ((reg.y as f64) * sy)
                        .round()
                        .clamp(0.0, f64::from(fh.saturating_sub(1)))
                        as u32;
                    let w = ((reg.width as f64) * sx).round().max(1.0) as u32;
                    let h = ((reg.height as f64) * sy).round().max(1.0) as u32;
                    let scaled = super::SurfaceRegion {
                        x,
                        y,
                        width: w.min(fw.saturating_sub(x)).max(1),
                        height: h.min(fh.saturating_sub(y)).max(1),
                    };
                    super::crop_bgrx(&frame, scaled)
                }
            }
        }

        fn with_input(
            &self,
            f: &mut dyn FnMut(&dyn SurfaceInput) -> Result<(), String>,
        ) -> Result<(), String> {
            let _ = super::macos_set_visible(self.pid, true);
            std::thread::sleep(std::time::Duration::from_millis(50));
            let wins = find_macos_windows(self.pid)?;
            let Some(win) = wins.first() else {
                return Err(format!(
                    "no on-screen macOS browser window found for PID {}; open it with view before injecting OS input",
                    self.pid
                ));
            };
            let input = MacOsWindowInput {
                origin_x: win.bounds.origin.x,
                origin_y: win.bounds.origin.y,
            };
            f(&input)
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
                ..Default::default()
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

        let target = BrowserHubTarget { port: 9333, pid: 0 };
        request_hub_focus_in(dir.path(), target);
        assert_eq!(take_hub_focus_request_in(dir.path()), Some(target));
        assert_eq!(take_hub_focus_request_in(dir.path()), None);

        let gui_target = BrowserHubTarget { port: 0, pid: 5555 };
        request_hub_focus_in(dir.path(), gui_target);
        assert_eq!(take_hub_focus_request_in(dir.path()), Some(gui_target));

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
    fn control_lease_and_png_encoding_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            read_control_lease_in(dir.path(), "ws/one").owner,
            ControlOwner::Agent
        );
        write_control_lease_in(dir.path(), "ws/one", ControlOwner::Human, Some("captcha"));
        let lease = read_control_lease_in(dir.path(), "ws/one");
        assert_eq!(lease.owner, ControlOwner::Human);
        assert_eq!(lease.reason.as_deref(), Some("captcha"));
        assert_eq!(lease.generation, 1);
        assert!(lease.token.is_some());
        let newer = write_control_lease_in(dir.path(), "ws/one", ControlOwner::Agent, None);
        assert_eq!(newer.generation, 2);
        assert_ne!(newer.token, lease.token);
        // Stale generation/token must not delete a newer lease.
        clear_control_lease_if_matches_in(
            dir.path(),
            "ws/one",
            lease.generation,
            lease.token.as_deref(),
        );
        assert_eq!(read_control_lease_in(dir.path(), "ws/one").generation, 2);
        // Same generation with a different token (e.g. after corrupt-file reset) must not delete.
        clear_control_lease_if_matches_in(
            dir.path(),
            "ws/one",
            newer.generation,
            lease.token.as_deref(),
        );
        assert_eq!(read_control_lease_in(dir.path(), "ws/one").generation, 2);
        clear_control_lease_if_matches_in(
            dir.path(),
            "ws/one",
            newer.generation,
            newer.token.as_deref(),
        );
        assert_eq!(
            read_control_lease_in(dir.path(), "ws/one").owner,
            ControlOwner::Agent
        );
        assert_eq!(read_control_lease_in(dir.path(), "ws/one").generation, 0);
        // Concurrent writers must not lose generation increments under the lock file.
        std::thread::scope(|s| {
            for _ in 0..4 {
                let p = dir.path();
                s.spawn(move || {
                    for _ in 0..10 {
                        write_control_lease_in(p, "ws/race", ControlOwner::Human, None);
                    }
                });
            }
        });
        assert_eq!(read_control_lease_in(dir.path(), "ws/race").generation, 40);
        // Corrupt lease files fail closed to Human.
        std::fs::write(
            control_lease_path_in(dir.path(), "ws/corrupt"),
            b"{not-json",
        )
        .unwrap();
        assert_eq!(
            read_control_lease_in(dir.path(), "ws/corrupt").owner,
            ControlOwner::Human
        );

        let frame = CapturedFrame {
            width: 4,
            height: 3,
            bgrx: vec![0x33u8; 4 * 3 * 4],
        };
        let (w, h, png) = encode_bgrx_to_png(
            &frame,
            Some(SurfaceRegion {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            }),
        )
        .unwrap();
        assert_eq!((w, h), (2, 2));
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes(png[16..20].try_into().unwrap()), 2);
        assert_eq!(u32::from_be_bytes(png[20..24].try_into().unwrap()), 2);
        assert!(encode_bgrx_to_png(
            &frame,
            Some(SurfaceRegion {
                x: 3,
                y: 0,
                width: 2,
                height: 1
            })
        )
        .is_err());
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
        let gui_entry = BrowserHubEntry {
            port: 0,
            pid: 1234,
            label: "browser".into(),
            xvfb_display: ":118".into(),
            width: 1280,
            height: 900,
            driver: BrowserDriverMode::Gui,
            lease_key: None,
        };
        assert_eq!(
            format_hub_account_tab(0, "browser", BrowserDriverMode::Cdp),
            "1: browser"
        );
        assert_eq!(
            format_hub_account_tab(0, "browser", BrowserDriverMode::Gui),
            "1: browser [CDP-free]"
        );
        assert_eq!(
            format_hub_title_for_entry(&gui_entry, 0, 1),
            "VolvoxCode Browser — browser [CDP-free] (close hides)"
        );
        assert_eq!(
            hub_account_tab_colors(BrowserDriverMode::Gui, true),
            (HUB_COLOR_GUI_ACTIVE, HUB_COLOR_GUI_ACCENT)
        );
        assert_eq!(
            hub_account_tab_colors(BrowserDriverMode::Gui, false),
            (HUB_COLOR_GUI_INACTIVE, HUB_COLOR_GUI_ACCENT)
        );
        assert_eq!(
            hub_account_tab_colors(BrowserDriverMode::Cdp, true),
            (HUB_COLOR_ACCOUNT_ACTIVE, HUB_COLOR_ACCOUNT_ACCENT)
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
