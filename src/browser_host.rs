#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::{Mutex, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::url_lite::Url;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const DEFAULT_CDP_PORT: u16 = 9222;
pub const GEMINI_APP_URL: &str = "https://gemini.google.com/app";

#[derive(Debug, Clone)]
pub struct LaunchOptions {
    pub port: u16,
    pub profile_dir: PathBuf,
    pub profile_sub_dir: Option<String>,
    pub headless: bool,
    pub xvfb: bool,
    pub window_size: Option<(u32, u32)>,
    pub initial_url: String,
    pub detached: bool,
    pub driver: crate::domain::BrowserDriverMode,
}

impl LaunchOptions {
    pub fn for_browser(
        browser: &crate::domain::AccountBrowser,
        headless: bool,
        initial_url: impl Into<String>,
    ) -> Self {
        Self {
            port: browser.effective_port(),
            profile_dir: browser.user_data_dir.clone(),
            profile_sub_dir: browser.profile_directory.clone(),
            headless,
            xvfb: false,
            window_size: Some((1280, 900)),
            initial_url: initial_url.into(),
            detached: true,
            driver: browser.driver,
        }
    }

    pub fn headless_browser(
        browser: &crate::domain::AccountBrowser,
        initial_url: impl Into<String>,
    ) -> Self {
        Self::for_browser(browser, true, initial_url)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunningCdpMeta {
    pub port: u16,
    pub user_data_dir: String,
    pub profile_dir: String,
    pub mode: String,
    pub headless: bool,
    #[serde(default)]
    pub window_hidden: bool,
    pub xvfb: bool,
    pub pid: u32,
    #[serde(default)]
    pub surface: crate::browser_surface::BrowserSurfaceMeta,
}

impl RunningCdpMeta {
    pub fn matches_browser(&self, browser: &crate::domain::AccountBrowser) -> bool {
        let expected_sub = browser
            .profile_directory
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Default");
        let same_root = fs::canonicalize(&browser.user_data_dir)
            .ok()
            .zip(fs::canonicalize(&self.user_data_dir).ok())
            .is_some_and(|(a, b)| a == b);
        same_root && self.profile_dir.eq_ignore_ascii_case(expected_sub)
    }

    /// True when the browser is either running with `--headless` or as a GUI window
    /// currently hidden in the background via OS/CDP window hiding.
    pub fn is_hidden_or_headless(&self) -> bool {
        self.headless || self.window_hidden
    }
}

pub(crate) struct CloseTabGuard {
    pub port: u16,
    pub target_id: Option<String>,
}

impl CloseTabGuard {
    pub fn new(port: u16, target_id: impl Into<String>) -> Self {
        Self {
            port,
            target_id: Some(target_id.into()),
        }
    }
}

impl Drop for CloseTabGuard {
    fn drop(&mut self) {
        if let Some(id) = &self.target_id {
            let _ = close_tab(self.port, id);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub target_type: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub ws_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BrowserVersionInfo {
    #[serde(rename = "Browser", default)]
    pub browser: String,
    #[serde(rename = "Protocol-Version", default)]
    pub protocol_version: String,
    #[serde(rename = "User-Agent", default)]
    pub user_agent: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    pub ws_url: String,
}

#[derive(Debug)]
pub struct BrowserSession {
    pub port: u16,
    pub ws_path: String,
    pub profile_dir: PathBuf,
    pub child: Option<Child>,
    pub detached: bool,
    pub launched_new: bool,
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        if !self.detached {
            if let Some(mut child) = self.child.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
            if self.port != 0 {
                let home = volvoxcode_home();
                let cached = read_cached_meta(self.port);
                cleanup_xvfb_helpers(&home, cached.as_ref());
                remove_running_meta(self.port);
            }
        }
    }
}

pub fn volvoxcode_home() -> PathBuf {
    if let Some(dir) = std::env::var_os("VOLVOXCODE_HOME") {
        let trimmed = dir.to_string_lossy();
        let trimmed = trimmed.trim();
        if !trimmed.is_empty() {
            return crate::domain::strip_windows_verbatim_prefix(PathBuf::from(trimmed));
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    crate::domain::strip_windows_verbatim_prefix(home.join(".volvoxcode"))
}

pub fn account_profile_dir(account_id: &str) -> PathBuf {
    volvoxcode_home().join("profiles").join(account_id)
}

pub fn find_chrome_binary() -> Option<PathBuf> {
    if let Ok(path_str) = std::env::var("CHROME_BIN") {
        let trimmed = path_str.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.exists() {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        let mut bases: Vec<PathBuf> = Vec::new();
        for var in ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"] {
            if let Ok(val) = std::env::var(var) {
                let p = PathBuf::from(val);
                if !bases.contains(&p) {
                    bases.push(p);
                }
            }
        }
        for fixed in [r"C:\Program Files", r"C:\Program Files (x86)"] {
            let p = PathBuf::from(fixed);
            if !bases.contains(&p) {
                bases.push(p);
            }
        }
        let rels = [
            r"Google\Chrome\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
            r"BraveSoftware\Brave-Browser\Application\brave.exe",
            r"Chromium\Application\chrome.exe",
        ];
        for base in bases {
            for rel in rels {
                let full = base.join(rel);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
        for bin in ["chrome.exe", "msedge.exe", "brave.exe"] {
            if let Some(p) = find_in_path(bin) {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let mut app_roots = vec![PathBuf::from("/Applications")];
        if let Some(home) = std::env::var_os("HOME") {
            app_roots.push(PathBuf::from(home).join("Applications"));
        }
        let rels = [
            "Google Chrome.app/Contents/MacOS/Google Chrome",
            "Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "Chromium.app/Contents/MacOS/Chromium",
            "Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
            "Brave Browser.app/Contents/MacOS/Brave Browser",
        ];
        for root in app_roots {
            for rel in rels {
                let full = root.join(rel);
                if full.is_file() {
                    return Some(full);
                }
            }
        }
        for bin in ["google-chrome", "chromium", "msedge", "brave-browser"] {
            if let Some(p) = find_in_path(bin) {
                return Some(p);
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        let candidates = [
            "google-chrome-stable",
            "google-chrome",
            "chromium",
            "chromium-browser",
            "microsoft-edge-stable",
            "microsoft-edge",
            "brave-browser",
        ];
        for c in candidates {
            if let Some(p) = find_in_path(c) {
                return Some(p);
            }
        }
    }

    None
}

fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_env = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_env) {
        let full: PathBuf = Path::new(&dir).join(binary);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

fn cdp_meta_path_in(home: &Path, port: u16) -> PathBuf {
    home.join(format!("cdp-port-{port}.json"))
}

fn surface_meta_path_in(home: &Path, pid: u32) -> PathBuf {
    home.join(format!("browser-surface-{pid}.json"))
}

fn save_surface_meta_in(home: &Path, meta: &RunningCdpMeta) {
    let path = if meta.port != 0 {
        cdp_meta_path_in(home, meta.port)
    } else {
        surface_meta_path_in(home, meta.pid)
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let Ok(body) = serde_json::to_string_pretty(meta) else {
        return;
    };
    let tag = if meta.port != 0 {
        format!("cdp-port-{}", meta.port)
    } else {
        format!("browser-surface-{}", meta.pid)
    };
    let tmp = home.join(format!(".{tag}.{}.tmp", uuid::Uuid::new_v4().simple()));
    if fs::write(&tmp, body).is_err() || fs::rename(&tmp, &path).is_err() {
        let _ = fs::remove_file(&tmp);
    }
}

fn save_running_meta_in(home: &Path, meta: &RunningCdpMeta) {
    save_surface_meta_in(home, meta);
}

fn remove_surface_meta_in(home: &Path, pid: u32) {
    let _ = fs::remove_file(surface_meta_path_in(home, pid));
}

pub fn save_running_meta(meta: &RunningCdpMeta) {
    save_running_meta_in(&volvoxcode_home(), meta);
}

fn remove_running_meta_in(home: &Path, port: u16) {
    let _ = fs::remove_file(cdp_meta_path_in(home, port));
}

pub fn remove_running_meta(port: u16) {
    remove_running_meta_in(&volvoxcode_home(), port);
}

#[cfg(any(unix, test))]
fn is_chrome_positional_arg(tok: &str) -> bool {
    tok.contains("://")
        || tok.starts_with("about:")
        || tok.starts_with("chrome:")
        || tok.starts_with("data:")
}

#[cfg(any(unix, test))]
fn parse_linux_cmdline_bytes(bytes: &[u8]) -> Vec<String> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let raw_parts: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).to_string())
        .collect();
    if raw_parts.is_empty() {
        return Vec::new();
    }
    if raw_parts.len() > 1 || !raw_parts[0].chars().any(char::is_whitespace) {
        return raw_parts;
    }

    // Chromium/Chrome uses SetProcessTitle on Linux, which replaces `/proc/<pid>/cmdline`
    // with a single NUL-terminated string containing space-joined argv tokens.
    let tokens: Vec<&str> = raw_parts[0].split_whitespace().collect();
    let mut args: Vec<String> = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.iter().enumerate() {
        if args.is_empty() {
            args.push((*tok).to_string());
            continue;
        }
        let is_flag = tok.starts_with('-');
        let is_url = is_chrome_positional_arg(tok);
        let prev_is_kv_flag = args
            .last()
            .map(|p| p.starts_with("--") && p.contains('='))
            .unwrap_or(false);
        let has_upcoming_flag = tokens[idx..].iter().any(|t| t.starts_with('-'));

        if !is_flag && !is_url && (prev_is_kv_flag || (args.len() == 1 && has_upcoming_flag)) {
            if let Some(last) = args.last_mut() {
                last.push(' ');
                last.push_str(tok);
                continue;
            }
        }
        args.push((*tok).to_string());
    }
    args
}

fn parse_browser_args(port: u16, pid: u32, args: &[String]) -> Option<RunningCdpMeta> {
    if args.is_empty() {
        return None;
    }
    let port_flag = format!("--remote-debugging-port={port}");
    if !args.iter().any(|a| a == &port_flag) {
        return None;
    }
    // Skip Chromium helper/renderer child processes and wrapper shells
    if args.iter().any(|a| a.starts_with("--type=")) {
        return None;
    }
    let prog = Path::new(&args[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_browser = prog.contains("chrome")
        || prog.contains("chromium")
        || prog.contains("msedge")
        || prog.contains("brave");
    if !is_browser {
        return None;
    }

    let user_data_dir = args
        .iter()
        .find_map(|a| a.strip_prefix("--user-data-dir="))
        .unwrap_or("")
        .to_string();
    let profile_dir = args
        .iter()
        .find_map(|a| a.strip_prefix("--profile-directory="))
        .filter(|s| !s.is_empty())
        .unwrap_or("Default")
        .to_string();
    let is_headless = args.iter().any(|a| a.starts_with("--headless"));
    let is_xvfb = args.iter().any(|a| a == "--ozone-platform=x11") && !is_headless;
    let mode = if is_headless {
        "headless"
    } else if is_xvfb {
        "xvfb"
    } else {
        "visible"
    }
    .to_string();

    Some(RunningCdpMeta {
        port,
        user_data_dir,
        profile_dir,
        mode,
        headless: is_headless,
        window_hidden: false,
        xvfb: is_xvfb,
        pid,
        surface: crate::browser_surface::BrowserSurfaceMeta::default(),
    })
}

#[cfg(target_os = "linux")]
fn inspect_linux_proc_cdp(port: u16) -> Option<RunningCdpMeta> {
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let pid_str = fname.to_string_lossy();
        if !pid_str.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(bytes) = fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        let args = parse_linux_cmdline_bytes(&bytes);
        let pid = pid_str.parse::<u32>().unwrap_or(0);
        if let Some(meta) = parse_browser_args(port, pid, &args) {
            return Some(meta);
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn inspect_native_cdp(port: u16) -> Option<RunningCdpMeta> {
    let output = Command::new("/bin/ps")
        .args(["-axo", "pid=,command="])
        .output()
        .ok()?;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let line = line.trim_start();
        let (pid, command) = line.split_once(char::is_whitespace)?;
        let args = parse_linux_cmdline_bytes(command.trim_start().as_bytes());
        if let Some(meta) = parse_browser_args(port, pid.parse().ok()?, &args) {
            return Some(meta);
        }
    }
    None
}

#[cfg(windows)]
fn windows_arguments(command: &str) -> Vec<String> {
    use windows_sys::Win32::{Foundation::LocalFree, UI::Shell::CommandLineToArgvW};
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    let mut count = 0;
    // Use Windows' parser so quoted paths and backslashes retain their exact meaning.
    unsafe {
        let arguments = CommandLineToArgvW(wide.as_ptr(), &mut count);
        if arguments.is_null() {
            return Vec::new();
        }
        let mut result = Vec::new();
        for argument in std::slice::from_raw_parts(arguments, count as usize) {
            let mut length = 0;
            while *argument.add(length) != 0 {
                length += 1;
            }
            result.push(String::from_utf16_lossy(std::slice::from_raw_parts(
                *argument, length,
            )));
        }
        LocalFree(arguments.cast());
        result
    }
}

#[cfg(windows)]
fn inspect_native_cdp(port: u16) -> Option<RunningCdpMeta> {
    use std::os::windows::process::CommandExt;
    let output = Command::new("powershell.exe")
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new(); @(Get-CimInstance Win32_Process -Filter \"Name='chrome.exe' OR Name='chromium.exe' OR Name='msedge.exe' OR Name='brave.exe'\" | Select-Object ProcessId,CommandLine) | ConvertTo-Json -Compress"])
        .creation_flags(0x08000000).output().ok()?;
    let values: Vec<Value> = serde_json::from_slice(&output.stdout).ok()?;
    values.iter().find_map(|value| {
        let args = windows_arguments(value["CommandLine"].as_str()?);
        parse_browser_args(port, value["ProcessId"].as_u64()? as u32, &args)
    })
}

#[cfg(target_os = "linux")]
fn linux_pid_matches_cdp_port(port: u16, pid: u32) -> Option<RunningCdpMeta> {
    if pid == 0 {
        return None;
    }
    let bytes = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let args = parse_linux_cmdline_bytes(&bytes);
    parse_browser_args(port, pid, &args)
}

fn merge_cached_window_state(
    mut live: RunningCdpMeta,
    cached: Option<&RunningCdpMeta>,
) -> RunningCdpMeta {
    if let Some(cached) = cached {
        let same_instance = (cached.pid != 0 && cached.pid == live.pid)
            || (same_dir(
                Path::new(&cached.user_data_dir),
                Path::new(&live.user_data_dir),
            ) && cached.profile_dir.eq_ignore_ascii_case(&live.profile_dir));
        if same_instance && !live.headless {
            live.surface = cached.surface.clone();
            live.window_hidden = cached.window_hidden;

            if let Some(vpid) = live.surface.viewer_pid {
                if !crate::browser_surface::is_hub_viewer_alive(vpid) {
                    live.surface.viewer_pid = None;
                    live.window_hidden = true;
                }
            }
            if live.surface.xvfb_display.is_some() {
                live.mode = if live.window_hidden {
                    "hidden"
                } else {
                    "visible"
                }
                .into();
            } else if live.window_hidden && live.mode == "visible" {
                live.mode = "hidden".into();
            }
        }
    }
    live
}

fn same_cached_profile(a: &RunningCdpMeta, b: &RunningCdpMeta) -> bool {
    same_dir(Path::new(&a.user_data_dir), Path::new(&b.user_data_dir))
        && a.profile_dir.eq_ignore_ascii_case(&b.profile_dir)
}

fn sync_stale_cached_meta(home: &Path, cached: Option<&RunningCdpMeta>, merged: &RunningCdpMeta) {
    let Some(cached) = cached else {
        return;
    };
    if same_cached_profile(cached, merged)
        && merged.pid != 0
        && (cached.pid != merged.pid || cached.headless != merged.headless)
    {
        save_running_meta_in(home, merged);
    }
}

fn inspect_running_cdp_alive_in(home: &Path, port: u16) -> Option<RunningCdpMeta> {
    let cached: Option<RunningCdpMeta> = fs::read_to_string(cdp_meta_path_in(home, port))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    #[cfg(target_os = "linux")]
    {
        if let Some(meta) = cached
            .as_ref()
            .and_then(|m| linux_pid_matches_cdp_port(port, m.pid))
        {
            let merged = merge_cached_window_state(meta, cached.as_ref());
            sync_stale_cached_meta(home, cached.as_ref(), &merged);
            return Some(merged);
        }
        if let Some(meta) = inspect_linux_proc_cdp(port) {
            let merged = merge_cached_window_state(meta, cached.as_ref());
            sync_stale_cached_meta(home, cached.as_ref(), &merged);
            return Some(merged);
        }
    }
    #[cfg(any(target_os = "macos", windows))]
    if let Some(meta) = inspect_native_cdp(port) {
        let merged = merge_cached_window_state(meta, cached.as_ref());
        sync_stale_cached_meta(home, cached.as_ref(), &merged);
        return Some(merged);
    }
    cached
}

fn inspect_running_cdp_alive(port: u16) -> Option<RunningCdpMeta> {
    inspect_running_cdp_alive_in(&volvoxcode_home(), port)
}

fn inspect_running_cdp_in(home: &Path, port: u16) -> Option<RunningCdpMeta> {
    if port == 0 || !is_port_alive(port) {
        return None;
    }
    inspect_running_cdp_alive_in(home, port)
}

pub fn inspect_running_cdp(port: u16) -> Option<RunningCdpMeta> {
    inspect_running_cdp_in(&volvoxcode_home(), port)
}

pub fn fetch_version(port: u16) -> Result<BrowserVersionInfo, String> {
    let body = http_request(port, "GET", "/json/version", Duration::from_millis(2500))?;
    serde_json::from_str(&body).map_err(|e| format!("parse /json/version: {e}"))
}

fn fetch_version_fast(port: u16) -> Result<BrowserVersionInfo, String> {
    let body = http_request_with_timeouts(
        port,
        "GET",
        "/json/version",
        Duration::from_millis(75),
        Duration::from_millis(150),
    )?;
    serde_json::from_str(&body).map_err(|e| format!("parse /json/version: {e}"))
}

pub fn is_port_alive(port: u16) -> bool {
    port != 0 && fetch_version(port).is_ok()
}

fn pid_is_alive_fast(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

/// Fast, profile-verified check for `GetStatus` (`browser_active`).
/// Avoids slow process-table shells (e.g. `powershell`/`ps`) on cache hits and caps
/// closed-port connect latency while ensuring the running CDP browser matches `browser`.
pub fn is_browser_active_fast(browser: &crate::domain::AccountBrowser) -> bool {
    is_browser_active_fast_in(&volvoxcode_home(), browser)
}

fn is_browser_active_fast_in(home: &Path, browser: &crate::domain::AccountBrowser) -> bool {
    let port = browser.effective_port();
    if port == 0 || fetch_version_fast(port).is_err() {
        return false;
    }
    if let Ok(raw) = fs::read_to_string(cdp_meta_path_in(home, port)) {
        if let Ok(cached) = serde_json::from_str::<RunningCdpMeta>(&raw) {
            if cached.matches_browser(browser) && (cached.pid == 0 || pid_is_alive_fast(cached.pid))
            {
                return true;
            }
        }
    }
    inspect_running_cdp_alive_in(home, port).is_some_and(|meta| meta.matches_browser(browser))
}

pub fn list_targets(port: u16) -> Result<Vec<TargetInfo>, String> {
    let body = http_request(port, "GET", "/json/list", Duration::from_secs(3))?;
    serde_json::from_str(&body).map_err(|e| format!("parse /json/list: {e}"))
}

/// A browser process owned exclusively by one external browsing session. Its
/// profile is never shared with the signed-in browser used by providers.
pub(crate) struct PublicBrowser {
    pub(crate) port: u16,
    ws_path: String,
    driver: crate::domain::BrowserDriverMode,
    lease_key: Option<String>,
    child: Option<Child>,
    profile: PathBuf,
    registered_hub_meta: bool,
    #[cfg(target_os = "linux")]
    xvfb_pid: Option<u32>,
    #[cfg(target_os = "linux")]
    xvfb_display: Option<String>,
    #[cfg(windows)]
    job: Option<BrowserJob>,
}

impl PublicBrowser {
    fn start(proxy: SocketAddr, lease_key: Option<&str>) -> Result<Self, String> {
        Self::start_with_mode(
            proxy,
            crate::domain::BrowserDriverMode::Cdp,
            None,
            lease_key,
        )
    }

    pub(crate) fn start_gui(
        proxy: SocketAddr,
        initial_url: Option<&str>,
        lease_key: Option<&str>,
    ) -> Result<Self, String> {
        Self::start_with_mode(
            proxy,
            crate::domain::BrowserDriverMode::Gui,
            initial_url,
            lease_key,
        )
    }

    pub(crate) fn pid(&self) -> u32 {
        self.child.as_ref().map(Child::id).unwrap_or(0)
    }

    pub(crate) fn surface_target(&self) -> crate::browser_surface::BrowserSurfaceTarget {
        crate::browser_surface::BrowserSurfaceTarget {
            port: self.port,
            pid: self.pid(),
            #[cfg(target_os = "linux")]
            xvfb_display: self.xvfb_display.clone(),
            #[cfg(not(target_os = "linux"))]
            xvfb_display: None,
            driver: self.driver,
            lease_key: self.lease_key.clone(),
        }
    }

    pub(crate) fn hub_entry(&self) -> crate::browser_surface::BrowserHubEntry {
        crate::browser_surface::BrowserHubEntry {
            port: self.port,
            pid: self.pid(),
            label: "browser".to_string(),
            #[cfg(target_os = "linux")]
            xvfb_display: self.xvfb_display.clone().unwrap_or_default(),
            #[cfg(not(target_os = "linux"))]
            xvfb_display: String::new(),
            width: 1280,
            height: 900,
            driver: self.driver,
            lease_key: self.lease_key.clone(),
        }
    }

    fn start_with_mode(
        proxy: SocketAddr,
        driver: crate::domain::BrowserDriverMode,
        initial_url: Option<&str>,
        lease_key: Option<&str>,
    ) -> Result<Self, String> {
        let chrome = find_chrome_binary().ok_or("Chrome/Chromium executable not found")?;
        let profile =
            crate::domain::strip_windows_verbatim_prefix(std::env::temp_dir()).join(format!(
                "volvoxcode-public-browser-{}",
                uuid::Uuid::new_v4().simple()
            ));
        let directory = fs::DirBuilder::new();
        #[cfg(unix)]
        let directory = {
            use std::os::unix::fs::DirBuilderExt;
            let mut directory = directory;
            directory.mode(0o700);
            directory
        };
        directory
            .create(&profile)
            .map_err(|e| format!("create isolated browser profile: {e}"))?;
        let mut browser = Self {
            port: 0,
            ws_path: String::new(),
            driver,
            lease_key: lease_key.map(str::to_owned),
            child: None,
            profile,
            registered_hub_meta: false,
            #[cfg(target_os = "linux")]
            xvfb_pid: None,
            #[cfg(target_os = "linux")]
            xvfb_display: None,
            #[cfg(windows)]
            job: None,
        };
        fs::create_dir(browser.profile.join("Default"))
            .map_err(|e| format!("create isolated browser preferences: {e}"))?;
        // HTTP proxies do not carry ICE/STUN UDP. Apply Chromium's WebRTC policy and
        // disable noisy browser bubbles (Translate, password save, notifications) that
        // intercept GUI clicks or cover page controls.
        fs::write(
            browser.profile.join("Default/Preferences"),
            json!({
                "webrtc": {
                    "ip_handling_policy": "disable_non_proxied_udp",
                    "multiple_routes_enabled": false,
                    "nonproxied_udp_enabled": false
                },
                "translate": {
                    "enabled": false
                },
                "credentials_enable_service": false,
                "profile": {
                    "password_manager_enabled": false,
                    "default_content_setting_values": {
                        "notifications": 2
                    }
                }
            })
            .to_string(),
        )
        .map_err(|e| format!("write isolated browser preferences: {e}"))?;

        let surface_kind = crate::browser_surface::detect_surface_kind(has_gui_display(), false);
        let mut command = Command::new(chrome);
        let mut disabled_features: Vec<String> = vec!["Translate".into()];
        let mut push_surface_flags =
            |cmd: &mut Command, kind: crate::browser_surface::SurfaceKind| {
                for flag in crate::browser_surface::chrome_surface_flags(kind) {
                    if let Some(rest) = flag.strip_prefix("--disable-features=") {
                        for feat in rest.split(',').filter(|s| !s.is_empty()) {
                            if !disabled_features.iter().any(|existing| existing == feat) {
                                disabled_features.push(feat.to_owned());
                            }
                        }
                    } else {
                        cmd.arg(flag);
                    }
                }
            };

        #[cfg(target_os = "linux")]
        let use_xvfb = if surface_kind == crate::browser_surface::SurfaceKind::LinuxXvfbBridge {
            if let Ok(xvfb) = crate::browser_x11::spawn_xvfb(1280, 900) {
                push_surface_flags(
                    &mut command,
                    crate::browser_surface::SurfaceKind::LinuxXvfbBridge,
                );
                if crate::browser_x11::should_enable_llvmpipe_webgl() {
                    command.arg("--ignore-gpu-blocklist");
                }
                crate::browser_x11::apply_xvfb_chrome_env(&mut command, &xvfb.display);
                browser.xvfb_pid = Some(xvfb.pid);
                browser.xvfb_display = Some(xvfb.display);
                true
            } else {
                command.arg("--headless=new");
                false
            }
        } else {
            command.arg("--headless=new");
            false
        };
        #[cfg(not(target_os = "linux"))]
        let use_xvfb = false;

        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let use_cloaked_gui = if matches!(
            surface_kind,
            crate::browser_surface::SurfaceKind::WindowsCloakedVisible
                | crate::browser_surface::SurfaceKind::MacOsOcclusionDisabled
        ) {
            push_surface_flags(&mut command, surface_kind);
            true
        } else {
            command.arg("--headless=new");
            false
        };
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let use_cloaked_gui = false;
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            let _ = &mut push_surface_flags;
            command.arg("--headless=new");
        }

        if driver == crate::domain::BrowserDriverMode::Cdp {
            command.args([
                "--remote-debugging-port=0",
                "--remote-debugging-address=127.0.0.1",
            ]);
        }
        command
            .arg(format!(
                "--disable-features={}",
                disabled_features.join(",")
            ))
            .args([
                "--no-first-run",
                "--no-default-browser-check",
                "--disable-background-networking",
                "--disable-component-update",
                "--disable-sync",
                "--disable-extensions",
                "--disable-quic",
                "--webrtc-ip-handling-policy=disable_non_proxied_udp",
                "--proxy-bypass-list=<-loopback>",
                "--window-size=1280,900",
            ])
            .arg(format!("--proxy-server=http://{proxy}"))
            .arg(format!("--user-data-dir={}", browser.profile.display()))
            .arg(initial_url.unwrap_or("about:blank"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
        }
        browser.child = Some(
            command
                .spawn()
                .map_err(|e| format!("launch isolated Chrome: {e}"))?,
        );
        // On Windows, OS-level SendInput cannot target a WS_EX_TRANSPARENT cloaked window, so
        // only cloak CDP sessions at launch; CDP-free GUI sessions launch visible and interactive.
        #[cfg(target_os = "windows")]
        let _launch_cloak_guard =
            if use_cloaked_gui && driver == crate::domain::BrowserDriverMode::Cdp {
                browser
                    .child
                    .as_ref()
                    .map(|c| crate::browser_surface::windows_start_launch_cloak_guard(c.id()))
            } else {
                None
            };
        #[cfg(windows)]
        {
            browser.job = Some(BrowserJob::attach(browser.child.as_ref().unwrap())?);
        }
        if driver == crate::domain::BrowserDriverMode::Gui {
            sleep(Duration::from_millis(250));
            if let Some(status) = browser
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .map_err(|e| format!("inspect isolated Chrome: {e}"))?
            {
                return Err(format!(
                    "isolated GUI Chrome exited before becoming ready: {status}"
                ));
            }
            if use_xvfb || use_cloaked_gui {
                let pid = browser.pid();
                #[cfg(target_os = "linux")]
                let surface = crate::browser_surface::BrowserSurfaceMeta {
                    account_label: Some("browser".to_string()),
                    xvfb_pid: browser.xvfb_pid,
                    xvfb_display: browser.xvfb_display.clone(),
                    viewer_pid: None,
                    width: 1280,
                    height: 900,
                    driver: crate::domain::BrowserDriverMode::Gui,
                    lease_key: browser.lease_key.clone(),
                };
                #[cfg(not(target_os = "linux"))]
                let surface = crate::browser_surface::BrowserSurfaceMeta {
                    account_label: Some("browser".to_string()),
                    driver: crate::domain::BrowserDriverMode::Gui,
                    lease_key: browser.lease_key.clone(),
                    ..Default::default()
                };
                save_surface_meta_in(
                    &volvoxcode_home(),
                    &RunningCdpMeta {
                        port: 0,
                        user_data_dir: browser.profile.to_string_lossy().to_string(),
                        profile_dir: "Default".to_string(),
                        mode: if cfg!(target_os = "linux") {
                            "hidden"
                        } else {
                            "visible"
                        }
                        .to_string(),
                        headless: false,
                        window_hidden: cfg!(target_os = "linux"),
                        xvfb: use_xvfb,
                        pid,
                        surface,
                    },
                );
                browser.registered_hub_meta = true;
            }
            return Ok(browser);
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = browser
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .map_err(|e| format!("inspect isolated Chrome: {e}"))?
            {
                return Err(format!(
                    "isolated Chrome exited before becoming ready: {status}"
                ));
            }
            if let Ok(active) = fs::read_to_string(browser.profile.join("DevToolsActivePort")) {
                let mut lines = active.lines();
                if let (Some(port), Some(path)) = (
                    lines.next().and_then(|line| line.parse::<u16>().ok()),
                    lines.next(),
                ) {
                    if port != 0 && path.starts_with("/devtools/browser/") {
                        browser.port = port;
                        browser.ws_path = path.to_owned();
                        if let Ok(version) = fetch_version(port) {
                            if ws_path_from_url(&version.ws_url).as_deref() == Ok(path) {
                                if use_xvfb || use_cloaked_gui {
                                    let pid = browser.child.as_ref().map(Child::id).unwrap_or(0);
                                    #[cfg(target_os = "linux")]
                                    let surface = crate::browser_surface::BrowserSurfaceMeta {
                                        account_label: Some("browser".to_string()),
                                        xvfb_pid: browser.xvfb_pid,
                                        xvfb_display: browser.xvfb_display.clone(),
                                        viewer_pid: None,
                                        width: 1280,
                                        height: 900,
                                        driver: crate::domain::BrowserDriverMode::Cdp,
                                        lease_key: browser.lease_key.clone(),
                                    };
                                    #[cfg(not(target_os = "linux"))]
                                    let surface = crate::browser_surface::BrowserSurfaceMeta {
                                        account_label: Some("browser".to_string()),
                                        lease_key: browser.lease_key.clone(),
                                        ..Default::default()
                                    };
                                    save_running_meta(&RunningCdpMeta {
                                        port,
                                        user_data_dir: browser
                                            .profile
                                            .to_string_lossy()
                                            .to_string(),
                                        profile_dir: "Default".to_string(),
                                        mode: "hidden".to_string(),
                                        headless: false,
                                        window_hidden: true,
                                        xvfb: use_xvfb,
                                        pid,
                                        surface,
                                    });
                                    browser.registered_hub_meta = true;
                                    if use_cloaked_gui {
                                        let _ = hide_background_browser_window_only(port);
                                    }
                                }
                                return Ok(browser);
                            }
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err("isolated Chrome did not become ready within 15 seconds".into());
            }
            sleep(Duration::from_millis(50));
        }
    }

    fn connect(&self) -> Result<CdpClient, String> {
        let mut cdp = CdpClient::connect(self.port, &self.ws_path)?;
        cdp.set_control(
            crate::agent::CancelToken::new(),
            Instant::now() + Duration::from_secs(3),
        );
        Ok(cdp)
    }
}

impl Drop for PublicBrowser {
    fn drop(&mut self) {
        if self
            .child
            .as_mut()
            .is_some_and(|child| !matches!(child.try_wait(), Ok(Some(_))))
        {
            if !self.ws_path.is_empty() {
                if let Ok(mut cdp) = self.connect() {
                    let _ = cdp.call("Browser.close", json!({}));
                }
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            let child = self.child.as_mut().unwrap();
            while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                sleep(Duration::from_millis(25));
            }
            if !matches!(child.try_wait(), Ok(Some(_))) {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                }
                #[cfg(windows)]
                if let Some(job) = &self.job {
                    job.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if self.registered_hub_meta {
            if self.port != 0 {
                remove_running_meta(self.port);
            } else {
                let pid = self.pid();
                if pid != 0 {
                    remove_surface_meta_in(&volvoxcode_home(), pid);
                }
            }
        }
        #[cfg(target_os = "linux")]
        if let Some(xpid) = self.xvfb_pid.take() {
            crate::browser_x11::terminate_pid_if_cmdline_contains(xpid, "Xvfb");
        }
        #[cfg(windows)]
        drop(self.job.take());
        // This path was created by this instance with an unpredictable name.
        // Never remove an account profile or a caller-supplied directory.
        let _ = fs::remove_dir_all(&self.profile);
    }
}

#[cfg(windows)]
struct BrowserJob(windows_sys::Win32::Foundation::HANDLE);
#[cfg(windows)]
unsafe impl Send for BrowserJob {}
#[cfg(windows)]
impl BrowserJob {
    fn attach(child: &Child) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return Err(std::io::Error::last_os_error().to_string());
            }
            let job = Self(handle);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                std::mem::size_of_val(&limits) as u32,
            ) == 0
                || AssignProcessToJobObject(handle, child.as_raw_handle()) == 0
            {
                return Err(format!(
                    "assign isolated Chrome to job: {}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(job)
        }
    }
    fn terminate(&self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
        }
    }
}
#[cfg(windows)]
impl Drop for BrowserJob {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

/// Owns an isolated browsing context, disposable browser and outbound proxy.
/// Dropping the guard closes the context and browser before stopping the proxy.
pub struct BrowserContextGuard {
    context_id: String,
    port: u16,
    browser: Option<PublicBrowser>,
    _proxy: Option<crate::browser_network::BrowserNetworkProxy>,
}

impl BrowserContextGuard {
    fn connect(&self) -> Result<CdpClient, String> {
        if let Some(browser) = &self.browser {
            return browser.connect();
        }
        let version = fetch_version(self.port)?;
        let mut cdp = CdpClient::connect(self.port, &ws_path_from_url(&version.ws_url)?)?;
        cdp.set_control(
            crate::agent::CancelToken::new(),
            Instant::now() + Duration::from_secs(3),
        );
        Ok(cdp)
    }

    pub(crate) fn targets(&self) -> Result<Vec<TargetInfo>, String> {
        let result = self.connect()?.call("Target.getTargets", json!({}))?;
        Ok(result["targetInfos"]
            .as_array()
            .ok_or("missing browser targets")?
            .iter()
            .filter(|t| t["type"] == "page" && t["browserContextId"] == self.context_id)
            .filter_map(|t| {
                let id = t["targetId"].as_str()?.to_owned();
                Some(TargetInfo {
                    ws_url: format!("ws://127.0.0.1:{}/devtools/page/{id}", self.port),
                    id,
                    target_type: "page".into(),
                    title: t["title"].as_str().unwrap_or("").into(),
                    url: t["url"].as_str().unwrap_or("").into(),
                })
            })
            .collect())
    }
    /// Open another tab sharing this session's cookies and network policy.
    pub(crate) fn create_tab(&self) -> Result<TargetInfo, String> {
        let mut cdp = self.connect()?;
        let result = cdp.call(
            "Target.createTarget",
            json!({
                "url": "about:blank",
                "browserContextId": self.context_id,
                "background": false
            }),
        )?;
        let id = result["targetId"]
            .as_str()
            .ok_or("missing target id")?
            .to_owned();
        Ok(TargetInfo {
            ws_url: format!("ws://127.0.0.1:{}/devtools/page/{id}", self.port),
            id,
            target_type: "page".into(),
            title: String::new(),
            url: "about:blank".into(),
        })
    }
}

impl Drop for BrowserContextGuard {
    fn drop(&mut self) {
        if let Ok(mut cdp) = self.connect() {
            let _ = cdp.call(
                "Target.disposeBrowserContext",
                json!({"browserContextId": self.context_id}),
            );
        }
        // Fields drop in declaration order: the owned process is stopped before
        // its proxy, including popups, workers, and other browser contexts.
    }
}

/// Create an external browsing target with its own network-restricted process.
/// The supplied provider port is used only when private fetching is opted in.
/// Keep the returned guard alive until the target is no longer needed.
pub fn create_browser_tool_tab(
    port: u16,
) -> Result<(u16, TargetInfo, Option<BrowserContextGuard>), String> {
    create_browser_tool_tab_with_lease(port, None)
}

pub fn create_browser_tool_tab_with_lease(
    port: u16,
    lease_key: Option<&str>,
) -> Result<(u16, TargetInfo, Option<BrowserContextGuard>), String> {
    if crate::web::allow_private_env() {
        // Opting into private destinations does not opt into provider cookies.
        let version = fetch_version(port)?;
        let mut cdp = CdpClient::connect(port, &ws_path_from_url(&version.ws_url)?)?;
        let result = cdp.call("Target.createBrowserContext", json!({}))?;
        let guard = BrowserContextGuard {
            context_id: result["browserContextId"]
                .as_str()
                .ok_or("missing browser context id")?
                .into(),
            port,
            browser: None,
            _proxy: None,
        };
        let target = guard.create_tab()?;
        return Ok((port, target, Some(guard)));
    }
    let proxy = crate::browser_network::BrowserNetworkProxy::start()?;
    let browser = PublicBrowser::start(proxy.address(), lease_key)?;
    let port = browser.port;
    let mut cdp = browser.connect()?;
    let result = cdp.call(
        "Target.createBrowserContext",
        json!({
            "proxyServer": format!("http://{}", proxy.address()),
            "proxyBypassList": "<-loopback>"
        }),
    )?;
    let context_id = result["browserContextId"]
        .as_str()
        .ok_or("missing browser context id")?
        .to_owned();
    let guard = BrowserContextGuard {
        context_id,
        port,
        browser: Some(browser),
        _proxy: Some(proxy),
    };
    let result = cdp.call(
        "Target.createTarget",
        json!({
            "url": "about:blank",
            "browserContextId": guard.context_id,
            "background": false
        }),
    )?;
    let id = result["targetId"]
        .as_str()
        .ok_or("missing target id")?
        .to_owned();
    let target = TargetInfo {
        ws_url: format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
        id,
        target_type: "page".into(),
        title: String::new(),
        url: "about:blank".into(),
    };
    Ok((port, target, Some(guard)))
}

pub fn create_tab(port: u16, target_url: &str) -> Result<TargetInfo, String> {
    // A single mutation: a lost create reply must not create a second target.
    let version = fetch_version(port)?;
    let ws_path = ws_path_from_url(&version.ws_url)?;
    // `fetch_version` already proved `port` is alive; inspect metadata before
    // opening the browser WebSocket to avoid a redundant `/json/version` probe
    // (which also deadlocks single-threaded mock CDP servers while WS is open).
    let meta = inspect_running_cdp_alive(port);
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    let policy = crate::browser_surface::target_window_policy(meta.as_ref());
    let win_w = meta
        .as_ref()
        .map(|m| m.surface.width.max(320))
        .unwrap_or(1280);
    let win_h = meta
        .as_ref()
        .map(|m| m.surface.height.max(240))
        .unwrap_or(900);

    let create_params = match policy {
        crate::browser_surface::TargetWindowPolicy::SeparateVisibleWindows => json!({
            "url": target_url,
            "newWindow": true,
            "left": 0,
            "top": 0,
            "width": win_w,
            "height": win_h,
            "background": cfg!(target_os = "windows")
        }),
        crate::browser_surface::TargetWindowPolicy::SingleWindowTabs => {
            json!({ "url": target_url, "background": true })
        }
    };

    let res = cdp.call("Target.createTarget", create_params)?;
    let target_id = res
        .get("targetId")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Target.createTarget missing targetId: {res}"))?
        .to_string();

    // On Linux Xvfb (no WM), enforce exact (0, 0, win_w, win_h) bounds so stacked windows
    // fill the 1x1 viewport cleanly while all remaining `visible` to JS.
    #[cfg(target_os = "linux")]
    if matches!(
        policy,
        crate::browser_surface::TargetWindowPolicy::SeparateVisibleWindows
    ) && meta
        .as_ref()
        .is_some_and(|m| m.surface.xvfb_display.is_some())
    {
        if let Ok(win) = cdp.call(
            "Browser.getWindowForTarget",
            json!({ "targetId": target_id }),
        ) {
            if let Some(window_id) = win["windowId"].as_i64() {
                let _ = cdp.call(
                    "Browser.setWindowBounds",
                    json!({
                        "windowId": window_id,
                        "bounds": {
                            "left": 0,
                            "top": 0,
                            "width": win_w,
                            "height": win_h,
                            "windowState": "normal"
                        }
                    }),
                );
            }
        }
    }

    // On Windows/macOS, if the browser is currently hidden, immediately cloak/hide the newly
    // spawned worker window so it stays invisible to the user while remaining `visible` to JS.
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if matches!(
        policy,
        crate::browser_surface::TargetWindowPolicy::SeparateVisibleWindows
    ) && meta.as_ref().is_some_and(|m| m.window_hidden)
    {
        let _ = hide_background_browser_window_only(port);
    }

    for _ in 0..20 {
        if let Ok(targets) = list_targets(port) {
            if let Some(found) = targets.into_iter().find(|t| t.id == target_id) {
                return Ok(found);
            }
        }
        sleep(Duration::from_millis(50));
    }

    Ok(TargetInfo {
        id: target_id.clone(),
        target_type: "page".to_string(),
        title: String::new(),
        url: target_url.to_string(),
        ws_url: format!("ws://127.0.0.1:{port}/devtools/page/{target_id}"),
    })
}

pub fn close_tab(port: u16, target_id: &str) -> Result<(), String> {
    let path = format!("/json/close/{target_id}");
    match http_request(port, "GET", &path, Duration::from_secs(3)) {
        Ok(_) => {}
        Err(err) => {
            let version = fetch_version(port)?;
            let ws_path = ws_path_from_url(&version.ws_url)?;
            let mut cdp = CdpClient::connect(port, &ws_path)?;
            cdp.call("Target.closeTarget", json!({ "targetId": target_id }))
                .map(|_| ())
                .map_err(|e| format!("{err}; fallback failed: {e}"))?;
        }
    }
    for _ in 0..10 {
        match list_targets(port) {
            Ok(targets) if !targets.iter().any(|t| t.id == target_id) => break,
            Ok(_) => sleep(Duration::from_millis(30)),
            Err(_) => break,
        }
    }
    Ok(())
}

pub fn activate_target(port: u16, target_id: &str) -> Result<(), String> {
    let version = fetch_version(port)?;
    let mut cdp = CdpClient::connect(port, &ws_path_from_url(&version.ws_url)?)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(3),
    );
    cdp.call("Target.activateTarget", json!({"targetId": target_id}))?;
    Ok(())
}

pub fn focus_browser_tab(port: u16) -> Result<(), String> {
    let targets = list_targets(port)?;
    let Some(target) = targets
        .iter()
        .find(|t| t.target_type == "page" && t.url.contains("gemini.google.com"))
        .or_else(|| targets.iter().find(|t| t.target_type == "page"))
    else {
        return Ok(());
    };
    let ws_path = if target.ws_url.trim().is_empty() {
        format!("/devtools/page/{}", target.id)
    } else {
        ws_path_from_url(&target.ws_url)?
    };
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.call("Page.bringToFront", json!({}))?;
    Ok(())
}

/// Show or hide an already-running GUI Chrome window without closing any tabs.
///
/// Prefers OS-native hiding (Windows `SW_HIDE`, macOS AppKit `hide()`, Linux Hyprland/Sway
/// scratchpad or X11 `windowunmap`/`wmctrl`) so the window disappears cleanly from the
/// taskbar/workspace, and falls back to CDP `Browser.setWindowBounds("minimized" / "normal")`
/// on environments without external window control (e.g. GNOME/KDE Wayland).
fn update_running_viewer_state_with_pid_in(
    home: &Path,
    port: u16,
    hidden: bool,
    viewer_pid: Option<u32>,
    expected: Option<&RunningCdpMeta>,
) {
    let path = cdp_meta_path_in(home, port);
    let meta = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<RunningCdpMeta>(&raw).ok())
        .or_else(|| inspect_running_cdp_alive_in(home, port));
    if let Some(mut meta) = meta {
        if let Some(expected_meta) = expected {
            if !same_cached_profile(&meta, expected_meta) {
                return;
            }
            if expected_meta.pid != 0 {
                meta.pid = expected_meta.pid;
            }
        }
        if !meta.headless {
            meta.window_hidden = hidden;
            if meta.surface.xvfb_display.is_some()
                || cfg!(any(target_os = "windows", target_os = "macos"))
            {
                meta.surface.viewer_pid = if hidden { None } else { viewer_pid };
            }
            meta.mode = if hidden {
                "hidden"
            } else if meta.xvfb && meta.surface.xvfb_display.is_none() {
                "xvfb"
            } else {
                "visible"
            }
            .to_string();
            save_running_meta_in(home, &meta);
        }
    }
}

fn update_running_viewer_state_in(home: &Path, port: u16, hidden: bool, viewer_pid: Option<u32>) {
    update_running_viewer_state_with_pid_in(home, port, hidden, viewer_pid, None);
}

fn update_running_window_hidden_in(home: &Path, port: u16, hidden: bool) {
    update_running_viewer_state_in(home, port, hidden, None);
}

fn update_surface_viewer_state_in(home: &Path, pid: u32, hidden: bool, viewer_pid: Option<u32>) {
    let path = surface_meta_path_in(home, pid);
    let Some(mut meta) = fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<RunningCdpMeta>(&raw).ok())
    else {
        return;
    };
    if !meta.headless {
        meta.window_hidden = hidden;
        if meta.surface.xvfb_display.is_some()
            || cfg!(any(target_os = "windows", target_os = "macos"))
        {
            meta.surface.viewer_pid = if hidden { None } else { viewer_pid };
        }
        meta.mode = if hidden { "hidden" } else { "visible" }.to_string();
        save_surface_meta_in(home, &meta);
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(crate) fn mark_viewer_closed(port: u16) {
    update_running_viewer_state_in(&volvoxcode_home(), port, true, None);
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn mark_all_hub_viewers_closed_in(home: &Path) {
    let Ok(entries) = fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(port_str) = name
            .strip_prefix("cdp-port-")
            .and_then(|s| s.strip_suffix(".json"))
        {
            if let Ok(port) = port_str.parse::<u16>() {
                if let Some(meta) = read_cached_meta_in(home, port) {
                    #[cfg(target_os = "linux")]
                    let managed_by_hub = meta.surface.xvfb_display.is_some();
                    #[cfg(not(target_os = "linux"))]
                    let managed_by_hub = !meta.headless;
                    if managed_by_hub {
                        update_running_viewer_state_in(home, port, true, None);
                    }
                }
            }
        } else if let Some(pid_str) = name
            .strip_prefix("browser-surface-")
            .and_then(|s| s.strip_suffix(".json"))
        {
            if let Ok(pid) = pid_str.parse::<u32>() {
                if let Some(meta) = fs::read_to_string(surface_meta_path_in(home, pid))
                    .ok()
                    .and_then(|raw| serde_json::from_str::<RunningCdpMeta>(&raw).ok())
                {
                    #[cfg(target_os = "linux")]
                    let managed_by_hub = meta.surface.xvfb_display.is_some();
                    #[cfg(not(target_os = "linux"))]
                    let managed_by_hub = !meta.headless;
                    if managed_by_hub {
                        update_surface_viewer_state_in(home, pid, true, None);
                    }
                }
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
pub(crate) fn mark_all_hub_viewers_closed() {
    mark_all_hub_viewers_closed_in(&volvoxcode_home());
}

#[cfg(target_os = "linux")]
pub(crate) fn mark_all_xvfb_viewers_closed() {
    mark_all_hub_viewers_closed();
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn open_or_focus_hub_viewer(
    home: &Path,
    entry: &crate::browser_surface::BrowserHubEntry,
) -> Result<u32, String> {
    if let Some(hpid) = crate::browser_surface::read_hub_viewer_pid_in(home) {
        if crate::browser_surface::is_hub_viewer_alive(hpid) {
            crate::browser_surface::request_hub_focus_in(
                home,
                crate::browser_surface::BrowserHubTarget {
                    port: entry.port,
                    pid: entry.pid,
                },
            );
            return Ok(hpid);
        }
    }
    crate::browser_surface::clear_hub_stop_request_in(home);
    #[cfg(target_os = "linux")]
    let vpid = crate::browser_bridge::spawn_viewer(entry)?;
    #[cfg(target_os = "windows")]
    let vpid = crate::browser_hub_win::spawn_viewer(entry)?;
    #[cfg(target_os = "macos")]
    let vpid = crate::browser_hub_macos::spawn_viewer(entry)?;
    crate::browser_surface::write_hub_viewer_pid_in(home, vpid);
    Ok(vpid)
}

/// Cloaks/hides only the single browser instance on `port` without closing a running Browser Hub
/// (used for background launches, `/browser` init, and new worker tabs on hidden accounts).
fn hide_background_browser_window_only(port: u16) -> Result<(), String> {
    let meta = inspect_running_cdp(port);
    let home = volvoxcode_home();
    let pid = meta.as_ref().map(|m| m.pid).unwrap_or(0);

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        if pid != 0 {
            let _ = os_set_window_visible(port, pid, false);
        }
        // Never fall back to CDP `minimized` on occlusion-disabled surfaces, because minimizing
        // breaks the `document.visibilityState === "visible"` invariant.
        update_running_window_hidden_in(&home, port, true);
        Ok(())
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if meta
            .as_ref()
            .is_some_and(|m| m.surface.xvfb_display.is_some())
        {
            update_running_window_hidden_in(&home, port, true);
            return Ok(());
        }
        if pid != 0 && os_set_window_visible(port, pid, false).unwrap_or(false) {
            update_running_window_hidden_in(&home, port, true);
            return Ok(());
        }
        let res = cdp_set_window_state(port, "minimized");
        if res.is_ok() {
            update_running_window_hidden_in(&home, port, true);
        }
        res
    }
}

/// Show or hide a Hub-registered browser entry regardless of whether it uses CDP or GUI mode.
pub fn set_browser_entry_visible(
    entry: &crate::browser_surface::BrowserHubEntry,
    visible: bool,
) -> Result<(), String> {
    if entry.port != 0 {
        return set_browser_window_visible(entry.port, visible);
    }
    let home = volvoxcode_home();
    if !visible {
        if let Some(hpid) = crate::browser_surface::read_hub_viewer_pid_in(&home) {
            crate::browser_surface::stop_hub_viewer_gracefully(&home, hpid);
        }
        crate::browser_surface::clear_hub_viewer_pid_in(&home);
        mark_all_hub_viewers_closed();
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    if !crate::browser_x11::has_host_x11_display() {
        return Err("no host DISPLAY available to open Xvfb browser viewer window".to_string());
    }
    let vpid = open_or_focus_hub_viewer(&home, entry)?;
    update_surface_viewer_state_in(&home, entry.pid, false, Some(vpid));
    Ok(())
}

pub fn set_browser_window_visible(port: u16, visible: bool) -> Result<(), String> {
    set_browser_window_visible_for_target(port, None, visible)
}

/// Show or hide the managed browser window. When `target_id` is supplied, activates that exact
/// tab via browser-level CDP instead of falling back to the first page tab (such as `about:blank`).
pub fn set_browser_window_visible_for_target(
    port: u16,
    target_id: Option<&str>,
    visible: bool,
) -> Result<(), String> {
    let meta = inspect_running_cdp(port);

    #[cfg(target_os = "linux")]
    if let Some(ref m) = meta {
        if let Some(ref xvfb_display) = m.surface.xvfb_display {
            let home = volvoxcode_home();
            if !visible {
                if let Some(hpid) =
                    crate::browser_surface::read_hub_viewer_pid_in(&home).or(m.surface.viewer_pid)
                {
                    crate::browser_surface::stop_hub_viewer_gracefully(&home, hpid);
                }
                crate::browser_surface::clear_hub_viewer_pid_in(&home);
                mark_all_hub_viewers_closed();
                return Ok(());
            }

            if !crate::browser_x11::has_host_x11_display() {
                return Err(
                    "no host DISPLAY available to open Xvfb browser viewer window".to_string(),
                );
            }
            let entry = crate::browser_surface::BrowserHubEntry {
                port,
                pid: m.pid,
                label: m.surface.account_label.clone().unwrap_or_else(|| {
                    crate::browser_surface::derive_account_label(&m.user_data_dir, port)
                }),
                xvfb_display: xvfb_display.clone(),
                width: m.surface.width.max(320),
                height: m.surface.height.max(240),
                driver: m.surface.driver,
                lease_key: m.surface.lease_key.clone(),
            };
            let vpid = open_or_focus_hub_viewer(&home, &entry)?;
            let _ = match target_id {
                Some(id) => activate_target(port, id),
                None => focus_browser_tab(port),
            };
            update_running_viewer_state_with_pid_in(&home, port, false, Some(vpid), Some(m));
            return Ok(());
        }
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if let Some(ref m) = meta {
        if !m.headless {
            let home = volvoxcode_home();
            if !visible {
                if let Some(hpid) =
                    crate::browser_surface::read_hub_viewer_pid_in(&home).or(m.surface.viewer_pid)
                {
                    if crate::browser_surface::is_hub_viewer_alive(hpid) {
                        crate::browser_surface::stop_hub_viewer_gracefully(&home, hpid);
                        crate::browser_surface::clear_hub_viewer_pid_in(&home);
                        mark_all_hub_viewers_closed();
                    }
                }
                if m.pid != 0 {
                    let _ = os_set_window_visible(port, m.pid, false);
                }
                update_running_window_hidden_in(&home, port, true);
                // Do not fall back to CDP `minimized` on Windows/macOS so `visible` stays intact.
                return Ok(());
            } else {
                let entry = crate::browser_surface::BrowserHubEntry {
                    port,
                    pid: m.pid,
                    label: m.surface.account_label.clone().unwrap_or_else(|| {
                        crate::browser_surface::derive_account_label(&m.user_data_dir, port)
                    }),
                    xvfb_display: String::new(),
                    width: m.surface.width.max(320),
                    height: m.surface.height.max(240),
                    driver: m.surface.driver,
                    lease_key: m.surface.lease_key.clone(),
                };
                if let Ok(vpid) = open_or_focus_hub_viewer(&home, &entry) {
                    if let Some(id) = target_id {
                        let _ = activate_target(port, id);
                    }
                    update_running_viewer_state_with_pid_in(
                        &home,
                        port,
                        false,
                        Some(vpid),
                        Some(m),
                    );
                    return Ok(());
                }
            }
        }
    }

    let pid = meta.map(|m| m.pid).unwrap_or(0);
    if !visible {
        if pid != 0 && os_set_window_visible(port, pid, false).unwrap_or(false) {
            update_running_window_hidden_in(&volvoxcode_home(), port, true);
            return Ok(());
        }
        let res = cdp_set_window_state(port, "minimized");
        if res.is_ok() {
            update_running_window_hidden_in(&volvoxcode_home(), port, true);
        }
        return res;
    }

    let os_shown = pid != 0 && os_set_window_visible(port, pid, true).unwrap_or(false);
    let cdp_res = cdp_set_window_state(port, "normal");
    let _ = match target_id {
        Some(id) => activate_target(port, id),
        None => focus_browser_tab(port),
    };
    let res = if os_shown { Ok(()) } else { cdp_res };
    if res.is_ok() {
        update_running_window_hidden_in(&volvoxcode_home(), port, false);
    }
    res
}

/// One open Chrome window discovered via CDP (`/json/list` + `Browser.getWindowForTarget`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CdpWindowTab {
    pub window_id: i64,
    pub target_id: String,
    pub label: String,
}

/// Lists all open Chrome top-level page windows for `port`, deduplicated by `windowId`
/// and sorted deterministically by `window_id` ascending.
pub fn list_cdp_windows(port: u16) -> Vec<CdpWindowTab> {
    let Ok(targets) = list_targets(port) else {
        return Vec::new();
    };
    let Ok(version) = fetch_version(port) else {
        return Vec::new();
    };
    let Ok(ws_path) = ws_path_from_url(&version.ws_url) else {
        return Vec::new();
    };
    let Ok(mut cdp) = CdpClient::connect(port, &ws_path) else {
        return Vec::new();
    };
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(2),
    );

    let mut by_window: std::collections::BTreeMap<i64, (String, String)> =
        std::collections::BTreeMap::new();
    for target in targets {
        if target.target_type != "page" {
            continue;
        }
        let Ok(win) = cdp.call(
            "Browser.getWindowForTarget",
            json!({ "targetId": target.id }),
        ) else {
            continue;
        };
        let Some(window_id) = win["windowId"].as_i64() else {
            continue;
        };
        let title = target.title.trim().to_string();
        by_window
            .entry(window_id)
            .and_modify(|existing| {
                if existing.1.is_empty() && !title.is_empty() {
                    existing.0 = target.id.clone();
                    existing.1 = title.clone();
                }
            })
            .or_insert_with(|| (target.id, title));
    }

    by_window
        .into_iter()
        .enumerate()
        .map(|(idx, (window_id, (target_id, title)))| {
            let label = if !title.is_empty() {
                title
            } else if idx == 0 {
                "Main".to_string()
            } else {
                format!("Worker {}", idx + 1)
            };
            CdpWindowTab {
                window_id,
                target_id,
                label,
            }
        })
        .collect()
}

/// Positions a Chrome window by `windowId` to exact `(left, top, width, height)` in `normal` state.
pub fn cdp_set_window_bounds(
    port: u16,
    window_id: i64,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let version = fetch_version(port)?;
    let ws_path = ws_path_from_url(&version.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(2),
    );
    cdp.call(
        "Browser.setWindowBounds",
        json!({
            "windowId": window_id,
            "bounds": {
                "left": left,
                "top": top,
                "width": width.max(320),
                "height": height.max(240),
                "windowState": "normal"
            }
        }),
    )?;
    Ok(())
}

/// Positions multiple Chrome windows in one CDP WebSocket session to avoid per-window reconnect overhead.
pub fn cdp_set_windows_bounds_batch(
    port: u16,
    window_ids: &[i64],
    left: i32,
    top: i32,
    width: u32,
    height: u32,
) -> Result<(), String> {
    if window_ids.is_empty() {
        return Ok(());
    }
    let version = fetch_version(port)?;
    let ws_path = ws_path_from_url(&version.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(2),
    );
    let bounds = json!({
        "left": left,
        "top": top,
        "width": width.max(320),
        "height": height.max(240),
        "windowState": "normal"
    });
    for &window_id in window_ids {
        let _ = cdp.call(
            "Browser.setWindowBounds",
            json!({
                "windowId": window_id,
                "bounds": bounds
            }),
        );
    }
    Ok(())
}

/// Activates and brings a specific Chrome target window to the front via CDP.
pub fn cdp_focus_target(port: u16, target_id: &str) -> Result<(), String> {
    let version = fetch_version(port)?;
    let ws_path = ws_path_from_url(&version.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(2),
    );
    let _ = cdp.call("Target.activateTarget", json!({ "targetId": target_id }));
    Ok(())
}

fn cdp_set_window_state(port: u16, window_state: &str) -> Result<(), String> {
    let targets = list_targets(port)?;
    let target = targets
        .iter()
        .find(|t| t.target_type == "page")
        .ok_or_else(|| "no open browser page target".to_string())?;
    let version = fetch_version(port)?;
    let ws_path = ws_path_from_url(&version.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(3),
    );
    let win = cdp.call(
        "Browser.getWindowForTarget",
        json!({ "targetId": target.id }),
    )?;
    let window_id = win["windowId"]
        .as_i64()
        .ok_or_else(|| "Browser.getWindowForTarget did not return windowId".to_string())?;
    cdp.call(
        "Browser.setWindowBounds",
        json!({
            "windowId": window_id,
            "bounds": { "windowState": window_state }
        }),
    )?;
    Ok(())
}

#[cfg(target_os = "windows")]
fn clear_hidden_window_cache(port: u16) {
    crate::browser_surface::windows_clear_cache(port);
}

#[cfg(target_os = "windows")]
fn os_set_window_visible(port: u16, pid: u32, visible: bool) -> Result<bool, String> {
    crate::browser_surface::windows_set_visible(port, pid, visible)
}

#[cfg(target_os = "macos")]
fn clear_hidden_window_cache(_port: u16) {}

#[cfg(target_os = "macos")]
fn os_set_window_visible(_port: u16, pid: u32, visible: bool) -> Result<bool, String> {
    crate::browser_surface::macos_set_visible(pid, visible)
}

#[cfg(target_os = "linux")]
fn hidden_x11_windows() -> &'static Mutex<HashMap<u16, Vec<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<u16, Vec<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(target_os = "linux")]
fn clear_hidden_window_cache(port: u16) {
    if let Ok(mut map) = hidden_x11_windows().lock() {
        map.remove(&port);
    }
}

#[cfg(target_os = "linux")]
fn parse_hyprland_active_workspace_id(json_text: &str) -> Option<i64> {
    serde_json::from_str::<Value>(json_text)
        .ok()
        .and_then(|v| v["id"].as_i64())
}

#[cfg(target_os = "linux")]
fn parse_wmctrl_window_ids_for_pid(stdout: &str, pid: u32) -> Vec<String> {
    stdout
        .lines()
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let wid = cols.next()?;
            let _desktop = cols.next()?;
            let line_pid: u32 = cols.next()?.parse().ok()?;
            (line_pid == pid).then(|| wid.to_owned())
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn os_set_window_visible(port: u16, pid: u32, visible: bool) -> Result<bool, String> {
    // 1. Hyprland (Wayland): move to/from a dedicated special workspace (scratchpad).
    if env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if !visible {
            let ok = Command::new("hyprctl")
                .args([
                    "dispatch",
                    "movetoworkspacesilent",
                    &format!("special:volvoxcode,pid:{pid}"),
                ])
                .output()
                .is_ok_and(|o| o.status.success());
            if ok {
                return Ok(true);
            }
        } else {
            let target_ws = Command::new("hyprctl")
                .args(["activeworkspace", "-j"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    parse_hyprland_active_workspace_id(&String::from_utf8_lossy(&o.stdout))
                })
                .map(|id| id.to_string())
                .unwrap_or_else(|| "+0".into());
            let ok = Command::new("hyprctl")
                .args([
                    "dispatch",
                    "movetoworkspace",
                    &format!("{target_ws},pid:{pid}"),
                ])
                .output()
                .is_ok_and(|o| o.status.success());
            if ok {
                let _ = Command::new("hyprctl")
                    .args(["dispatch", "focuswindow", &format!("pid:{pid}")])
                    .output();
                return Ok(true);
            }
        }
    }

    // 2. Sway / i3: move to/from scratchpad.
    let sway_or_i3 = if env::var_os("SWAYSOCK").is_some() {
        Some("swaymsg")
    } else if env::var_os("I3SOCK").is_some() {
        Some("i3-msg")
    } else {
        None
    };
    if let Some(bin) = sway_or_i3 {
        let cmd = if visible {
            format!("[pid={pid}] move workspace current, floating disable, focus")
        } else {
            format!("[pid={pid}] move scratchpad")
        };
        if Command::new(bin)
            .arg(&cmd)
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return Ok(true);
        }
    }

    // 3. X11: unmap/map window via xdotool (completely hides from taskbar & workspace),
    //    or fall back to wmctrl hidden+skip_taskbar.
    if env::var_os("DISPLAY").is_some() {
        if !visible {
            if let Ok(out) = Command::new("xdotool")
                .args([
                    "search",
                    "--all",
                    "--pid",
                    &pid.to_string(),
                    "--onlyvisible",
                ])
                .output()
            {
                if out.status.success() {
                    let wids: Vec<String> = String::from_utf8_lossy(&out.stdout)
                        .lines()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    if !wids.is_empty() {
                        let mut unmapped = Vec::new();
                        for wid in wids {
                            if Command::new("xdotool")
                                .args(["windowunmap", &wid])
                                .output()
                                .is_ok_and(|o| o.status.success())
                            {
                                unmapped.push(wid);
                            }
                        }
                        if !unmapped.is_empty() {
                            if let Ok(mut map) = hidden_x11_windows().lock() {
                                map.insert(port, unmapped);
                            }
                            return Ok(true);
                        }
                    }
                }
            }
            if let Ok(out) = Command::new("wmctrl").args(["-lp"]).output() {
                if out.status.success() {
                    let wids =
                        parse_wmctrl_window_ids_for_pid(&String::from_utf8_lossy(&out.stdout), pid);
                    if !wids.is_empty() {
                        let mut hid_any = false;
                        for wid in &wids {
                            if Command::new("wmctrl")
                                .args(["-i", "-r", wid, "-b", "add,hidden,skip_taskbar"])
                                .output()
                                .is_ok_and(|o| o.status.success())
                            {
                                hid_any = true;
                            }
                        }
                        if hid_any {
                            return Ok(true);
                        }
                    }
                }
            }
        } else {
            let mut wids = hidden_x11_windows()
                .lock()
                .ok()
                .and_then(|mut map| map.remove(&port))
                .unwrap_or_default();
            if wids.is_empty() {
                if let Ok(out) = Command::new("xdotool")
                    .args(["search", "--all", "--pid", &pid.to_string(), "--name", ".+"])
                    .output()
                {
                    if out.status.success() {
                        wids = String::from_utf8_lossy(&out.stdout)
                            .lines()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .collect();
                    }
                }
            }
            if !wids.is_empty() {
                let mut mapped_any = false;
                for wid in &wids {
                    if Command::new("xdotool")
                        .args(["windowmap", wid])
                        .output()
                        .is_ok_and(|o| o.status.success())
                    {
                        mapped_any = true;
                        let _ = Command::new("xdotool")
                            .args(["windowactivate", wid])
                            .output();
                    }
                }
                if mapped_any {
                    return Ok(true);
                }
            }
            if let Ok(out) = Command::new("wmctrl").args(["-lp"]).output() {
                if out.status.success() {
                    let wids =
                        parse_wmctrl_window_ids_for_pid(&String::from_utf8_lossy(&out.stdout), pid);
                    let mut shown_any = false;
                    for wid in &wids {
                        if Command::new("wmctrl")
                            .args(["-i", "-r", wid, "-b", "remove,hidden,skip_taskbar"])
                            .output()
                            .is_ok_and(|o| o.status.success())
                        {
                            shown_any = true;
                            let _ = Command::new("wmctrl").args(["-i", "-a", wid]).output();
                        }
                    }
                    if shown_any {
                        return Ok(true);
                    }
                }
            }
        }
    }

    Ok(false)
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn clear_hidden_window_cache(_port: u16) {}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
fn os_set_window_visible(_port: u16, _pid: u32, _visible: bool) -> Result<bool, String> {
    Ok(false)
}

pub(crate) fn read_cached_meta(port: u16) -> Option<RunningCdpMeta> {
    read_cached_meta_in(&volvoxcode_home(), port)
}

fn read_cached_meta_in(home: &Path, port: u16) -> Option<RunningCdpMeta> {
    fs::read_to_string(cdp_meta_path_in(home, port))
        .ok()
        .and_then(|raw| serde_json::from_str::<RunningCdpMeta>(&raw).ok())
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn cleanup_xvfb_helpers(home: &Path, cached: Option<&RunningCdpMeta>) {
    if let Some(meta) = cached {
        #[cfg(target_os = "linux")]
        if let Some(xpid) = meta.surface.xvfb_pid {
            crate::browser_x11::terminate_pid_if_cmdline_contains(xpid, "Xvfb");
        }
        let other_hub_alive = crate::browser_surface::list_hub_entries_in(home)
            .iter()
            .any(|e| e.port != meta.port);
        if !other_hub_alive {
            if let Some(vpid) =
                crate::browser_surface::read_hub_viewer_pid_in(home).or(meta.surface.viewer_pid)
            {
                crate::browser_surface::stop_hub_viewer_gracefully(home, vpid);
            }
            crate::browser_surface::clear_hub_viewer_pid_in(home);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn cleanup_xvfb_helpers(_home: &Path, _cached: Option<&RunningCdpMeta>) {}

fn close_browser_port_in(home: &Path, port: u16) -> Result<(), String> {
    clear_hidden_window_cache(port);
    let cached = read_cached_meta_in(home, port);
    let version = match fetch_version(port) {
        Ok(v) => v,
        Err(e) => {
            cleanup_xvfb_helpers(home, cached.as_ref());
            return Err(e);
        }
    };
    let ws_path = ws_path_from_url(&version.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(3),
    );
    let _ = cdp.call("Browser.close", json!({}));

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if !is_port_alive(port) {
            cleanup_xvfb_helpers(home, cached.as_ref());
            remove_running_meta_in(home, port);
            sleep(Duration::from_millis(250));
            return Ok(());
        }
        sleep(Duration::from_millis(100));
    }
    cleanup_xvfb_helpers(home, cached.as_ref());
    remove_running_meta_in(home, port);
    Ok(())
}

pub fn close_browser_port(port: u16) -> Result<(), String> {
    close_browser_port_in(&volvoxcode_home(), port)
}

#[cfg(unix)]
fn pid_matches_browser_port(port: u16, pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
    if !alive {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        linux_pid_matches_cdp_port(port, pid).is_some()
    }
    #[cfg(target_os = "macos")]
    {
        inspect_native_cdp(port).is_some_and(|m| m.pid == pid)
    }
}

#[cfg(unix)]
fn terminate_browser_pid_if_matching(port: u16, pid: u32) {
    if !pid_matches_browser_port(port, pid) {
        return;
    }
    // If CDP already closed, give the browser a brief moment to finish flushing and exit.
    if !is_port_alive(port) {
        let grace = Instant::now() + Duration::from_secs(1);
        while Instant::now() < grace {
            if !pid_matches_browser_port(port, pid) {
                return;
            }
            sleep(Duration::from_millis(50));
        }
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if !pid_matches_browser_port(port, pid) {
            return;
        }
        sleep(Duration::from_millis(50));
    }
    if pid_matches_browser_port(port, pid) {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
fn terminate_browser_pid_if_matching(port: u16, pid: u32) {
    if pid == 0 || !is_port_alive(port) {
        return;
    }
    if inspect_native_cdp(port).is_some_and(|m| m.pid == pid) {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x08000000)
            .status();
    }
}

fn graceful_shutdown_browser_in(home: &Path, port: u16, pid: u32, profile_dir: Option<&Path>) {
    let cached = read_cached_meta_in(home, port);
    let _ = close_browser_port_in(home, port);
    terminate_browser_pid_if_matching(port, pid);
    cleanup_xvfb_helpers(home, cached.as_ref());
    remove_running_meta_in(home, port);
    if let Some(dir) = profile_dir {
        wait_for_profile_unlock(dir, Duration::from_secs(2));
    }
}

/// Gracefully shuts down any running Chrome instances launched for managed profiles
/// under `volvoxcode_home()`, leaving externally attached browsers untouched.
/// Returns the account IDs whose running browser was closed.
pub fn shutdown_managed_browsers(accounts: &[crate::domain::Account]) -> Vec<String> {
    shutdown_managed_browsers_in(&volvoxcode_home(), accounts)
}

fn shutdown_managed_browsers_in(home: &Path, accounts: &[crate::domain::Account]) -> Vec<String> {
    if !home.exists() {
        return Vec::new();
    }
    struct ShutdownTarget {
        account_id: Option<String>,
        port: u16,
        pid: u32,
        profile_dir: PathBuf,
    }

    let mut seen_ports = std::collections::HashSet::new();
    let mut targets = Vec::new();

    for account in accounts {
        let Some(browser) = account.browser.as_ref() else {
            continue;
        };
        if !browser.is_managed() || validate_profile_under(home, &browser.user_data_dir).is_err() {
            continue;
        }
        let port = browser.effective_port();
        let Some(meta) = inspect_running_cdp_in(home, port) else {
            continue;
        };
        if !meta.matches_browser(browser) {
            continue;
        }
        if seen_ports.insert(port) {
            targets.push(ShutdownTarget {
                account_id: Some(account.id.clone()),
                port,
                pid: meta.pid,
                profile_dir: browser.user_data_dir.clone(),
            });
        }
    }

    if let Ok(entries) = fs::read_dir(home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("cdp-port-") && name.ends_with(".json")) {
                continue;
            }
            let Ok(raw) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let Ok(cached) = serde_json::from_str::<RunningCdpMeta>(&raw) else {
                continue;
            };
            if cached.port == 0 || seen_ports.contains(&cached.port) {
                continue;
            }
            let profile_dir = PathBuf::from(&cached.user_data_dir);
            if validate_profile_under(home, &profile_dir).is_err() {
                continue;
            }
            let Some(live) = inspect_running_cdp_in(home, cached.port) else {
                remove_running_meta_in(home, cached.port);
                continue;
            };
            if !same_dir(Path::new(&live.user_data_dir), &profile_dir)
                || !live.profile_dir.eq_ignore_ascii_case(&cached.profile_dir)
            {
                continue;
            }
            if seen_ports.insert(cached.port) {
                targets.push(ShutdownTarget {
                    account_id: None,
                    port: cached.port,
                    pid: live.pid,
                    profile_dir,
                });
            }
        }
    }

    if targets.is_empty() {
        return Vec::new();
    }

    let closed_ids = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for target in &targets {
            scope.spawn(|| {
                graceful_shutdown_browser_in(
                    home,
                    target.port,
                    target.pid,
                    Some(&target.profile_dir),
                );
                if let Some(id) = &target.account_id {
                    if let Ok(mut ids) = closed_ids.lock() {
                        ids.push(id.clone());
                    }
                }
            });
        }
    });
    closed_ids.into_inner().unwrap_or_default()
}

pub fn wait_for_profile_unlock(profile_dir: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let lock_files = [
        profile_dir.join("SingletonLock"),
        profile_dir.join("lockfile"),
    ];
    while Instant::now() < deadline {
        if !lock_files.iter().any(|p| fs::symlink_metadata(p).is_ok()) {
            break;
        }
        sleep(Duration::from_millis(100));
    }
}

/// Browser lifecycle operations are restricted to managed profiles under `<VOLVOXCODE_HOME>/profiles/<account_id>`.
pub fn validate_managed_profile(profile_dir: &Path) -> Result<(), String> {
    let root = volvoxcode_home();
    validate_profile_under(&root, profile_dir)
}

fn validate_profile_under(root: &Path, profile_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(root).map_err(|e| format!("managed profile root: {e}"))?;
    let root = fs::canonicalize(root).map_err(|e| format!("managed profile root: {e}"))?;
    let mut existing = profile_dir.to_path_buf();
    let mut suffix = Vec::new();
    while !existing.exists() {
        suffix.push(
            existing
                .file_name()
                .ok_or("invalid profile path")?
                .to_owned(),
        );
        if !existing.pop() {
            return Err("invalid profile path".into());
        }
    }
    let mut profile = fs::canonicalize(existing).map_err(|e| e.to_string())?;
    for part in suffix.iter().rev() {
        profile.push(part);
    }
    let relative = profile
        .strip_prefix(&root)
        .map_err(|_| "refusing to manage an external Chrome profile".to_string())?;
    let parts: Vec<_> = relative.components().collect();
    let managed = parts.len() == 2
        && parts[0].as_os_str() == "profiles"
        && matches!(parts[1], std::path::Component::Normal(_));
    if !managed {
        return Err("refusing to manage a non-managed profile directory".into());
    }
    Ok(())
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

pub fn ensure_browser(opts: &LaunchOptions) -> Result<BrowserSession, String> {
    if opts.driver == crate::domain::BrowserDriverMode::Gui {
        return Err(
            "this provider operation currently requires driver=\"cdp\" (GUI-only web-chat adapter not implemented yet; BrowserSurfaceBackend is available for driver=\"gui\" in browser_control)"
                .into(),
        );
    }
    if let Ok(version) = fetch_version(opts.port) {
        let meta = inspect_running_cdp_alive(opts.port)
            .ok_or("cannot verify the profile of the existing CDP browser")?;
        let requested = opts
            .profile_sub_dir
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Default");
        if !same_dir(Path::new(&meta.user_data_dir), &opts.profile_dir)
            || !meta.profile_dir.eq_ignore_ascii_case(requested)
        {
            return Err("CDP port belongs to a different profile; choose a different port".into());
        }
        return Ok(BrowserSession {
            port: opts.port,
            ws_path: ws_path_from_url(&version.ws_url)?,
            profile_dir: opts.profile_dir.clone(),
            child: None,
            detached: true,
            launched_new: false,
        });
    }
    validate_managed_profile(&opts.profile_dir)?;
    launch_browser(opts)
}

/// Whether the current OS session has a graphical display capable of hosting a GUI Chrome window.
/// On desktop OSes (Windows, macOS, or Linux with `DISPLAY`/`WAYLAND_DISPLAY`), volvoxcode launches
/// Chrome in GUI mode and hides it at the OS level so `/account view` and `/account hide` never
/// restart Chrome or close tabs. Pure headless servers/containers fall back to `--headless=new`.
fn has_gui_display() -> bool {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        true
    }
    #[cfg(target_os = "linux")]
    {
        env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

pub fn launch_browser(opts: &LaunchOptions) -> Result<BrowserSession, String> {
    let binary = find_chrome_binary().ok_or_else(|| {
        "could not locate Chrome/Chromium/Edge binary. Install Chrome or set CHROME_BIN."
            .to_string()
    })?;

    if opts.xvfb {
        #[cfg(not(target_os = "linux"))]
        {
            return Err("--xvfb is only supported on Linux".to_string());
        }
    }

    let clean_profile_dir = crate::domain::strip_windows_verbatim_prefix(opts.profile_dir.clone());
    fs::create_dir_all(&clean_profile_dir)
        .map_err(|e| format!("create profile dir '{}': {e}", clean_profile_dir.display()))?;
    wait_for_profile_unlock(&clean_profile_dir, Duration::from_secs(2));

    let port_file = clean_profile_dir.join("DevToolsActivePort");
    let _ = fs::remove_file(&port_file);

    let sub_dir = opts
        .profile_sub_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (win_w, win_h) = opts.window_size.unwrap_or((1280, 900));

    #[cfg(target_os = "linux")]
    let (xvfb_instance, use_xvfb_bridge) = {
        if opts.xvfb {
            let inst = crate::browser_x11::spawn_xvfb(win_w, win_h)?;
            (Some(inst), false)
        } else if has_gui_display()
            && !crate::browser_x11::has_tiling_scratchpad_wm()
            && crate::browser_x11::has_host_x11_display()
        {
            if crate::browser_x11::which_xvfb().is_some() {
                match crate::browser_x11::spawn_xvfb(win_w, win_h) {
                    Ok(inst) => (Some(inst), true),
                    Err(_) => (None, false),
                }
            } else {
                crate::browser_x11::warn_xvfb_missing_once();
                (None, false)
            }
        } else {
            (None, false)
        }
    };

    #[cfg(target_os = "linux")]
    let using_xvfb = xvfb_instance.is_some();
    #[cfg(not(target_os = "linux"))]
    let using_xvfb = false;

    let start_hidden_gui = opts.headless && !using_xvfb && !opts.xvfb && has_gui_display();
    let actual_headless = opts.headless && !using_xvfb && !opts.xvfb && !start_hidden_gui;
    let surface_kind = crate::browser_surface::detect_surface_kind(has_gui_display(), opts.xvfb);

    let mut cmd = Command::new(&binary);
    #[cfg(target_os = "linux")]
    if let Some(ref xvfb) = xvfb_instance {
        for flag in crate::browser_surface::chrome_surface_flags(
            crate::browser_surface::SurfaceKind::LinuxXvfbBridge,
        ) {
            cmd.arg(flag);
        }
        crate::browser_x11::apply_xvfb_chrome_env(&mut cmd, &xvfb.display);
        if crate::browser_x11::should_enable_llvmpipe_webgl() {
            cmd.arg("--ignore-gpu-blocklist");
        }
    } else if actual_headless {
        for flag in crate::browser_surface::chrome_surface_flags(
            crate::browser_surface::SurfaceKind::Headless,
        ) {
            cmd.arg(flag);
        }
        cmd.env_remove("WAYLAND_DISPLAY")
            .env_remove("X_PRIVILEGED_WAYLAND_SOCKET");
    } else if start_hidden_gui && !crate::browser_surface::prefers_unminimized_hide(surface_kind) {
        cmd.arg("--start-minimized");
    }
    #[cfg(not(target_os = "linux"))]
    if actual_headless {
        for flag in crate::browser_surface::chrome_surface_flags(
            crate::browser_surface::SurfaceKind::Headless,
        ) {
            cmd.arg(flag);
        }
    } else {
        for flag in crate::browser_surface::chrome_surface_flags(surface_kind) {
            cmd.arg(flag);
        }
        if start_hidden_gui && !crate::browser_surface::prefers_unminimized_hide(surface_kind) {
            cmd.arg("--start-minimized");
        }
    }

    cmd.arg(format!("--window-size={win_w},{win_h}"));
    if opts.driver == crate::domain::BrowserDriverMode::Cdp {
        cmd.arg(format!("--remote-debugging-port={}", opts.port));
    }
    cmd.arg(format!("--user-data-dir={}", clean_profile_dir.display()));
    if let Some(sub) = sub_dir {
        cmd.arg(format!("--profile-directory={sub}"));
    }
    cmd.arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg(&opts.initial_url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if opts.detached {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NEW_PROCESS_GROUP (0x200) | DETACHED_PROCESS (0x8)
            cmd.creation_flags(0x0000_0200 | 0x0000_0008);
        }
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            #[cfg(target_os = "linux")]
            if let Some(ref xvfb) = xvfb_instance {
                crate::browser_x11::terminate_pid_if_cmdline_contains(xvfb.pid, "Xvfb");
            }
            return Err(format!("launch browser ({}): {e}", binary.display()));
        }
    };
    let pid = child.id();
    #[cfg(target_os = "windows")]
    let _launch_cloak_guard = if !actual_headless
        && surface_kind == crate::browser_surface::SurfaceKind::WindowsCloakedVisible
    {
        Some(crate::browser_surface::windows_start_launch_cloak_guard(
            pid,
        ))
    } else {
        None
    };

    let finalize_launch = |ready_port: u16| {
        let user_data_dir = clean_profile_dir.to_string_lossy().to_string();
        let account_label =
            crate::browser_surface::derive_account_label(&user_data_dir, ready_port);

        #[cfg(target_os = "linux")]
        let (surface, window_hidden, mode_label) = if let Some(ref xvfb) = xvfb_instance {
            let entry = crate::browser_surface::BrowserHubEntry {
                port: ready_port,
                pid,
                label: account_label.clone(),
                xvfb_display: xvfb.display.clone(),
                width: win_w,
                height: win_h,
                driver: opts.driver,
                lease_key: None,
            };
            let vpid = if use_xvfb_bridge && !opts.headless {
                open_or_focus_hub_viewer(&volvoxcode_home(), &entry).ok()
            } else {
                None
            };
            let hidden = vpid.is_none();
            let mode = if vpid.is_some() {
                "visible"
            } else if opts.xvfb {
                "xvfb"
            } else {
                "hidden"
            }
            .to_string();
            (
                crate::browser_surface::BrowserSurfaceMeta {
                    account_label: Some(account_label),
                    xvfb_pid: Some(xvfb.pid),
                    xvfb_display: Some(xvfb.display.clone()),
                    viewer_pid: vpid,
                    width: win_w,
                    height: win_h,
                    driver: opts.driver,
                    lease_key: None,
                },
                hidden,
                mode,
            )
        } else {
            let mode = if actual_headless {
                "headless"
            } else if start_hidden_gui {
                "hidden"
            } else {
                "visible"
            }
            .to_string();
            (
                crate::browser_surface::BrowserSurfaceMeta {
                    account_label: Some(account_label),
                    width: win_w,
                    height: win_h,
                    ..Default::default()
                },
                start_hidden_gui,
                mode,
            )
        };
        #[cfg(not(target_os = "linux"))]
        let (surface, window_hidden, mode_label) = {
            let mode = if actual_headless {
                "headless"
            } else if start_hidden_gui {
                "hidden"
            } else {
                "visible"
            }
            .to_string();
            (
                crate::browser_surface::BrowserSurfaceMeta {
                    account_label: Some(account_label),
                    width: win_w,
                    height: win_h,
                    ..Default::default()
                },
                start_hidden_gui,
                mode,
            )
        };

        save_running_meta(&RunningCdpMeta {
            port: ready_port,
            user_data_dir,
            profile_dir: sub_dir.unwrap_or("Default").to_string(),
            mode: mode_label,
            headless: actual_headless,
            window_hidden,
            xvfb: using_xvfb || opts.xvfb,
            pid,
            surface,
        });
        if start_hidden_gui {
            let _ = hide_background_browser_window_only(ready_port);
        } else {
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            if !actual_headless && has_gui_display() {
                let _ = set_browser_window_visible(ready_port, true);
            }
        }
    };

    let start = Instant::now();
    let timeout = Duration::from_secs(15);
    while start.elapsed() < timeout {
        if let Ok(Some(status)) = child.try_wait() {
            #[cfg(target_os = "linux")]
            if let Some(ref xvfb) = xvfb_instance {
                crate::browser_x11::terminate_pid_if_cmdline_contains(xvfb.pid, "Xvfb");
            }
            return Err(format!(
                "browser exited immediately with status {status}. Check if another Chrome instance is locking '{}'.",
                clean_profile_dir.display()
            ));
        }

        if opts.port != 0 {
            if let Ok(ver) = fetch_version(opts.port) {
                if let Ok(ws_path) = ws_path_from_url(&ver.ws_url) {
                    finalize_launch(opts.port);
                    return Ok(BrowserSession {
                        port: opts.port,
                        ws_path,
                        profile_dir: clean_profile_dir.clone(),
                        child: Some(child),
                        detached: opts.detached,
                        launched_new: true,
                    });
                }
            }
        }

        if let Ok(content) = fs::read_to_string(&port_file) {
            let lines: Vec<&str> = content.lines().collect();
            if lines.len() >= 2 {
                if let Ok(port) = lines[0].trim().parse::<u16>() {
                    let ws_path = lines[1].trim().to_string();
                    if is_port_alive(port) {
                        finalize_launch(port);
                        return Ok(BrowserSession {
                            port,
                            ws_path,
                            profile_dir: clean_profile_dir.clone(),
                            child: Some(child),
                            detached: opts.detached,
                            launched_new: true,
                        });
                    }
                }
            }
        }

        sleep(Duration::from_millis(100));
    }

    let _ = child.kill();
    let _ = child.wait();
    #[cfg(target_os = "linux")]
    if let Some(ref xvfb) = xvfb_instance {
        crate::browser_x11::terminate_pid_if_cmdline_contains(xvfb.pid, "Xvfb");
    }
    Err(format!(
        "timed out waiting for Chrome DevTools on port {} (profile: {})",
        opts.port,
        opts.profile_dir.display()
    ))
}

pub fn ws_path_from_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return Ok(trimmed.to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid ws url '{trimmed}': {e}"))?;
    let mut path = parsed.path().to_string();
    if let Some(q) = parsed.query() {
        path.push('?');
        path.push_str(q);
    }
    Ok(path)
}

fn http_request(port: u16, method: &str, path: &str, timeout: Duration) -> Result<String, String> {
    http_request_with_timeouts(port, method, path, Duration::from_millis(500), timeout)
}

fn http_request_with_timeouts(
    port: u16,
    method: &str,
    path: &str,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> Result<String, String> {
    let addr: SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|e| format!("invalid address: {e}"))?;
    let mut stream = TcpStream::connect_timeout(&addr, connect_timeout)
        .map_err(|e| format!("connect 127.0.0.1:{port}: {e}"))?;
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write HTTP request: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("flush HTTP request: {e}"))?;

    read_http_response(&mut stream)
}

struct HttpHead {
    status_code: u16,
    content_length: Option<usize>,
    is_chunked: bool,
}

fn parse_http_head(raw: &[u8]) -> HttpHead {
    let head = String::from_utf8_lossy(raw);
    let status_line = head.lines().next().unwrap_or_default();
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in head.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "content-length" {
                content_length = val.parse().ok();
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            }
        }
    }

    HttpHead {
        status_code,
        content_length,
        is_chunked,
    }
}

fn finalize_http_body(status_code: u16, is_chunked: bool, body: &[u8]) -> Result<String, String> {
    let decoded = if is_chunked {
        decode_chunked(body)?
    } else {
        body.to_vec()
    };
    let text = String::from_utf8_lossy(&decoded).to_string();

    if !(200..300).contains(&status_code) {
        return Err(format!("HTTP {status_code}: {text}"));
    }
    Ok(text)
}

fn read_http_response(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = stream
            .read(&mut chunk)
            .map_err(|e| format!("read HTTP headers: {e}"))?;
        if n == 0 {
            return Err("malformed HTTP response (EOF before headers)".to_string());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > 65536 {
            return Err("HTTP response headers too large".to_string());
        }
    };

    let head = parse_http_head(&buf[..header_end]);
    let mut body = buf[header_end + 4..].to_vec();
    if head.is_chunked {
        while !is_chunked_complete(&body) {
            let n = stream
                .read(&mut chunk)
                .map_err(|e| format!("read chunked HTTP body: {e}"))?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    } else if let Some(len) = head.content_length {
        while body.len() < len {
            let need = len - body.len();
            let to_read = need.min(chunk.len());
            let n = stream
                .read(&mut chunk[..to_read])
                .map_err(|e| format!("read HTTP body: {e}"))?;
            if n == 0 {
                return Err(format!(
                    "truncated HTTP body (expected {len} bytes, got {})",
                    body.len()
                ));
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(len);
    } else {
        stream
            .read_to_end(&mut body)
            .map_err(|e| format!("read HTTP response: {e}"))?;
    }

    finalize_http_body(head.status_code, head.is_chunked, &body)
}

fn is_chunked_complete(mut data: &[u8]) -> bool {
    loop {
        let Some(pos) = data.windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let len_line = std::str::from_utf8(&data[..pos])
            .ok()
            .and_then(|s| s.split(';').next())
            .unwrap_or("")
            .trim();
        let Ok(size) = usize::from_str_radix(len_line, 16) else {
            return false;
        };
        data = &data[pos + 2..];
        if size == 0 {
            return data.windows(2).any(|w| w == b"\r\n") || data.is_empty();
        }
        if data.len() < size + 2 {
            return false;
        }
        data = &data[size + 2..];
    }
}

pub fn parse_http_response(raw: &[u8]) -> Result<String, String> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response (missing header separator)".to_string())?;
    let head = parse_http_head(&raw[..sep]);
    finalize_http_body(head.status_code, head.is_chunked, &raw[sep + 4..])
}

fn decode_chunked(mut data: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(pos) = data.windows(2).position(|w| w == b"\r\n") {
        let len_line = std::str::from_utf8(&data[..pos])
            .map_err(|e| format!("chunk size utf8: {e}"))?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(len_line, 16)
            .map_err(|e| format!("invalid chunk size '{len_line}': {e}"))?;
        data = &data[pos + 2..];
        if size == 0 {
            break;
        }
        if data.len() < size {
            return Err("truncated chunked body".to_string());
        }
        out.extend_from_slice(&data[..size]);
        data = &data[size..];
        if data.starts_with(b"\r\n") {
            data = &data[2..];
        }
    }
    Ok(out)
}

pub use crate::cdp::CdpClient;

#[cfg(test)]
pub(crate) struct MockHttpServer {
    pub port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(test)]
impl MockHttpServer {
    pub fn spawn(mut handler: impl FnMut(TcpStream, &str, u16) + Send + 'static) -> Self {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = stop.clone();
        let thread = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                if let Ok((mut stream, _)) = listener.accept() {
                    // macOS/BSD sockets inherit O_NONBLOCK from the listener; restore
                    // blocking I/O before reading HTTP headers or WebSocket frames.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let mut req = [0u8; 4096];
                    let mut len = 0;
                    while len < req.len() {
                        match stream.read(&mut req[len..]) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                len += n;
                                if req[..len].windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let req_str = String::from_utf8_lossy(&req[..len]).into_owned();
                    handler(stream, &req_str, port);
                } else {
                    sleep(Duration::from_millis(5));
                }
            }
        });
        Self {
            port,
            stop,
            thread: Some(thread),
        }
    }

    pub fn write_json(mut stream: TcpStream, body: &str) {
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = stream.write_all(resp.as_bytes());
    }

    pub fn accept_ws(
        mut stream: TcpStream,
        req_str: &str,
    ) -> tokio_tungstenite::tungstenite::protocol::WebSocket<TcpStream> {
        let key = req_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| v.trim())
            })
            .unwrap_or("");
        let accept = tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
        let hs = format!(
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        let _ = stream.write_all(hs.as_bytes());
        tokio_tungstenite::tungstenite::protocol::WebSocket::from_raw_socket(
            stream,
            tokio_tungstenite::tungstenite::protocol::Role::Server,
            None,
        )
    }
}

#[cfg(test)]
impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
struct WsFrame {
    opcode: u8,
    payload: Vec<u8>,
}

#[cfg(test)]
fn read_ws_frame(stream: &mut TcpStream) -> std::io::Result<WsFrame> {
    let mut header = [0u8; 2];
    stream.read_exact(&mut header)?;
    let opcode = header[0] & 0x0F;
    let masked = (header[1] & 0x80) != 0;
    let mut len = (header[1] & 0x7F) as usize;
    if len == 126 {
        let mut ext = [0u8; 2];
        stream.read_exact(&mut ext)?;
        len = u16::from_be_bytes(ext) as usize;
    } else if len == 127 {
        let mut ext = [0u8; 8];
        stream.read_exact(&mut ext)?;
        len = u64::from_be_bytes(ext) as usize;
    }
    let mask = if masked {
        let mut m = [0u8; 4];
        stream.read_exact(&mut m)?;
        Some(m)
    } else {
        None
    };
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    if let Some(m) = mask {
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= m[i % 4];
        }
    }
    Ok(WsFrame { opcode, payload })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn test_ws_path_from_url() {
        assert_eq!(
            ws_path_from_url("ws://127.0.0.1:9222/devtools/page/ABC").unwrap(),
            "/devtools/page/ABC"
        );
        assert_eq!(
            ws_path_from_url("/devtools/browser/123").unwrap(),
            "/devtools/browser/123"
        );
    }

    #[test]
    fn test_parse_http_response_plain_and_chunked() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        assert_eq!(parse_http_response(plain).unwrap(), "hello");

        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(parse_http_response(chunked).unwrap(), "hello world");

        let err_resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 4\r\n\r\nnope";
        assert!(parse_http_response(err_resp)
            .unwrap_err()
            .contains("HTTP 404"));
    }

    #[test]
    fn test_cdp_client_handles_events_pings_and_fragmentation() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = Vec::new();
            while !req.ends_with(b"\r\n\r\n") {
                let mut b = [0u8; 1];
                stream.read_exact(&mut b).unwrap();
                req.push(b[0]);
            }
            let request = String::from_utf8(req).unwrap();
            let key = request
                .lines()
                .find_map(|line| {
                    let (name, val) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("sec-websocket-key")
                        .then(|| val.trim())
                })
                .unwrap();
            let accept =
                tokio_tungstenite::tungstenite::handshake::derive_accept_key(key.as_bytes());
            write!(stream, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").unwrap();

            // Read client's CDP request
            let req_frame = read_ws_frame(&mut stream).unwrap();
            let req_json: Value = serde_json::from_slice(&req_frame.payload).unwrap();
            let id = req_json["id"].as_u64().unwrap();

            // 1. Send an async CDP event (no id)
            let ev = br#"{"method":"Runtime.consoleAPICalled","params":{}}"#;
            let mut f1 = vec![0x81, ev.len() as u8];
            f1.extend_from_slice(ev);
            stream.write_all(&f1).unwrap();

            // 2. Send a WebSocket Ping
            let mut ping = vec![0x89, 2];
            ping.extend_from_slice(b"hi");
            stream.write_all(&ping).unwrap();

            // Expect Pong back
            let pong = read_ws_frame(&mut stream).unwrap();
            assert_eq!(pong.opcode, 0xA);
            assert_eq!(pong.payload, b"hi");

            // 3. Send fragmented response matching id
            let full = format!(r#"{{"id":{id},"result":{{"ok":true}}}}"#);
            let split = full.len() / 2;
            let part1 = &full.as_bytes()[..split];
            let part2 = &full.as_bytes()[split..];

            let mut frag1 = vec![0x01, part1.len() as u8]; // FIN=0, opcode=text
            frag1.extend_from_slice(part1);
            stream.write_all(&frag1).unwrap();

            let mut frag2 = vec![0x80, part2.len() as u8]; // FIN=1, opcode=continuation
            frag2.extend_from_slice(part2);
            stream.write_all(&frag2).unwrap();
        });

        let mut client = CdpClient::connect(port, "/devtools/page/test").unwrap();
        let res = client
            .call("Runtime.evaluate", json!({"expression": "1+1"}))
            .unwrap();
        assert_eq!(res["ok"], json!(true));
        worker.join().unwrap();
    }

    #[test]
    fn test_http_request_does_not_wait_for_eof_when_content_length_present() {
        use std::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel::<()>();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req_buf = [0u8; 512];
            let _ = stream.read(&mut req_buf);
            // Intentionally omit space after Content-Length: and keep socket open
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length:11\r\n\r\nhello world")
                .unwrap();
            stream.flush().unwrap();
            // Hold socket open until client finishes reading
            let _ = rx.recv_timeout(Duration::from_secs(2));
        });

        let start = Instant::now();
        let body = http_request(port, "GET", "/json/version", Duration::from_millis(900)).unwrap();
        assert_eq!(body, "hello world");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "http_request waited for EOF instead of honoring Content-Length"
        );
        let _ = tx.send(());
        server.join().unwrap();
    }

    #[test]
    fn test_parse_linux_cmdline_and_cdp_meta() {
        // 1. Live Chrome SetProcessTitle format (single NUL, space-joined argv)
        let title_bytes = b"/opt/google/chrome/chrome --remote-debugging-port=9222 --user-data-dir=/home/test-user/.volvoxcode/profile --no-first-run --no-default-browser-check https://gemini.google.com/app\0";
        let args = parse_linux_cmdline_bytes(title_bytes);
        let meta = parse_browser_args(9222, 1234, &args).unwrap();
        assert_eq!(meta.port, 9222);
        assert_eq!(meta.pid, 1234);
        assert_eq!(meta.user_data_dir, "/home/test-user/.volvoxcode/profile");
        assert_eq!(meta.profile_dir, "Default");
        assert_eq!(meta.mode, "visible");
        assert!(!meta.headless);
        assert!(!meta.xvfb);

        // 2. Single-NUL cmdline with spaces inside binary, user-data-dir, and profile-directory
        let spaced_bytes = b"/opt/My Chrome/chrome --headless=new --remote-debugging-port=9333 --user-data-dir=/home/test-user/My Data --profile-directory=Profile 2 --no-first-run about:blank\0";
        let spaced_args = parse_linux_cmdline_bytes(spaced_bytes);
        assert_eq!(spaced_args[0], "/opt/My Chrome/chrome");
        let meta2 = parse_browser_args(9333, 42, &spaced_args).unwrap();
        assert_eq!(meta2.user_data_dir, "/home/test-user/My Data");
        assert_eq!(meta2.profile_dir, "Profile 2");
        assert_eq!(meta2.mode, "headless");
        assert!(meta2.headless);

        // 3. Standard kernel NUL-separated argv with Xvfb
        let nul_bytes = b"/usr/bin/chromium\0--ozone-platform=x11\0--remote-debugging-port=9444\0--user-data-dir=/tmp/prof\0--profile-directory=Profile 1\0";
        let nul_args = parse_linux_cmdline_bytes(nul_bytes);
        let meta3 = parse_browser_args(9444, 77, &nul_args).unwrap();
        assert_eq!(meta3.mode, "xvfb");
        assert!(meta3.xvfb);
        assert!(!meta3.headless);
        assert_eq!(meta3.profile_dir, "Profile 1");

        // 4. Child helper processes (`--type=renderer`) and mismatched ports must be ignored
        let renderer = b"/opt/google/chrome/chrome --type=renderer --remote-debugging-port=9222\0";
        assert!(parse_browser_args(9222, 99, &parse_linux_cmdline_bytes(renderer)).is_none());
        assert!(parse_browser_args(9999, 1234, &args).is_none());
    }
    #[test]
    fn managed_profile_validation_allows_new_profiles_but_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            validate_profile_under(root.path(), &root.path().join("profiles/gemini-web")).is_ok()
        );
        assert!(validate_profile_under(root.path(), &root.path().join("unrelated")).is_err());
        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.path().join("profiles")).unwrap();
            assert!(
                validate_profile_under(root.path(), &root.path().join("profiles/gemini-web"))
                    .is_err()
            );
        }
    }

    #[test]
    fn shutdown_managed_browsers_closes_only_matching_managed_profiles() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        let home = tempfile::tempdir().unwrap();
        let managed_profile = home.path().join("profiles/claude-web");
        fs::create_dir_all(&managed_profile).unwrap();
        let external_dir = tempfile::tempdir().unwrap();

        let managed_closed = Arc::new(AtomicBool::new(false));
        let managed_alive = Arc::new(AtomicBool::new(true));
        let managed_closed_srv = managed_closed.clone();
        let managed_alive_srv = managed_alive.clone();
        let managed_srv = MockHttpServer::spawn(move |stream, req_str, port| {
            if !managed_alive_srv.load(Ordering::SeqCst) {
                return;
            }
            if req_str.starts_with("GET /json/version ") {
                let body = json!({
                    "Browser": "Chrome/130.0.0.0",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/test")
                })
                .to_string();
                MockHttpServer::write_json(stream, &body);
            } else if req_str.contains("/devtools/browser/test") {
                let mut ws = MockHttpServer::accept_ws(stream, req_str);
                if let Ok(tokio_tungstenite::tungstenite::Message::Text(txt)) = ws.read() {
                    let req: Value = serde_json::from_str(&txt).unwrap();
                    if req["method"] == "Browser.close" {
                        managed_closed_srv.store(true, Ordering::SeqCst);
                        let _ = ws.send(tokio_tungstenite::tungstenite::Message::Text(
                            json!({"id": req["id"], "result": {}}).to_string().into(),
                        ));
                        managed_alive_srv.store(false, Ordering::SeqCst);
                    }
                }
            }
        });

        let external_closed = Arc::new(AtomicBool::new(false));
        let external_closed_srv = external_closed.clone();
        let external_srv = MockHttpServer::spawn(move |stream, req_str, port| {
            if req_str.starts_with("GET /json/version ") {
                let body = json!({
                    "Browser": "Chrome/130.0.0.0",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/ext")
                })
                .to_string();
                MockHttpServer::write_json(stream, &body);
            } else if req_str.contains("/devtools/browser/ext") {
                external_closed_srv.store(true, Ordering::SeqCst);
                let _ = MockHttpServer::accept_ws(stream, req_str);
            }
        });

        let managed_meta = RunningCdpMeta {
            port: managed_srv.port,
            user_data_dir: managed_profile.to_string_lossy().into_owned(),
            profile_dir: "Default".into(),
            mode: "headless".into(),
            headless: true,
            window_hidden: false,
            xvfb: false,
            pid: 0,
            surface: crate::browser_surface::BrowserSurfaceMeta::default(),
        };
        fs::write(
            cdp_meta_path_in(home.path(), managed_srv.port),
            serde_json::to_string_pretty(&managed_meta).unwrap(),
        )
        .unwrap();

        let accounts = vec![
            crate::domain::Account {
                id: "claude-main".into(),
                provider: "claude-web".into(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: Some(crate::domain::AccountBrowser {
                    port: managed_srv.port,
                    user_data_dir: managed_profile,
                    profile_directory: None,
                    managed: true,
                    driver: crate::domain::BrowserDriverMode::Cdp,
                }),
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
            crate::domain::Account {
                id: "gemini-ext".into(),
                provider: "gemini-web".into(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: Some(crate::domain::AccountBrowser::external(
                    external_srv.port,
                    external_dir.path().to_path_buf(),
                    None,
                )),
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        ];

        let _closed = shutdown_managed_browsers_in(home.path(), &accounts);
        assert!(managed_closed.load(Ordering::SeqCst));
        assert!(!external_closed.load(Ordering::SeqCst));
        assert!(!cdp_meta_path_in(home.path(), managed_srv.port).exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_linux_window_visibility_parsers() {
        assert_eq!(
            parse_hyprland_active_workspace_id(r#"{"id": 3, "name": "3"}"#),
            Some(3)
        );
        assert_eq!(parse_hyprland_active_workspace_id("not json"), None);

        let wmctrl_out = "\
0x03400003  0 12345  host Gemini - Google Chrome
0x03800001  1 99999  host Terminal
0x03400010  0 12345  host Another Chrome Window
";
        assert_eq!(
            parse_wmctrl_window_ids_for_pid(wmctrl_out, 12345),
            vec!["0x03400003".to_string(), "0x03400010".to_string()]
        );
        assert!(parse_wmctrl_window_ids_for_pid(wmctrl_out, 11111).is_empty());
    }

    #[test]
    fn running_meta_persists_window_hidden_and_fast_active_verifies_profile() {
        let home = tempfile::tempdir().unwrap();
        let profile_a = home.path().join("profiles/acct-a");
        let profile_b = home.path().join("profiles/acct-b");
        fs::create_dir_all(&profile_a).unwrap();
        fs::create_dir_all(&profile_b).unwrap();

        let srv = MockHttpServer::spawn(move |stream, req_str, port| {
            if req_str.starts_with("GET /json/version ") {
                let body = json!({
                    "Browser": "Chrome/130.0.0.0",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/test")
                })
                .to_string();
                MockHttpServer::write_json(stream, &body);
            }
        });
        let meta = RunningCdpMeta {
            port: srv.port,
            user_data_dir: profile_a.to_string_lossy().into_owned(),
            profile_dir: "Default".into(),
            mode: "visible".into(),
            headless: false,
            window_hidden: false,
            xvfb: false,
            pid: 0,
            surface: crate::browser_surface::BrowserSurfaceMeta::default(),
        };
        fs::write(
            cdp_meta_path_in(home.path(), srv.port),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        let browser_a = crate::domain::AccountBrowser {
            port: srv.port,
            user_data_dir: profile_a.clone(),
            profile_directory: None,
            managed: true,
            driver: crate::domain::BrowserDriverMode::Cdp,
        };
        let browser_b = crate::domain::AccountBrowser {
            port: srv.port,
            user_data_dir: profile_b,
            profile_directory: None,
            managed: true,
            driver: crate::domain::BrowserDriverMode::Cdp,
        };
        assert!(is_browser_active_fast_in(home.path(), &browser_a));
        assert!(!is_browser_active_fast_in(home.path(), &browser_b));

        update_running_window_hidden_in(home.path(), srv.port, true);
        let hidden_meta = inspect_running_cdp_in(home.path(), srv.port).unwrap();
        assert!(!hidden_meta.headless);
        assert!(hidden_meta.window_hidden);
        assert!(hidden_meta.is_hidden_or_headless());
        assert_eq!(hidden_meta.mode, "hidden");

        update_running_window_hidden_in(home.path(), srv.port, false);
        let shown_meta = inspect_running_cdp_in(home.path(), srv.port).unwrap();
        assert!(!shown_meta.window_hidden);
        assert!(!shown_meta.is_hidden_or_headless());
        assert_eq!(shown_meta.mode, "visible");
    }

    #[test]
    fn running_cdp_meta_merges_surface_state_cleanly() {
        let live = parse_browser_args(
            9333,
            4242,
            &[
                "/usr/bin/google-chrome".into(),
                "--ozone-platform=x11".into(),
                "--remote-debugging-port=9333".into(),
                "--user-data-dir=/tmp/vxc-prof".into(),
            ],
        )
        .unwrap();
        assert!(live.xvfb);
        assert_eq!(live.mode, "xvfb");

        let cached = RunningCdpMeta {
            port: 9333,
            user_data_dir: "/tmp/vxc-prof".into(),
            profile_dir: "Default".into(),
            mode: "hidden".into(),
            headless: false,
            window_hidden: true,
            xvfb: true,
            pid: 4242,
            surface: crate::browser_surface::BrowserSurfaceMeta {
                account_label: Some("vxc-prof".into()),
                xvfb_pid: Some(5001),
                xvfb_display: Some(":105".into()),
                viewer_pid: None,
                width: 1280,
                height: 900,
                ..Default::default()
            },
        };
        let merged = merge_cached_window_state(live, Some(&cached));
        assert_eq!(merged.surface.xvfb_pid, Some(5001));
        assert_eq!(merged.surface.xvfb_display.as_deref(), Some(":105"));
        assert!(merged.window_hidden);
        assert_eq!(merged.mode, "hidden");
        assert_eq!(merged.surface.width, 1280);
        assert_eq!(merged.surface.height, 900);
    }

    #[test]
    fn update_running_viewer_state_toggles_viewer_pid_and_mode() {
        let home = tempfile::tempdir().unwrap();
        let meta = RunningCdpMeta {
            port: 9444,
            user_data_dir: "/tmp/vxc-prof".into(),
            profile_dir: "Default".into(),
            mode: "hidden".into(),
            headless: false,
            window_hidden: true,
            xvfb: true,
            pid: 4242,
            surface: crate::browser_surface::BrowserSurfaceMeta {
                account_label: Some("vxc-prof".into()),
                xvfb_pid: Some(5001),
                xvfb_display: Some(":108".into()),
                viewer_pid: None,
                width: 1280,
                height: 900,
                ..Default::default()
            },
        };
        fs::write(
            cdp_meta_path_in(home.path(), 9444),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();

        update_running_viewer_state_in(home.path(), 9444, false, Some(7777));
        let shown = read_cached_meta_in(home.path(), 9444).unwrap();
        assert!(!shown.window_hidden);
        assert_eq!(shown.surface.viewer_pid, Some(7777));
        assert_eq!(shown.mode, "visible");

        update_running_viewer_state_in(home.path(), 9444, true, None);
        let hidden = read_cached_meta_in(home.path(), 9444).unwrap();
        assert!(hidden.window_hidden);
        assert_eq!(hidden.surface.viewer_pid, None);
        assert_eq!(hidden.mode, "hidden");
    }

    #[test]
    fn gui_surface_viewer_state_updates_and_closes_atomically() {
        let home = tempfile::tempdir().unwrap();
        let meta = RunningCdpMeta {
            port: 0,
            user_data_dir: "/tmp/volvoxcode-public-browser-gui".into(),
            profile_dir: "Default".into(),
            mode: "hidden".into(),
            headless: false,
            window_hidden: true,
            xvfb: true,
            pid: 55123,
            surface: crate::browser_surface::BrowserSurfaceMeta {
                account_label: Some("browser".into()),
                xvfb_pid: Some(55120),
                xvfb_display: Some(":119".into()),
                viewer_pid: None,
                width: 1280,
                height: 900,
                driver: crate::domain::BrowserDriverMode::Gui,
                lease_key: Some("gemini-test-gui".into()),
            },
        };
        save_surface_meta_in(home.path(), &meta);

        update_surface_viewer_state_in(home.path(), 55123, false, Some(8888));
        let shown: RunningCdpMeta = serde_json::from_str(
            &fs::read_to_string(surface_meta_path_in(home.path(), 55123)).unwrap(),
        )
        .unwrap();
        assert!(!shown.window_hidden);
        assert_eq!(shown.surface.viewer_pid, Some(8888));
        assert_eq!(shown.mode, "visible");
        assert_eq!(shown.surface.driver, crate::domain::BrowserDriverMode::Gui);
        assert_eq!(shown.surface.lease_key.as_deref(), Some("gemini-test-gui"));

        mark_all_hub_viewers_closed_in(home.path());
        let hidden: RunningCdpMeta = serde_json::from_str(
            &fs::read_to_string(surface_meta_path_in(home.path(), 55123)).unwrap(),
        )
        .unwrap();
        assert!(hidden.window_hidden);
        assert_eq!(hidden.surface.viewer_pid, None);
        assert_eq!(hidden.mode, "hidden");
    }

    #[test]
    fn stale_cached_pid_is_atomically_repaired_when_live_pid_is_synced() {
        let home = tempfile::tempdir().unwrap();
        let profile = home.path().join("profiles/gemini");
        fs::create_dir_all(&profile).unwrap();
        let cached = RunningCdpMeta {
            port: 9222,
            user_data_dir: profile.to_string_lossy().into_owned(),
            profile_dir: "Default".into(),
            mode: "hidden".into(),
            headless: false,
            window_hidden: true,
            xvfb: false,
            pid: 31644,
            surface: crate::browser_surface::BrowserSurfaceMeta {
                account_label: Some("gemini".into()),
                width: 1280,
                height: 900,
                ..Default::default()
            },
        };
        save_running_meta_in(home.path(), &cached);

        // Unrelated profile on the same port must never overwrite the cache.
        let other = RunningCdpMeta {
            user_data_dir: home
                .path()
                .join("profiles/other")
                .to_string_lossy()
                .into_owned(),
            pid: 55555,
            ..cached.clone()
        };
        sync_stale_cached_meta(home.path(), Some(&cached), &other);
        assert_eq!(read_cached_meta_in(home.path(), 9222).unwrap().pid, 31644);

        // Same profile with a new live PID repairs cdp-port-9222.json atomically.
        let live = RunningCdpMeta {
            pid: 44444,
            ..cached.clone()
        };
        sync_stale_cached_meta(home.path(), Some(&cached), &live);
        assert_eq!(read_cached_meta_in(home.path(), 9222).unwrap().pid, 44444);

        // Viewer state update rejects unrelated profiles on the same port.
        update_running_viewer_state_with_pid_in(home.path(), 9222, false, Some(9999), Some(&other));
        let unchanged = read_cached_meta_in(home.path(), 9222).unwrap();
        assert_eq!(unchanged.pid, 44444);
        assert!(unchanged.window_hidden);
        assert_eq!(unchanged.mode, "hidden");

        // Viewer state update for the matching profile persists the live browser PID.
        let restarted = RunningCdpMeta {
            pid: 44999,
            ..cached.clone()
        };
        update_running_viewer_state_with_pid_in(
            home.path(),
            9222,
            false,
            Some(8888),
            Some(&restarted),
        );
        let updated = read_cached_meta_in(home.path(), 9222).unwrap();
        assert_eq!(updated.pid, 44999);
        assert!(!updated.window_hidden);
        assert_eq!(updated.mode, "visible");

        // No stray temp files remain after atomic rename.
        let leftover_tmp = fs::read_dir(home.path())
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"));
        assert!(!leftover_tmp);
    }
}
