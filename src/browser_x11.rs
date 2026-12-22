//! Linux Xvfb lifecycle and X11 display utilities for isolated GUI browser execution.
#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::env;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::thread::sleep;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::damage::{self, ConnectionExt as DamageExt};
use x11rb::protocol::shm::{self, ConnectionExt as ShmExt};
use x11rb::protocol::xfixes::{self, ConnectionExt as XfixesExt};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask,
    ImageFormat, InputFocus, MapState, PropMode, SelectionNotifyEvent, SelectionRequestEvent,
    StackMode, Window, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as XtestExt;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::COPY_DEPTH_FROM_PARENT;

use crate::browser_surface::{
    BrowserDriverMode, BrowserSurfaceBackend, CapturedFrame, MouseButton, SurfaceCapture,
    SurfaceInput, SurfaceKind, SurfaceRegion, SurfaceWindow,
};

#[derive(Debug, Clone)]
pub struct XvfbInstance {
    pub pid: u32,
    pub display: String,
    pub width: u32,
    pub height: u32,
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let full = dir.join(binary);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

pub fn which_xvfb() -> Option<PathBuf> {
    find_in_path("Xvfb")
}

/// True on tiling WMs where VolvoxCode already uses native scratchpad hide/show
/// (keeping native GPU, IME, and clipboard).
pub fn has_tiling_scratchpad_wm() -> bool {
    env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some_and(|v| !v.is_empty())
        || env::var_os("SWAYSOCK").is_some_and(|v| !v.is_empty())
        || env::var_os("I3SOCK").is_some_and(|v| !v.is_empty())
}

pub fn has_host_x11_display() -> bool {
    env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
}

/// Applies isolated `Xvfb` display environment to a Chrome `Command` while preserving
/// user locale, timezone, fonts, proxies, and certificates.
///
/// Strips host compositor, X11 auth, desktop activation tokens, session manager, and
/// IME (`fcitx`/`ibus`/`uim`/`scim`/`nimf`/`kime`) variables so background `Xvfb` Chrome
/// never steals host IME focus or triggers desktop notifications.
pub fn apply_xvfb_chrome_env(cmd: &mut Command, xvfb_display: &str) {
    const STRIP_VARS: &[&str] = &[
        // Host Wayland / X11 / WM session sockets & auth
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "X_PRIVILEGED_WAYLAND_SOCKET",
        "XAUTHORITY",
        "GNOME_SETUP_DISPLAY",
        "HYPRLAND_INSTANCE_SIGNATURE",
        "SWAYSOCK",
        "I3SOCK",
        // Desktop focus/activation tokens & X11 session manager
        "DESKTOP_STARTUP_ID",
        "XDG_ACTIVATION_TOKEN",
        "SESSION_MANAGER",
        // Host IME daemons (CJK & international: fcitx, fcitx5, ibus, scim, uim, nimf, kime)
        "XMODIFIERS",
        "QT_IM_MODULE",
        "QT4_IM_MODULE",
        "CLUTTER_IM_MODULE",
        "SDL_IM_MODULE",
        "GLFW_IM_MODULE",
        "ECORE_IMF_MODULE",
        "DEFAULT_IM_MODULE",
        "IBUS_ADDRESS",
        "IBUS_DAEMON_PID",
    ];
    for var in STRIP_VARS {
        cmd.env_remove(var);
    }
    cmd.env("DISPLAY", xvfb_display)
        .env("XDG_SESSION_TYPE", "x11")
        .env("GTK_IM_MODULE", "gtk-im-context-simple");
    if let Some(auth_path) = xauth_path_for_display(xvfb_display).filter(|p| p.is_file()) {
        cmd.env("XAUTHORITY", auth_path);
    }
}

/// WebGL software renderer (`llvmpipe`) policy for Xvfb-isolated Chrome.
/// Enabled by default; set `VOLVOXCODE_BROWSER_WEBGL=off` to disable.
pub fn should_enable_llvmpipe_webgl() -> bool {
    match env::var("VOLVOXCODE_BROWSER_WEBGL") {
        Ok(val) => {
            let v = val.trim().to_ascii_lowercase();
            !(v == "off" || v == "0" || v == "false" || v == "none")
        }
        Err(_) => true,
    }
}

pub fn warn_xvfb_missing_once() {
    static WARNED: OnceLock<()> = OnceLock::new();
    WARNED.get_or_init(|| {
        eprintln!(
            "Xvfb not found; using window minimize fallback (GNOME may show focus alerts). \
             Install xvfb (Debian/Ubuntu), xorg-x11-server-Xvfb (Fedora), or xorg-server-xvfb (Arch) \
             for isolated hide/show."
        );
    });
}

fn display_lock_path(display_num: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X{display_num}-lock"))
}

fn display_socket_path(display_num: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/.X11-unix/X{display_num}"))
}

pub fn is_display_number_free(display_num: u32) -> bool {
    !display_lock_path(display_num).exists() && !display_socket_path(display_num).exists()
}

pub fn allocate_free_display(start: u32, end: u32) -> Option<u32> {
    (start..=end).find(|&n| is_display_number_free(n))
}

fn parse_display_num(display: &str) -> Option<u32> {
    let rest = display.trim().strip_prefix(':')?;
    let num_part = rest.split('.').next()?;
    num_part.parse::<u32>().ok()
}

pub fn xauth_path_for_display(display: &str) -> Option<PathBuf> {
    let num = parse_display_num(display)?;
    Some(
        crate::browser_host::volvoxcode_home()
            .join("run")
            .join(format!("xauth-{num}")),
    )
}

fn write_xauth_cookie(display_num: u32) -> Option<(PathBuf, [u8; 16])> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let path = crate::browser_host::volvoxcode_home()
        .join("run")
        .join(format!("xauth-{display_num}"));
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut cookie = [0u8; 16];
    let mut urandom = fs::File::open("/dev/urandom").ok()?;
    urandom.read_exact(&mut cookie).ok()?;

    // Xau binary entry with FamilyWild (0xFFFF) so local Unix-socket clients authenticate
    // regardless of hostname changes while blocking other local OS users (0o600 file).
    let num_str = display_num.to_string();
    let proto = b"MIT-MAGIC-COOKIE-1";
    let mut buf = Vec::with_capacity(64);
    buf.extend_from_slice(&0xFFFFu16.to_be_bytes());
    buf.extend_from_slice(&0u16.to_be_bytes()); // empty address for FamilyWild
    buf.extend_from_slice(&(num_str.len() as u16).to_be_bytes());
    buf.extend_from_slice(num_str.as_bytes());
    buf.extend_from_slice(&(proto.len() as u16).to_be_bytes());
    buf.extend_from_slice(proto);
    buf.extend_from_slice(&(cookie.len() as u16).to_be_bytes());
    buf.extend_from_slice(&cookie);

    let _ = fs::remove_file(&path);
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .ok()?;
    use std::io::Write;
    file.write_all(&buf).ok()?;
    Some((path, cookie))
}

fn read_xauth_cookie(path: &Path) -> Option<Vec<u8>> {
    let data = fs::read(path).ok()?;
    let mut pos = 0usize;
    let take_u16 = |p: &mut usize| -> Option<usize> {
        if *p + 2 > data.len() {
            return None;
        }
        let v = u16::from_be_bytes([data[*p], data[*p + 1]]) as usize;
        *p += 2;
        Some(v)
    };
    let _family = take_u16(&mut pos)?;
    let addr_len = take_u16(&mut pos)?;
    pos = pos.checked_add(addr_len)?;
    let num_len = take_u16(&mut pos)?;
    pos = pos.checked_add(num_len)?;
    let name_len = take_u16(&mut pos)?;
    pos = pos.checked_add(name_len)?;
    let cookie_len = take_u16(&mut pos)?;
    if pos + cookie_len > data.len() {
        return None;
    }
    Some(data[pos..pos + cookie_len].to_vec())
}

pub fn connect_xvfb_x11(display: &str) -> Result<(RustConnection, usize), String> {
    if let (Some(num), Some(cookie)) = (
        parse_display_num(display),
        xauth_path_for_display(display)
            .filter(|p| p.is_file())
            .and_then(|p| read_xauth_cookie(&p)),
    ) {
        let sock = display_socket_path(num);
        let unix = std::os::unix::net::UnixStream::connect(&sock)
            .map_err(|e| format!("connect Xvfb socket '{}': {e}", sock.display()))?;
        let (stream, _) = DefaultStream::from_unix_stream(unix)
            .map_err(|e| format!("wrap Xvfb stream '{display}': {e}"))?;
        let conn = RustConnection::connect_to_stream_with_auth_info(
            stream,
            0,
            b"MIT-MAGIC-COOKIE-1".to_vec(),
            cookie,
        )
        .map_err(|e| format!("auth Xvfb '{display}': {e}"))?;
        return Ok((conn, 0));
    }
    x11rb::connect(Some(display)).map_err(|e| format!("connect Xvfb '{display}': {e}"))
}

pub(crate) fn reap_child_in_background(mut child: std::process::Child, name: &str) {
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// Spawns `Xvfb` on an unused display number and waits until its X11 socket accepts connections.
pub fn spawn_xvfb(width: u32, height: u32) -> Result<XvfbInstance, String> {
    let xvfb_bin = which_xvfb().ok_or_else(|| {
        "Xvfb not found in PATH. Install `xvfb` (Debian/Ubuntu), `xorg-x11-server-Xvfb` (Fedora), or `xorg-server-xvfb` (Arch)."
            .to_string()
    })?;

    let w = width.max(320);
    let h = height.max(240);
    let mut last_err = String::from("no free X11 display number in :99..=:299");

    // Retry a few times in case of a race with another process claiming the display number.
    for attempt in 0..8u32 {
        let base = 99 + attempt * 10;
        let Some(display_num) = allocate_free_display(base, 299) else {
            break;
        };
        let display = format!(":{display_num}");
        let screen_spec = format!("{w}x{h}x24");
        let auth_file = write_xauth_cookie(display_num).map(|(p, _)| p);

        let mut cmd = Command::new(&xvfb_bin);
        cmd.arg(&display)
            .args(["-screen", "0", &screen_spec])
            .args(["-nolisten", "tcp", "-noreset"]);
        if let Some(ref auth_path) = auth_file {
            cmd.arg("-auth").arg(auth_path);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Detach into its own process group so Ctrl-C in the terminal does not kill Xvfb prematurely.
        cmd.process_group(0);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                if let Some(ref auth_path) = auth_file {
                    let _ = fs::remove_file(auth_path);
                }
                last_err = format!("spawn {}: {e}", xvfb_bin.display());
                continue;
            }
        };
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(5);
        let sock = display_socket_path(display_num);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                last_err = format!("Xvfb {display} exited early with {status}");
                break;
            }
            if sock.exists() && connect_xvfb_x11(&display).is_ok() {
                ready = true;
                break;
            }
            sleep(Duration::from_millis(30));
        }

        if ready {
            // Reap asynchronously so long-running daemons never accumulate <defunct> Xvfb zombies.
            reap_child_in_background(child, "reap-xvfb");
            return Ok(XvfbInstance {
                pid,
                display,
                width: w,
                height: h,
            });
        }

        let _ = child.kill();
        let _ = child.wait();
        if let Some(ref auth_path) = auth_file {
            let _ = fs::remove_file(auth_path);
        }
    }

    Err(format!("failed to start Xvfb: {last_err}"))
}

pub fn pid_cmdline_contains(pid: u32, needle: &str) -> bool {
    if pid == 0 {
        return false;
    }
    let path = Path::new("/proc").join(pid.to_string()).join("cmdline");
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    if bytes.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    text.contains(needle)
}

pub fn pid_is_alive_with_cmdline(pid: u32, needle: &str) -> bool {
    if pid == 0 {
        return false;
    }
    let alive = unsafe { libc::kill(pid as libc::pid_t, 0) == 0 };
    alive && pid_cmdline_contains(pid, needle)
}

/// Safely terminates a helper process (`Xvfb` or `__browser-viewer`) only if its
/// `/proc/{pid}/cmdline` still matches `expected_needle`.
pub fn terminate_pid_if_cmdline_contains(pid: u32, expected_needle: &str) {
    if !pid_is_alive_with_cmdline(pid, expected_needle) {
        return;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        if !pid_is_alive_with_cmdline(pid, expected_needle) {
            return;
        }
        sleep(Duration::from_millis(30));
    }
    if pid_is_alive_with_cmdline(pid, expected_needle) {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

// ============================================================================
// Reusable X11 Shared Memory, Clipboard, and XvfbDriver (Capture + Input)
// ============================================================================

/// SysV shared-memory framebuffer segment shared with local X11 servers (`MIT-SHM`).
pub struct ShmBuffer {
    pub shmid: libc::c_int,
    ptr: *mut u8,
    len: usize,
    removed: std::sync::atomic::AtomicBool,
}

impl ShmBuffer {
    pub fn create(len: usize) -> Option<Self> {
        if len == 0 {
            return None;
        }
        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                return None;
            }
            let ptr = libc::shmat(shmid, std::ptr::null(), 0);
            if ptr == (-1isize) as *mut libc::c_void {
                libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut());
                return None;
            }
            Some(Self {
                shmid,
                ptr: ptr.cast::<u8>(),
                len,
                removed: std::sync::atomic::AtomicBool::new(false),
            })
        }
    }

    /// Marks the SysV segment for removal once all attached processes (this process, Xvfb, host X11)
    /// detach. Call after all initial `shm_attach` calls succeed to remain POSIX-compliant.
    pub fn mark_remove(&self) {
        if !self.removed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            unsafe {
                libc::shmctl(self.shmid, libc::IPC_RMID, std::ptr::null_mut());
            }
        }
    }

    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.mark_remove();
        unsafe {
            libc::shmdt(self.ptr.cast::<libc::c_void>());
        }
    }
}

pub struct ClipboardAtoms {
    pub clipboard: Atom,
    pub utf8_string: Atom,
    pub string: Atom,
    pub targets: Atom,
    pub prop: Atom,
}

pub fn intern_atom(conn: &RustConnection, name: &[u8]) -> Result<Atom, String> {
    conn.intern_atom(false, name)
        .map_err(|e| format!("intern_atom: {e}"))?
        .reply()
        .map(|r| r.atom)
        .map_err(|e| format!("intern_atom reply: {e}"))
}

pub fn intern_clipboard_atoms(conn: &RustConnection) -> Result<ClipboardAtoms, String> {
    Ok(ClipboardAtoms {
        clipboard: intern_atom(conn, b"CLIPBOARD")?,
        utf8_string: intern_atom(conn, b"UTF8_STRING")?,
        string: Atom::from(AtomEnum::STRING),
        targets: intern_atom(conn, b"TARGETS")?,
        prop: intern_atom(conn, b"VOLVOXCODE_CLIP_PROP")?,
    })
}

pub fn serve_selection_request(
    conn: &RustConnection,
    req: &SelectionRequestEvent,
    atoms: &ClipboardAtoms,
    buf: &[u8],
) {
    let property = if req.property == x11rb::NONE {
        req.target
    } else {
        req.property
    };
    let mut target_prop = x11rb::NONE;
    if req.target == atoms.targets {
        let supported = [atoms.targets, atoms.utf8_string, atoms.string];
        if conn
            .change_property32(
                PropMode::REPLACE,
                req.requestor,
                property,
                AtomEnum::ATOM,
                &supported,
            )
            .is_ok()
        {
            target_prop = property;
        }
    } else if (req.target == atoms.utf8_string || req.target == atoms.string)
        && conn
            .change_property8(PropMode::REPLACE, req.requestor, property, req.target, buf)
            .is_ok()
    {
        target_prop = property;
    }

    let notify = SelectionNotifyEvent {
        response_type: xproto::SELECTION_NOTIFY_EVENT,
        sequence: 0,
        time: req.time,
        requestor: req.requestor,
        selection: req.selection,
        target: req.target,
        property: target_prop,
    };
    let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
    let _ = conn.flush();
}

pub fn read_selection_property(
    conn: &RustConnection,
    win: Window,
    ev: &SelectionNotifyEvent,
) -> Option<Vec<u8>> {
    if ev.property == x11rb::NONE {
        return None;
    }
    let reply = conn
        .get_property(true, win, ev.property, AtomEnum::ANY, 0, 256 * 1024)
        .ok()?
        .reply()
        .ok()?;
    Some(reply.value)
}

/// Reusable OS-level X11 driver for an `Xvfb` display.
///
/// Implements [`SurfaceCapture`] (pixel capture) and [`SurfaceInput`] (`XTEST` mouse/keyboard
/// injection) so both the interactive Browser Hub viewer (`browser_bridge`) and future
/// headless pixel-based automation share a single clean driver.
pub struct XvfbDriver {
    pub display_name: String,
    pub conn: RustConnection,
    pub root: Window,
    pub depth: u8,
    pub width: u16,
    pub height: u16,
    pub damage_id: Option<u32>,
    pub clip_win: Window,
    pub clip_atoms: Option<ClipboardAtoms>,
    pub shm_seg: Option<shm::Seg>,
}

/// One actually open Chrome window discovered inside an `Xvfb` display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenWindowTab {
    pub window: Window,
    pub label: String,
}

impl XvfbDriver {
    pub fn connect(display: &str, shm_buf: Option<&ShmBuffer>) -> Result<Self, String> {
        let (conn, screen_num) = connect_xvfb_x11(display)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let width = screen.width_in_pixels;
        let height = screen.height_in_pixels;

        let _ = conn
            .xtest_get_version(2, 2)
            .map_err(|e| format!("xtest_get_version: {e}"))?
            .reply()
            .map_err(|e| format!("XTEST unavailable on Xvfb '{display}': {e}"))?;

        let damage_id = if conn
            .damage_query_version(1, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
        {
            conn.generate_id().ok().and_then(|id| {
                conn.damage_create(id, root, damage::ReportLevel::NON_EMPTY)
                    .ok()
                    .map(|_| id)
            })
        } else {
            None
        };

        let clip_win = conn
            .generate_id()
            .map_err(|e| format!("generate xvfb clip win: {e}"))?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            clip_win,
            root,
            0,
            0,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            0,
            &CreateWindowAux::new(),
        )
        .map_err(|e| format!("create xvfb clip win: {e}"))?;

        let clip_atoms = intern_clipboard_atoms(&conn).ok();
        if let Some(ref atoms) = clip_atoms {
            if conn
                .xfixes_query_version(5, 0)
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
            {
                let _ = conn.xfixes_select_selection_input(
                    clip_win,
                    atoms.clipboard,
                    xfixes::SelectionEventMask::SET_SELECTION_OWNER,
                );
            }
        }

        let mut shm_seg = None;
        if let Some(buf) = shm_buf {
            if conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
            {
                if let Ok(seg) = conn.generate_id() {
                    if conn
                        .shm_attach(seg, buf.shmid as u32, false)
                        .ok()
                        .and_then(|c| c.check().ok())
                        .is_some()
                    {
                        shm_seg = Some(seg);
                    }
                }
            }
        }
        let _ = conn.flush();

        Ok(Self {
            display_name: display.to_owned(),
            conn,
            root,
            depth,
            width,
            height,
            damage_id,
            clip_win,
            clip_atoms,
            shm_seg,
        })
    }

    /// Resolves an X11 keysym (e.g. `XK_Return = 0xFF0D`) to `(keycode, needs_shift)` on this Xvfb keymap.
    pub fn find_keycode_for_keysym(&self, target_sym: u32) -> Option<(u8, bool)> {
        let setup = self.conn.setup();
        let min_kc = setup.min_keycode;
        let max_kc = setup.max_keycode;
        let count = max_kc.saturating_sub(min_kc).saturating_add(1);
        let reply = self
            .conn
            .get_keyboard_mapping(min_kc, count)
            .ok()?
            .reply()
            .ok()?;
        let per = usize::from(reply.keysyms_per_keycode);
        if per == 0 {
            return None;
        }
        let mut shifted_match = None;
        for i in 0..usize::from(count) {
            let base = i * per;
            let row = reply.keysyms.get(base..base + per)?;
            let kc = min_kc.saturating_add(i as u8);
            if row.first() == Some(&target_sym) {
                return Some((kc, false));
            }
            if shifted_match.is_none() && row.get(1) == Some(&target_sym) {
                shifted_match = Some((kc, true));
            }
        }
        if shifted_match.is_some() {
            return shifted_match;
        }
        for i in 0..usize::from(count) {
            let base = i * per;
            let row = reply.keysyms.get(base..base + per)?;
            if row.contains(&target_sym) {
                return Some((min_kc.saturating_add(i as u8), false));
            }
        }
        None
    }

    /// Captures a rectangle directly into the attached `MIT-SHM` segment (zero-copy viewer path).
    pub fn capture_into_shm(&self, x: i16, y: i16, width: u16, height: u16) -> Result<(), String> {
        let seg = self
            .shm_seg
            .ok_or_else(|| "XvfbDriver has no attached MIT-SHM segment".to_string())?;
        self.conn
            .shm_get_image(
                self.root,
                x,
                y,
                width,
                height,
                !0u32,
                ImageFormat::Z_PIXMAP.into(),
                seg,
                0,
            )
            .map_err(|e| format!("shm_get_image: {e}"))?
            .reply()
            .map_err(|e| format!("shm_get_image reply: {e}"))?;
        Ok(())
    }

    /// Buffered XTEST motion without immediate `XFlush` (for high-frequency viewer event loops).
    pub fn raw_motion(&self, x: i16, y: i16) -> Result<(), String> {
        self.conn
            .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, self.root, x, y, 0)
            .map_err(|e| format!("xtest motion: {e}"))?;
        Ok(())
    }

    /// Buffered XTEST key event without immediate `XFlush`.
    pub fn raw_key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
        let kind = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(kind, keycode, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("xtest key: {e}"))?;
        Ok(())
    }

    pub fn raw_button_event(
        &self,
        detail: u8,
        pressed: bool,
        x: i16,
        y: i16,
    ) -> Result<(), String> {
        if pressed {
            self.raw_motion(x, y)?;
        }
        let kind = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(kind, detail, 0, x11rb::NONE, 0, 0, 0)
            .map_err(|e| format!("xtest button: {e}"))?;
        Ok(())
    }

    pub fn release_all_keys(&self, pressed: &mut HashSet<u8>) {
        for keycode in pressed.drain() {
            let _ = self.raw_key_event(keycode, false);
        }
        let _ = self.conn.flush();
    }

    pub fn release_all_buttons(&self, pressed: &mut HashSet<u8>, x: i16, y: i16) {
        for detail in pressed.drain() {
            let _ = self.raw_button_event(detail, false, x, y);
        }
        let _ = self.conn.flush();
    }

    pub fn flush(&self) -> Result<(), String> {
        self.conn.flush().map_err(|e| format!("x11 flush: {e}"))
    }

    pub fn is_alive(&self) -> bool {
        self.conn
            .get_geometry(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
    }

    /// Queries all mapped top-level Chrome windows inside `Xvfb` (unlimited dynamic count).
    /// Returns `(tabs, topmost_window)` where `tabs` is sorted deterministically by X11 `Window` ID
    /// and `topmost_window` is the actual top of the X11 stacking order (`query_tree().children.last()`).
    pub fn list_open_windows(&self) -> (Vec<OpenWindowTab>, Option<Window>) {
        let Ok(tree) = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .ok_or(())
        else {
            return (Vec::new(), None);
        };

        let mut windows = Vec::new();
        for win in tree.children {
            if win == self.clip_win {
                continue;
            }
            let Ok(attrs) = self
                .conn
                .get_window_attributes(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .ok_or(())
            else {
                continue;
            };
            if attrs.map_state != MapState::VIEWABLE || attrs.override_redirect {
                continue;
            }
            let Ok(geom) = self
                .conn
                .get_geometry(win)
                .ok()
                .and_then(|c| c.reply().ok())
                .ok_or(())
            else {
                continue;
            };
            // Ignore tiny utility/helper windows.
            if geom.width < 200 || geom.height < 150 {
                continue;
            }
            windows.push(win);
        }
        // `query_tree` returns children in bottom-to-top stacking order.
        let topmost = windows.last().copied();
        windows.sort_unstable();

        let tabs = windows
            .into_iter()
            .enumerate()
            .map(|(idx, window)| {
                let label = if idx == 0 {
                    "1: Main".to_string()
                } else {
                    format!("{}: Worker", idx + 1)
                };
                OpenWindowTab { window, label }
            })
            .collect();
        (tabs, topmost)
    }

    /// Raises `win` to the top of the `Xvfb` window stack and focuses it for input.
    pub fn raise_window(&self, win: Window) -> Result<(), String> {
        self.conn
            .configure_window(win, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))
            .map_err(|e| format!("raise window {win}: {e}"))?;
        let _ = self
            .conn
            .set_input_focus(InputFocus::POINTER_ROOT, win, x11rb::CURRENT_TIME);
        self.flush()?;
        let _ = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
        Ok(())
    }

    pub fn detach_shm(&mut self) {
        if let Some(seg) = self.shm_seg.take() {
            let _ = self.conn.shm_detach(seg);
            let _ = self.conn.flush();
        }
    }
}

impl SurfaceCapture for XvfbDriver {
    fn capture_rect(
        &self,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<CapturedFrame, String> {
        let reply = self
            .conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, width, height, !0u32)
            .map_err(|e| format!("get_image: {e}"))?
            .reply()
            .map_err(|e| format!("get_image reply: {e}"))?;
        Ok(CapturedFrame {
            width,
            height,
            bgrx: reply.data,
        })
    }
}

impl SurfaceInput for XvfbDriver {
    fn move_mouse(&self, x: i16, y: i16) -> Result<(), String> {
        self.conn
            .xtest_fake_input(xproto::MOTION_NOTIFY_EVENT, 0, 0, self.root, x, y, 0)
            .map_err(|e| format!("xtest motion: {e}"))?;
        self.flush()
    }

    fn mouse_button(
        &self,
        button: MouseButton,
        pressed: bool,
        x: i16,
        y: i16,
    ) -> Result<(), String> {
        self.raw_button_event(button.to_x11_detail(), pressed, x, y)?;
        self.flush()?;
        // Synchronize on release so Xvfb is guaranteed to have processed ButtonRelease before
        // ephemeral drivers (e.g. `try_os_click`) drop the X11 connection; otherwise the button
        // can remain held down in Xvfb (triggering long-press easter eggs or dropping clicks).
        if !pressed {
            let _ = self
                .conn
                .get_input_focus()
                .ok()
                .and_then(|c| c.reply().ok());
        }
        Ok(())
    }

    fn key_event(&self, keycode: u8, pressed: bool) -> Result<(), String> {
        let kind = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        self.conn
            .xtest_fake_input(kind, keycode, 0, self.root, 0, 0, 0)
            .map_err(|e| format!("xtest key: {e}"))?;
        self.flush()
    }

    fn wheel(&self, x: i16, y: i16, delta_x: f64, delta_y: f64) -> Result<(), String> {
        self.move_mouse(x, y)?;
        let tap_steps = |detail: u8, delta: f64| -> Result<(), String> {
            let steps = (delta.abs() / 100.0).ceil().clamp(1.0, 20.0) as usize;
            for _ in 0..steps {
                self.raw_button_event(detail, true, x, y)?;
                self.raw_button_event(detail, false, x, y)?;
            }
            Ok(())
        };
        if delta_y > 0.0 {
            tap_steps(5, delta_y)?; // Button 5: scroll down
        } else if delta_y < 0.0 {
            tap_steps(4, delta_y)?; // Button 4: scroll up
        }
        if delta_x > 0.0 {
            tap_steps(7, delta_x)?; // Button 7: scroll right
        } else if delta_x < 0.0 {
            tap_steps(6, delta_x)?; // Button 6: scroll left
        }
        self.flush()
    }

    fn press_key(&self, key: &str, modifiers: &[String]) -> Result<(), String> {
        let keysym = x11_keysym(key).ok_or_else(|| format!("unsupported X11 key '{key}'"))?;
        let (keycode, needs_shift) = self
            .find_keycode_for_keysym(keysym)
            .ok_or_else(|| format!("no X11 keycode mapped for key '{key}'"))?;
        let mut mod_codes = Vec::new();
        let mut has_shift = false;
        for m in modifiers {
            let mod_sym = match m.as_str() {
                "Shift" => {
                    has_shift = true;
                    0xFFE1u32 // XK_Shift_L
                }
                "Control" => 0xFFE3u32, // XK_Control_L
                "Alt" => 0xFFE9u32,     // XK_Alt_L
                "Meta" => 0xFFEBu32,    // XK_Super_L
                _ => continue,
            };
            if let Some((code, _)) = self.find_keycode_for_keysym(mod_sym) {
                if !mod_codes.contains(&code) {
                    mod_codes.push(code);
                }
            }
        }
        if needs_shift && !has_shift {
            if let Some((shift_code, _)) = self.find_keycode_for_keysym(0xFFE1u32) {
                if !mod_codes.contains(&shift_code) {
                    mod_codes.push(shift_code);
                }
            }
        }
        for &code in &mod_codes {
            self.raw_key_event(code, true)?;
        }
        if !mod_codes.is_empty() {
            self.flush()?;
            sleep(Duration::from_millis(8));
        }
        self.raw_key_event(keycode, true)?;
        self.flush()?;
        sleep(Duration::from_millis(10));
        self.raw_key_event(keycode, false)?;
        self.flush()?;
        if !mod_codes.is_empty() {
            sleep(Duration::from_millis(8));
            for &code in mod_codes.iter().rev() {
                self.raw_key_event(code, false)?;
            }
            self.flush()?;
        }
        let _ = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok());
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Ok(());
        }
        // Serve the UTF-8 payload briefly via an X11 CLIPBOARD owner window and send Ctrl+V.
        // This handles arbitrary Unicode (including Korean Hangul) inside Xvfb without IME state.
        let display = self.display_name.clone();
        let payload = text.as_bytes().to_vec();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let paste_started = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let paste_started_thread = std::sync::Arc::clone(&paste_started);
        let served_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let served_thread = std::sync::Arc::clone(&served_flag);
        let owner_thread = std::thread::Builder::new()
            .name("xvfb-clip-paste".into())
            .spawn(move || {
                let Ok((conn, screen_num)) = connect_xvfb_x11(&display) else {
                    let _ = ready_tx.send(Err("connect Xvfb for clipboard paste".into()));
                    return;
                };
                let root = conn.setup().roots[screen_num].root;
                let Ok(win) = conn.generate_id() else {
                    let _ = ready_tx.send(Err("generate clipboard window id".into()));
                    return;
                };
                let Ok(atoms) = intern_clipboard_atoms(&conn) else {
                    let _ = ready_tx.send(Err("intern clipboard atoms".into()));
                    return;
                };
                if conn
                    .create_window(
                        COPY_DEPTH_FROM_PARENT,
                        win,
                        root,
                        0,
                        0,
                        1,
                        1,
                        0,
                        WindowClass::INPUT_ONLY,
                        0,
                        &CreateWindowAux::new(),
                    )
                    .is_err()
                    || conn
                        .set_selection_owner(win, atoms.clipboard, x11rb::CURRENT_TIME)
                        .is_err()
                    || conn.flush().is_err()
                    || conn
                        .get_selection_owner(atoms.clipboard)
                        .ok()
                        .and_then(|c| c.reply().ok())
                        .is_none_or(|r| r.owner != win)
                {
                    let _ = ready_tx.send(Err("claim Xvfb CLIPBOARD selection".into()));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut served_after_paste = false;
                let mut served_after_paste_at: Option<Instant> = None;
                let mut paste_done_at: Option<Instant> = None;
                let mut lost_selection = false;
                while Instant::now() < deadline {
                    while let Ok(Some(ev)) = conn.poll_for_event() {
                        match ev {
                            x11rb::protocol::Event::SelectionRequest(req) => {
                                serve_selection_request(&conn, &req, &atoms, &payload);
                                if (req.target == atoms.utf8_string || req.target == atoms.string)
                                    && paste_started_thread
                                        .load(std::sync::atomic::Ordering::SeqCst)
                                {
                                    served_after_paste = true;
                                    served_after_paste_at.get_or_insert_with(Instant::now);
                                    served_thread.store(true, std::sync::atomic::Ordering::SeqCst);
                                }
                            }
                            x11rb::protocol::Event::SelectionClear(_) => {
                                lost_selection = true;
                            }
                            _ => {}
                        }
                    }
                    if lost_selection {
                        break;
                    }
                    if paste_done_at.is_none() && done_rx.try_recv().is_ok() {
                        paste_done_at = Some(Instant::now());
                    }
                    if let Some(done_at) = paste_done_at {
                        // Keep serving briefly after the first post-Ctrl+V request so that if
                        // Browser Hub's XFixes listener requests CLIPBOARD first, Chrome's own
                        // SelectionRequest still gets answered cleanly.
                        if served_after_paste
                            && served_after_paste_at
                                .is_some_and(|t| t.elapsed() >= Duration::from_millis(120))
                        {
                            break;
                        }
                        if !served_after_paste && done_at.elapsed() >= Duration::from_millis(1000) {
                            break;
                        }
                    }
                    sleep(Duration::from_millis(10));
                }
            })
            .map_err(|e| format!("spawn clipboard helper: {e}"))?;
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "clipboard helper timed out".to_string())??;
        paste_started.store(true, std::sync::atomic::Ordering::SeqCst);
        let paste_res = self.press_key("v", &["Control".to_string()]);
        let _ = done_tx.send(());
        let _ = owner_thread.join();
        paste_res?;
        if !served_flag.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("browser did not request clipboard payload during X11 text input (click/focus an editable input field first)".into());
        }
        Ok(())
    }
}

fn x11_keysym(key: &str) -> Option<u32> {
    match key {
        "Enter" => Some(0xFF0D),
        "Tab" => Some(0xFF09),
        "Escape" => Some(0xFF1B),
        "Backspace" => Some(0xFF08),
        "Delete" => Some(0xFFFF),
        "Home" => Some(0xFF50),
        "End" => Some(0xFF57),
        "PageUp" => Some(0xFF55),
        "PageDown" => Some(0xFF56),
        "ArrowLeft" => Some(0xFF51),
        "ArrowUp" => Some(0xFF52),
        "ArrowRight" => Some(0xFF53),
        "ArrowDown" => Some(0xFF54),
        "Space" | " " => Some(0x0020),
        s if s.chars().count() == 1 => {
            let ch = s.chars().next()?;
            if ch.is_ascii() {
                Some(u32::from(ch))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Shared Linux `BrowserSurfaceBackend` backed by an isolated `Xvfb` display.
pub struct XvfbSurfaceBackend {
    driver: std::sync::Mutex<XvfbDriver>,
    mode: BrowserDriverMode,
}

impl XvfbSurfaceBackend {
    pub fn new(driver: XvfbDriver, mode: BrowserDriverMode) -> Self {
        Self {
            driver: std::sync::Mutex::new(driver),
            mode,
        }
    }
}

impl BrowserSurfaceBackend for XvfbSurfaceBackend {
    fn kind(&self) -> SurfaceKind {
        SurfaceKind::LinuxXvfbBridge
    }

    fn driver_mode(&self) -> BrowserDriverMode {
        self.mode
    }

    fn windows(&self) -> Result<Vec<SurfaceWindow>, String> {
        let driver = self.driver.lock().map_err(|_| "XvfbDriver lock poisoned")?;
        let (tabs, _) = driver.list_open_windows();
        Ok(tabs
            .into_iter()
            .map(|t| SurfaceWindow {
                id: t.window.to_string(),
                title: t.label,
                x: 0,
                y: 0,
                width: u32::from(driver.width),
                height: u32::from(driver.height),
            })
            .collect())
    }

    fn focus_window(&self, window_id: &str) -> Result<(), String> {
        let win: Window = window_id
            .parse()
            .map_err(|_| format!("invalid X11 window id '{window_id}'"))?;
        let driver = self.driver.lock().map_err(|_| "XvfbDriver lock poisoned")?;
        driver.raise_window(win)
    }

    fn viewport_size(&self) -> Result<(u32, u32), String> {
        let driver = self.driver.lock().map_err(|_| "XvfbDriver lock poisoned")?;
        Ok((u32::from(driver.width), u32::from(driver.height)))
    }

    fn capture(&self, region: Option<SurfaceRegion>) -> Result<CapturedFrame, String> {
        let driver = self.driver.lock().map_err(|_| "XvfbDriver lock poisoned")?;
        match region {
            None => driver.capture_rect(0, 0, driver.width, driver.height),
            Some(reg) => {
                if reg.width == 0
                    || reg.height == 0
                    || reg.x.saturating_add(reg.width) > u32::from(driver.width)
                    || reg.y.saturating_add(reg.height) > u32::from(driver.height)
                {
                    return Err("capture region must lie inside the current viewport".into());
                }
                driver.capture_rect(
                    reg.x as i16,
                    reg.y as i16,
                    reg.width as u16,
                    reg.height as u16,
                )
            }
        }
    }

    fn with_input(
        &self,
        f: &mut dyn FnMut(&dyn SurfaceInput) -> Result<(), String>,
    ) -> Result<(), String> {
        let driver = self.driver.lock().map_err(|_| "XvfbDriver lock poisoned")?;
        f(&*driver)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocate_free_display_returns_unused_number() {
        let num = allocate_free_display(200, 299).expect("should find free display in 200..=299");
        assert!((200..=299).contains(&num));
        assert!(is_display_number_free(num));
    }

    #[test]
    fn pid_zero_is_never_alive() {
        assert!(!pid_is_alive_with_cmdline(0, "Xvfb"));
        assert!(!pid_cmdline_contains(0, "Xvfb"));
    }

    #[test]
    fn xvfb_driver_captures_pixels_and_injects_input_when_xvfb_installed() {
        if which_xvfb().is_none() {
            return;
        }
        let xvfb = spawn_xvfb(320, 240).expect("spawn Xvfb");
        let driver = XvfbDriver::connect(&xvfb.display, None).expect("connect XvfbDriver");
        assert!(driver.is_alive());
        driver.move_mouse(100, 80).expect("move_mouse");
        driver.click(MouseButton::Left, 100, 80).expect("click");
        let frame = driver.capture_rect(0, 0, 64, 48).expect("capture_rect");
        assert_eq!((frame.width, frame.height), (64, 48));
        assert_eq!(frame.bgrx.len(), 64 * 48 * 4);
        drop(driver);
        terminate_pid_if_cmdline_contains(xvfb.pid, "Xvfb");
        assert!(!pid_is_alive_with_cmdline(xvfb.pid, "Xvfb"));
    }
}
