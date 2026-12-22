//! Unified Linux Browser Hub viewer (`Xvfb` <-> host X11/XWayland window).
//!
//! Renders a single desktop window with a clean 2-tier tab header:
//! - **Row 1 (Accounts)**: switch between active provider accounts + `/browser` (`Click` or `Ctrl+1..9`)
//! - **Row 2 (Workers)**: dynamically lists every open Chrome window in the active `Xvfb` (`Click` or `Alt+1..9` raises that window via `XRaiseWindow`)
//! - **Viewport**: 1:1 zero-copy `XDamage` + `MIT-SHM` frame blitting (4.4 MiB fixed `1280×900` framebuffer) + `XTEST` input + `XFixes` clipboard
//! - **Safe close**: clicking the window `X` button only hides the Hub; all Chrome processes keep running.
#![cfg(target_os = "linux")]

use std::collections::HashSet;
use std::env;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::damage::ConnectionExt as DamageExt;
use x11rb::protocol::shm::{self, ConnectionExt as ShmExt};
use x11rb::protocol::xfixes::{self, ConnectionExt as XfixesExt};
use x11rb::protocol::xproto::{
    self, Atom, AtomEnum, ChangeGCAux, ChangeWindowAttributesAux, ClientMessageEvent,
    ConfigureWindowAux, ConnectionExt, CreateGCAux, CreateWindowAux, EventMask, ImageFormat,
    PropMode, Rectangle, StackMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::COPY_DEPTH_FROM_PARENT;

use crate::browser_surface::{
    clear_hub_viewer_pid_if_matches_in, format_hub_account_tab,
    format_hub_title_for_entry as format_shared_hub_title, hub_account_tab_colors,
    hub_header_hit_test as header_hit_test, hub_tab_width as tab_width, list_hub_entries_in,
    take_hub_focus_request_in, write_hub_viewer_pid_in, BrowserDriverMode, BrowserHubEntry,
    HubHeaderClick as HeaderClick, SurfaceCapture, HUB_ACCOUNT_BAR_HEIGHT as ACCOUNT_BAR_HEIGHT,
    HUB_COLOR_ACCOUNT_BG as COLOR_ACCOUNT_BG, HUB_COLOR_BORDER as COLOR_BORDER,
    HUB_COLOR_TEXT_ACTIVE as COLOR_TEXT_ACTIVE, HUB_COLOR_TEXT_INACTIVE as COLOR_TEXT_INACTIVE,
    HUB_COLOR_WORKER_ACCENT as COLOR_WORKER_ACCENT, HUB_COLOR_WORKER_ACTIVE as COLOR_WORKER_ACTIVE,
    HUB_COLOR_WORKER_BG as COLOR_WORKER_BG, HUB_COLOR_WORKER_INACTIVE as COLOR_WORKER_INACTIVE,
    HUB_HEADER_HEIGHT as HEADER_HEIGHT, HUB_WORKER_BAR_HEIGHT as WORKER_BAR_HEIGHT,
};
use crate::browser_x11::{
    intern_atom, intern_clipboard_atoms, read_selection_property, serve_selection_request,
    OpenWindowTab, ShmBuffer, XvfbDriver,
};

pub use crate::browser_surface::VIEWER_SUBCOMMAND;

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub struct ViewerConfig {
    pub seed_entry: BrowserHubEntry,
    pub discover_hub: bool,
}

fn format_hub_title(entry: &BrowserHubEntry, worker_idx: usize, worker_total: usize) -> String {
    format_shared_hub_title(entry, worker_idx, worker_total)
}

/// Spawns the singleton `vxc __browser-viewer` Hub focused on `entry`.
pub fn spawn_viewer(entry: &BrowserHubEntry) -> Result<u32, String> {
    let exe = env::current_exe().map_err(|e| format!("resolve current_exe: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(VIEWER_SUBCOMMAND)
        .args(["--xvfb-display", &entry.xvfb_display])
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

    let child = cmd
        .spawn()
        .map_err(|e| format!("spawn {VIEWER_SUBCOMMAND}: {e}"))?;
    let pid = child.id();
    crate::browser_x11::reap_child_in_background(child, "reap-viewer");
    Ok(pid)
}

pub fn run_viewer_cli(args: &[String]) -> Result<(), String> {
    let mut xvfb_display = String::new();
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
            "--xvfb-display" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    xvfb_display = v.clone();
                }
            }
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
            other => {
                return Err(format!("unknown {VIEWER_SUBCOMMAND} argument: {other}"));
            }
        }
        i += 1;
    }

    if xvfb_display.is_empty() {
        return Err(format!("{VIEWER_SUBCOMMAND}: missing --xvfb-display"));
    }
    if label.is_empty() {
        label = if port != 0 {
            format!("port-{port}")
        } else {
            xvfb_display.clone()
        };
    }

    let cfg = ViewerConfig {
        seed_entry: BrowserHubEntry {
            port,
            pid,
            label,
            xvfb_display,
            width: width.max(320),
            height: height.max(240),
            driver,
            lease_key,
        },
        discover_hub,
    };

    let home = crate::browser_host::volvoxcode_home();
    let my_pid = std::process::id();
    if cfg.discover_hub {
        write_hub_viewer_pid_in(&home, my_pid);
    }
    let res = run_viewer(&cfg);
    if cfg.discover_hub {
        clear_hub_viewer_pid_if_matches_in(&home, my_pid);
        crate::browser_host::mark_all_xvfb_viewers_closed();
    } else if cfg.seed_entry.port != 0 {
        crate::browser_host::mark_viewer_closed(cfg.seed_entry.port);
    }
    res
}

// ============================================================================
// Host Window Helpers & 2-Tier Header Renderer
// ============================================================================

fn set_fixed_size_hints(
    conn: &RustConnection,
    win: Window,
    width: u16,
    height: u16,
) -> Result<(), String> {
    let mut hints = [0u32; 18];
    hints[0] = (1 << 4) | (1 << 5); // PMinSize | PMaxSize
    hints[5] = u32::from(width);
    hints[6] = u32::from(height);
    hints[7] = u32::from(width);
    hints[8] = u32::from(height);
    conn.change_property32(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NORMAL_HINTS,
        AtomEnum::WM_SIZE_HINTS,
        &hints,
    )
    .map_err(|e| format!("set WM_NORMAL_HINTS: {e}"))?;
    Ok(())
}

fn set_window_title(
    conn: &RustConnection,
    win: Window,
    net_wm_name: Atom,
    utf8_string: Atom,
    title: &str,
) {
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        AtomEnum::WM_NAME,
        AtomEnum::STRING,
        title.as_bytes(),
    );
    let _ = conn.change_property8(
        PropMode::REPLACE,
        win,
        net_wm_name,
        utf8_string,
        title.as_bytes(),
    );
}

/// Sanitizes a label to printable ASCII for core X11 `image_text8` + `"fixed"` font.
fn ascii_tab_text(raw: &str, fallback_port: u16) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    if cleaned.chars().all(|c| c == '?' || c == ' ') {
        format!("port-{fallback_port}")
    } else {
        cleaned
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_header(
    conn: &RustConnection,
    win: Window,
    gc: u32,
    view_width: u16,
    entries: &[BrowserHubEntry],
    active_account: usize,
    open_windows: &[OpenWindowTab],
    active_worker_idx: usize,
    has_font: bool,
) {
    // --- Row 1: Account Tabs ---
    let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_ACCOUNT_BG));
    let _ = conn.poly_fill_rectangle(
        win,
        gc,
        &[Rectangle {
            x: 0,
            y: 0,
            width: view_width,
            height: ACCOUNT_BAR_HEIGHT,
        }],
    );

    let acc_w = tab_width(view_width, entries.len(), 110, 190);
    for (idx, entry) in entries.iter().enumerate() {
        let x = (idx as u16 * acc_w) as i16;
        let active = idx == active_account;
        let is_gui = entry.driver == BrowserDriverMode::Gui;
        let (fill, accent) = hub_account_tab_colors(entry.driver, active);
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(fill));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x,
                y: 0,
                width: acc_w.saturating_sub(1),
                height: ACCOUNT_BAR_HEIGHT.saturating_sub(1),
            }],
        );
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_BORDER));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: x + acc_w.saturating_sub(1) as i16,
                y: 0,
                width: 1,
                height: ACCOUNT_BAR_HEIGHT,
            }],
        );
        if active || is_gui {
            let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(accent));
            let _ = conn.poly_fill_rectangle(
                win,
                gc,
                &[Rectangle {
                    x,
                    y: 0,
                    width: acc_w.saturating_sub(1),
                    height: if active { 3 } else { 2 },
                }],
            );
        }
        if has_font {
            let fg = if active || is_gui {
                COLOR_TEXT_ACTIVE
            } else {
                COLOR_TEXT_INACTIVE
            };
            let label = format_hub_account_tab(
                idx,
                &ascii_tab_text(&entry.label, entry.port),
                entry.driver,
            );
            let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(fg).background(fill));
            let _ = conn.image_text8(
                win,
                gc,
                x + 10,
                (ACCOUNT_BAR_HEIGHT as i16 / 2) + 4,
                label.as_bytes(),
            );
        }
    }

    let acc_end = (entries.len() as u16).saturating_mul(acc_w);
    let home = crate::browser_host::volvoxcode_home();
    let active_owner = entries
        .get(active_account)
        .and_then(|e| e.lease_key.as_deref())
        .map(|k| crate::browser_surface::read_control_lease_in(&home, k).owner)
        .unwrap_or(crate::browser_surface::ControlOwner::Agent);
    let lease_rect = crate::browser_surface::hub_lease_chip_rect(view_width);
    if let Some((lx, ly, lw, lh)) = lease_rect {
        let (chip_bg, chip_accent, chip_fg) =
            crate::browser_surface::hub_lease_badge_colors(active_owner);
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(chip_bg));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: lx as i16,
                y: ly as i16,
                width: lw,
                height: lh,
            }],
        );
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(chip_accent));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: lx as i16,
                y: ly as i16,
                width: lw,
                height: 2,
            }],
        );
        if has_font {
            let badge = crate::browser_surface::hub_lease_badge_text(active_owner);
            let _ = conn.change_gc(
                gc,
                &ChangeGCAux::new().foreground(chip_fg).background(chip_bg),
            );
            let _ = conn.image_text8(
                win,
                gc,
                (lx + 6) as i16,
                (ly + lh / 2 + 4) as i16,
                badge.as_bytes(),
            );
        }
    }
    if has_font {
        let right_edge = lease_rect
            .map(|(lx, _, _, _)| lx.saturating_sub(10))
            .unwrap_or_else(|| view_width.saturating_sub(12));
        let candidates: &[&str] = if entries.len() > 1 {
            &["Ctrl+1..9 | X", "X hides"]
        } else {
            &["X hides"]
        };
        let chosen = candidates.iter().copied().find(|hint| {
            let hint_w = (hint.len() as u16).saturating_mul(7);
            right_edge > acc_end.saturating_add(hint_w).saturating_add(24)
        });
        if let Some(hint) = chosen {
            let _ = conn.change_gc(
                gc,
                &ChangeGCAux::new()
                    .foreground(COLOR_TEXT_INACTIVE)
                    .background(COLOR_ACCOUNT_BG),
            );
            let hx = right_edge.saturating_sub((hint.len() as u16).saturating_mul(7)) as i16;
            let _ = conn.image_text8(
                win,
                gc,
                hx,
                (ACCOUNT_BAR_HEIGHT as i16 / 2) + 4,
                hint.as_bytes(),
            );
        }
    }

    let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_BORDER));
    let _ = conn.poly_fill_rectangle(
        win,
        gc,
        &[Rectangle {
            x: 0,
            y: ACCOUNT_BAR_HEIGHT.saturating_sub(1) as i16,
            width: view_width,
            height: 1,
        }],
    );

    // --- Row 2: Open Chrome Windows (dynamic, unlimited) ---
    let y0 = ACCOUNT_BAR_HEIGHT as i16;
    let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_WORKER_BG));
    let _ = conn.poly_fill_rectangle(
        win,
        gc,
        &[Rectangle {
            x: 0,
            y: y0,
            width: view_width,
            height: WORKER_BAR_HEIGHT,
        }],
    );

    let fallback = [OpenWindowTab {
        window: 0,
        label: "1: Main".to_string(),
    }];
    let tabs: &[OpenWindowTab] = if open_windows.is_empty() {
        &fallback
    } else {
        open_windows
    };
    let wk_w = tab_width(view_width, tabs.len(), 84, 160);
    for (idx, tab) in tabs.iter().enumerate() {
        let x = (idx as u16 * wk_w) as i16;
        let active = idx == active_worker_idx;
        let fill = if active {
            COLOR_WORKER_ACTIVE
        } else {
            COLOR_WORKER_INACTIVE
        };
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(fill));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x,
                y: y0,
                width: wk_w.saturating_sub(1),
                height: WORKER_BAR_HEIGHT.saturating_sub(1),
            }],
        );
        let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_BORDER));
        let _ = conn.poly_fill_rectangle(
            win,
            gc,
            &[Rectangle {
                x: x + wk_w.saturating_sub(1) as i16,
                y: y0,
                width: 1,
                height: WORKER_BAR_HEIGHT,
            }],
        );
        if active {
            let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_WORKER_ACCENT));
            let _ = conn.poly_fill_rectangle(
                win,
                gc,
                &[Rectangle {
                    x,
                    y: y0 + WORKER_BAR_HEIGHT.saturating_sub(3) as i16,
                    width: wk_w.saturating_sub(1),
                    height: 3,
                }],
            );
        }
        if has_font {
            let fg = if active {
                COLOR_TEXT_ACTIVE
            } else {
                COLOR_TEXT_INACTIVE
            };
            let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(fg).background(fill));
            let _ = conn.image_text8(
                win,
                gc,
                x + 10,
                y0 + (WORKER_BAR_HEIGHT as i16 / 2) + 4,
                tab.label.as_bytes(),
            );
        }
    }

    let wk_end = (tabs.len() as u16).saturating_mul(wk_w);
    if has_font && view_width > wk_end.saturating_add(160) && tabs.len() > 1 {
        let hint = format!("Alt+1..{} windows", tabs.len().min(9));
        let _ = conn.change_gc(
            gc,
            &ChangeGCAux::new()
                .foreground(COLOR_TEXT_INACTIVE)
                .background(COLOR_WORKER_BG),
        );
        let hx = view_width.saturating_sub((hint.len() as u16) * 7 + 12) as i16;
        let _ = conn.image_text8(
            win,
            gc,
            hx,
            y0 + (WORKER_BAR_HEIGHT as i16 / 2) + 4,
            hint.as_bytes(),
        );
    }

    let _ = conn.change_gc(gc, &ChangeGCAux::new().foreground(COLOR_BORDER));
    let _ = conn.poly_fill_rectangle(
        win,
        gc,
        &[Rectangle {
            x: 0,
            y: y0 + WORKER_BAR_HEIGHT.saturating_sub(1) as i16,
            width: view_width,
            height: 1,
        }],
    );
}

// ============================================================================
// Main Unified Hub Event Loop
// ============================================================================

fn build_entry_list(seed: &BrowserHubEntry, discover: bool) -> Vec<BrowserHubEntry> {
    if !discover {
        return vec![seed.clone()];
    }
    let mut entries = list_hub_entries_in(&crate::browser_host::volvoxcode_home());
    // Only re-insert `seed` when it is an unmanaged standalone display (port 0, pid 0);
    // for managed CDP/GUI entries, `list_hub_entries_in` is authoritative so exited
    // sessions do not linger as ghost tabs.
    if seed.port == 0
        && seed.pid == 0
        && !entries.iter().any(|e| e.xvfb_display == seed.xvfb_display)
    {
        entries.insert(0, seed.clone());
    }
    entries
}

fn find_host_keycode(conn: &x11rb::rust_connection::RustConnection, target_sym: u32) -> Option<u8> {
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let reply = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()?
        .reply()
        .ok()?;
    let per = usize::from(reply.keysyms_per_keycode);
    if per == 0 {
        return None;
    }
    for i in 0..usize::from(count) {
        let base = i * per;
        let row = reply.keysyms.get(base..base + per)?;
        if row.contains(&target_sym) {
            return Some(min_kc.saturating_add(i as u8));
        }
    }
    None
}

pub fn run_viewer(cfg: &ViewerConfig) -> Result<(), String> {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        libc::signal(
            libc::SIGTERM,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
        libc::signal(
            libc::SIGINT,
            handle_stop_signal as *const () as libc::sighandler_t,
        );
    }

    let mut entries = build_entry_list(&cfg.seed_entry, cfg.discover_hub);
    if entries.is_empty() {
        entries.push(cfg.seed_entry.clone());
    }
    let mut active_account = entries
        .iter()
        .position(|e| {
            (cfg.seed_entry.port != 0 && e.port == cfg.seed_entry.port)
                || (cfg.seed_entry.pid != 0 && e.pid == cfg.seed_entry.pid)
                || e.xvfb_display == cfg.seed_entry.xvfb_display
        })
        .unwrap_or(0);

    let view_w = entries[active_account].width.min(u16::MAX as u32) as u16;
    let view_h = entries[active_account].height.min(u16::MAX as u32) as u16;
    let host_win_h = view_h.saturating_add(HEADER_HEIGHT);

    let shm_buf = ShmBuffer::create(usize::from(view_w) * usize::from(view_h) * 4);
    let mut source = XvfbDriver::connect(&entries[active_account].xvfb_display, shm_buf.as_ref())?;
    let (mut open_windows, topmost) = source.list_open_windows();
    let mut active_window_id: Option<Window> =
        topmost.or_else(|| open_windows.first().map(|t| t.window));
    let mut active_worker_idx: usize = active_window_id
        .and_then(|wid| open_windows.iter().position(|t| t.window == wid))
        .unwrap_or(0);

    let (host_conn, host_screen_num) =
        x11rb::connect(None).map_err(|e| format!("connect host DISPLAY: {e}"))?;
    let host_screen = &host_conn.setup().roots[host_screen_num];
    let host_root = host_screen.root;
    let host_depth = host_screen.root_depth;
    let hand_back_keycode = find_host_keycode(&host_conn, u32::from(b'h'))
        .or_else(|| find_host_keycode(&host_conn, u32::from(b'H')))
        .unwrap_or(43);

    let host_win = host_conn
        .generate_id()
        .map_err(|e| format!("generate host window id: {e}"))?;
    let host_event_mask = EventMask::EXPOSURE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::POINTER_MOTION
        | EventMask::FOCUS_CHANGE
        | EventMask::STRUCTURE_NOTIFY;
    host_conn
        .create_window(
            COPY_DEPTH_FROM_PARENT,
            host_win,
            host_root,
            0,
            0,
            view_w,
            host_win_h,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .background_pixel(host_screen.black_pixel)
                .event_mask(host_event_mask),
        )
        .map_err(|e| format!("create host viewer window: {e}"))?;

    let host_gc = host_conn
        .generate_id()
        .map_err(|e| format!("generate host gc: {e}"))?;
    let mut tab_font_loaded = false;
    if let Ok(fid) = host_conn.generate_id() {
        if host_conn
            .open_font(fid, b"fixed")
            .ok()
            .and_then(|c| c.check().ok())
            .is_some()
        {
            tab_font_loaded = true;
            host_conn
                .create_gc(host_gc, host_win, &CreateGCAux::new().font(fid))
                .map_err(|e| format!("create host gc: {e}"))?;
        }
    }
    if !tab_font_loaded {
        host_conn
            .create_gc(host_gc, host_win, &CreateGCAux::new())
            .map_err(|e| format!("create host gc: {e}"))?;
    }

    let wm_protocols = intern_atom(&host_conn, b"WM_PROTOCOLS")?;
    let wm_delete_window = intern_atom(&host_conn, b"WM_DELETE_WINDOW")?;
    let net_wm_name = intern_atom(&host_conn, b"_NET_WM_NAME")?;
    let net_active_window = intern_atom(&host_conn, b"_NET_ACTIVE_WINDOW").ok();
    let utf8_string = intern_atom(&host_conn, b"UTF8_STRING")?;
    let host_clip_atoms = intern_clipboard_atoms(&host_conn).ok();
    if let Some(ref ha) = host_clip_atoms {
        if host_conn
            .xfixes_query_version(5, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some()
        {
            let _ = host_conn.xfixes_select_selection_input(
                host_win,
                ha.clipboard,
                xfixes::SelectionEventMask::SET_SELECTION_OWNER,
            );
        }
    }

    let _ = host_conn.change_property32(
        PropMode::REPLACE,
        host_win,
        wm_protocols,
        AtomEnum::ATOM,
        &[wm_delete_window],
    );
    let title = format_hub_title(
        &entries[active_account],
        active_worker_idx,
        open_windows.len(),
    );
    set_window_title(&host_conn, host_win, net_wm_name, utf8_string, &title);
    if let Ok(net_wm_icon) = intern_atom(&host_conn, b"_NET_WM_ICON") {
        let icon_words = crate::browser_surface::hub_net_wm_icon_data();
        if !icon_words.is_empty() {
            let _ = host_conn.change_property32(
                PropMode::REPLACE,
                host_win,
                net_wm_icon,
                AtomEnum::CARDINAL,
                &icon_words,
            );
        }
    }
    let _ = set_fixed_size_hints(&host_conn, host_win, view_w, host_win_h);

    let mut host_shm_seg: Option<shm::Seg> = None;
    if let Some(ref buf) = shm_buf {
        if source.shm_seg.is_some()
            && host_depth == source.depth
            && host_conn
                .shm_query_version()
                .ok()
                .and_then(|c| c.reply().ok())
                .is_some()
        {
            if let Ok(seg) = host_conn.generate_id() {
                if host_conn
                    .shm_attach(seg, buf.shmid as u32, true)
                    .ok()
                    .and_then(|c| c.check().ok())
                    .is_some()
                {
                    host_shm_seg = Some(seg);
                }
            }
        }
        // Mark SHM segment for deferred removal only AFTER both Xvfb and host X11 have attached.
        buf.mark_remove();
    }

    host_conn
        .map_window(host_win)
        .map_err(|e| format!("map host viewer window: {e}"))?;
    let _ = host_conn.change_window_attributes(
        host_win,
        &ChangeWindowAttributesAux::new().event_mask(host_event_mask),
    );
    let _ = host_conn.flush();

    let mut pressed_keys: HashSet<u8> = HashSet::new();
    let mut pressed_buttons: HashSet<u8> = HashSet::new();
    let mut last_cursor: (i16, i16) = (0, 0);
    let mut clipboard_buf: Vec<u8> = Vec::new();
    let mut frame_dirty = true;
    let mut header_dirty = true;
    let mut last_blit = Instant::now() - Duration::from_secs(1);
    let frame_interval = Duration::from_millis(16);
    let mut last_activity = Instant::now();
    let mut last_xvfb_ping = Instant::now();
    let mut last_hub_poll = Instant::now();
    let mut last_entry_refresh = Instant::now();
    let mut last_window_refresh = Instant::now();
    let mut last_lease_owner: Option<crate::browser_surface::ControlOwner> = None;
    let home = crate::browser_host::volvoxcode_home();

    'event_loop: while !STOP_REQUESTED.load(Ordering::SeqCst) {
        let mut had_event = false;
        let mut switch_account_to: Option<usize> = None;
        let mut switch_worker_to: Option<usize> = None;

        // 1. Drain host window events (1:1 coordinates below HEADER_HEIGHT).
        loop {
            match host_conn.poll_for_event() {
                Ok(Some(ev)) => {
                    had_event = true;
                    last_activity = Instant::now();
                    match ev {
                        Event::ClientMessage(ClientMessageEvent { data, .. }) => {
                            if data.as_data32()[0] == wm_delete_window {
                                break 'event_loop;
                            }
                        }
                        Event::DestroyNotify(e) if e.window == host_win => {
                            break 'event_loop;
                        }
                        Event::Expose(_) => {
                            frame_dirty = true;
                            header_dirty = true;
                        }
                        Event::MotionNotify(e) => {
                            if e.event_y < HEADER_HEIGHT as i16 {
                                continue;
                            }
                            let x = e.event_x.clamp(0, view_w.saturating_sub(1) as i16);
                            let y = (e.event_y - HEADER_HEIGHT as i16)
                                .clamp(0, view_h.saturating_sub(1) as i16);
                            last_cursor = (x, y);
                            let _ = source.raw_motion(x, y);
                        }
                        Event::ButtonPress(e) => {
                            if e.event_y < HEADER_HEIGHT as i16 {
                                if e.detail == 1 {
                                    match header_hit_test(
                                        e.event_x,
                                        e.event_y,
                                        view_w,
                                        entries.len(),
                                        open_windows.len().max(1),
                                    ) {
                                        HeaderClick::Account(idx) if idx != active_account => {
                                            switch_account_to = Some(idx);
                                        }
                                        HeaderClick::Worker(idx) => {
                                            switch_worker_to = Some(idx);
                                        }
                                        HeaderClick::LeaseToggle => {
                                            if let Some(ref key) = entries[active_account].lease_key
                                            {
                                                let cur =
                                                    crate::browser_surface::read_control_lease_in(
                                                        &home, key,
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
                                                    .then_some(
                                                        "user claimed control in Browser Hub",
                                                    );
                                                crate::browser_surface::write_control_lease_in(
                                                    &home, key, next, reason,
                                                );
                                                header_dirty = true;
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                                continue;
                            }
                            if let Some(ref key) = entries[active_account].lease_key {
                                crate::browser_surface::write_control_lease_in(
                                    &home,
                                    key,
                                    crate::browser_surface::ControlOwner::Human,
                                    Some("user interacting in Browser Hub"),
                                );
                                header_dirty = true;
                            }
                            let x = e.event_x.clamp(0, view_w.saturating_sub(1) as i16);
                            let y = (e.event_y - HEADER_HEIGHT as i16)
                                .clamp(0, view_h.saturating_sub(1) as i16);
                            last_cursor = (x, y);
                            if (1..=3).contains(&e.detail) {
                                pressed_buttons.insert(e.detail);
                            }
                            let _ = source.raw_motion(x, y);
                            let _ = source.raw_button_event(e.detail, true, x, y);
                        }
                        Event::ButtonRelease(e) => {
                            if e.event_y < HEADER_HEIGHT as i16 {
                                if pressed_buttons.remove(&e.detail) {
                                    let _ = source.raw_button_event(
                                        e.detail,
                                        false,
                                        last_cursor.0,
                                        last_cursor.1,
                                    );
                                }
                                continue;
                            }
                            let x = e.event_x.clamp(0, view_w.saturating_sub(1) as i16);
                            let y = (e.event_y - HEADER_HEIGHT as i16)
                                .clamp(0, view_h.saturating_sub(1) as i16);
                            last_cursor = (x, y);
                            pressed_buttons.remove(&e.detail);
                            let _ = source.raw_button_event(e.detail, false, x, y);
                        }
                        Event::KeyPress(e) => {
                            let state = u16::from(e.state);
                            let alt_down = (state & u16::from(xproto::KeyButMask::MOD1)) != 0;
                            let ctrl_down = (state & u16::from(xproto::KeyButMask::CONTROL)) != 0;
                            let shift_down = (state & u16::from(xproto::KeyButMask::SHIFT)) != 0;
                            // Ctrl+Shift+H explicitly hands control back to the AI agent.
                            if ctrl_down && shift_down && !alt_down && e.detail == hand_back_keycode
                            {
                                if let Some(ref key) = entries[active_account].lease_key {
                                    crate::browser_surface::write_control_lease_in(
                                        &home,
                                        key,
                                        crate::browser_surface::ControlOwner::Agent,
                                        None,
                                    );
                                    header_dirty = true;
                                }
                                continue;
                            }
                            if ctrl_down
                                && !alt_down
                                && entries.len() > 1
                                && (10..=18).contains(&e.detail)
                            {
                                let idx = usize::from(e.detail - 10);
                                if idx < entries.len() && idx != active_account {
                                    switch_account_to = Some(idx);
                                }
                                continue;
                            }
                            if alt_down
                                && !ctrl_down
                                && open_windows.len() > 1
                                && (10..=18).contains(&e.detail)
                            {
                                let idx = usize::from(e.detail - 10);
                                if idx < open_windows.len() {
                                    switch_worker_to = Some(idx);
                                }
                                continue;
                            }
                            pressed_keys.insert(e.detail);
                            let _ = source.raw_key_event(e.detail, true);
                        }
                        Event::KeyRelease(e) => {
                            pressed_keys.remove(&e.detail);
                            let _ = source.raw_key_event(e.detail, false);
                        }
                        Event::FocusOut(_) => {
                            source.release_all_keys(&mut pressed_keys);
                            source.release_all_buttons(
                                &mut pressed_buttons,
                                last_cursor.0,
                                last_cursor.1,
                            );
                        }
                        Event::XfixesSelectionNotify(e) => {
                            if let Some(ref ha) = host_clip_atoms {
                                if e.selection == ha.clipboard && e.owner != host_win {
                                    let _ = host_conn.convert_selection(
                                        host_win,
                                        ha.clipboard,
                                        ha.utf8_string,
                                        ha.prop,
                                        x11rb::CURRENT_TIME,
                                    );
                                    let _ = host_conn.flush();
                                }
                            }
                        }
                        Event::SelectionNotify(e) => {
                            if let Some(data) = read_selection_property(&host_conn, host_win, &e) {
                                clipboard_buf = data;
                                if let Some(ref xa) = source.clip_atoms {
                                    let _ = source.conn.set_selection_owner(
                                        source.clip_win,
                                        xa.clipboard,
                                        x11rb::CURRENT_TIME,
                                    );
                                }
                            }
                        }
                        Event::SelectionRequest(e) => {
                            if let Some(ref ha) = host_clip_atoms {
                                serve_selection_request(&host_conn, &e, ha, &clipboard_buf);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(_) => break 'event_loop,
            }
        }
        if had_event {
            let _ = source.conn.flush();
        }

        // 2. Poll external `/account view` focus requests, account list, lease changes, and open windows.
        if last_hub_poll.elapsed() >= Duration::from_millis(250) {
            last_hub_poll = Instant::now();
            let cur_owner = entries
                .get(active_account)
                .and_then(|e| e.lease_key.as_deref())
                .map(|k| crate::browser_surface::read_control_lease_in(&home, k).owner);
            if cur_owner != last_lease_owner {
                last_lease_owner = cur_owner;
                header_dirty = true;
            }
            if cfg.discover_hub {
                if let Some(focus_target) = take_hub_focus_request_in(&home) {
                    entries = build_entry_list(&cfg.seed_entry, true);
                    if let Some(idx) = entries.iter().position(|e| focus_target.matches(e)) {
                        if idx != active_account {
                            switch_account_to = Some(idx);
                        }
                    }
                    let _ = host_conn.configure_window(
                        host_win,
                        &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
                    );
                    if let Some(active_atom) = net_active_window {
                        let ev = ClientMessageEvent::new(
                            32,
                            host_win,
                            active_atom,
                            [1u32, x11rb::CURRENT_TIME, 0, 0, 0],
                        );
                        let _ = host_conn.send_event(
                            false,
                            host_root,
                            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                            ev,
                        );
                    }
                    let _ = host_conn.flush();
                    header_dirty = true;
                }
            }
        }
        if cfg.discover_hub && last_entry_refresh.elapsed() >= Duration::from_millis(1500) {
            last_entry_refresh = Instant::now();
            let cur_display = entries[active_account].xvfb_display.clone();
            let refreshed = build_entry_list(&cfg.seed_entry, true);
            if refreshed != entries {
                entries = refreshed;
                if let Some(pos) = entries.iter().position(|e| e.xvfb_display == cur_display) {
                    active_account = pos;
                } else if !entries.is_empty() {
                    // Active account exited; switch cleanly to the first surviving account.
                    switch_account_to = Some(0);
                }
                header_dirty = true;
            }
        }
        if last_window_refresh.elapsed() >= Duration::from_millis(500) {
            last_window_refresh = Instant::now();
            let (refreshed, topmost) = source.list_open_windows();
            if refreshed != open_windows {
                open_windows = refreshed;
                if let Some(win_id) = active_window_id {
                    if let Some(pos) = open_windows.iter().position(|t| t.window == win_id) {
                        active_worker_idx = pos;
                    } else {
                        active_window_id =
                            topmost.or_else(|| open_windows.first().map(|t| t.window));
                        active_worker_idx = active_window_id
                            .and_then(|wid| open_windows.iter().position(|t| t.window == wid))
                            .unwrap_or(0);
                        if let Some(w) = active_window_id {
                            let _ = source.raise_window(w);
                        }
                        frame_dirty = true;
                    }
                } else {
                    active_window_id = topmost.or_else(|| open_windows.first().map(|t| t.window));
                    active_worker_idx = active_window_id
                        .and_then(|wid| open_windows.iter().position(|t| t.window == wid))
                        .unwrap_or(0);
                }
                header_dirty = true;
            }
        }

        // 3. Handle Account switch or Worker window raise.
        if let Some(next_acc) = switch_account_to {
            if next_acc < entries.len() {
                source.release_all_keys(&mut pressed_keys);
                source.release_all_buttons(&mut pressed_buttons, last_cursor.0, last_cursor.1);
                // Connect the new Xvfb BEFORE detaching SHM from the old source so a failed
                // switch never permanently disables zero-copy SHM on the current source.
                if let Ok(next_src) =
                    XvfbDriver::connect(&entries[next_acc].xvfb_display, shm_buf.as_ref())
                {
                    source.detach_shm();
                    source = next_src;
                    active_account = next_acc;
                    let (wins, topmost) = source.list_open_windows();
                    open_windows = wins;
                    active_window_id = topmost.or_else(|| open_windows.first().map(|t| t.window));
                    active_worker_idx = active_window_id
                        .and_then(|wid| open_windows.iter().position(|t| t.window == wid))
                        .unwrap_or(0);
                    let next_title = format_hub_title(
                        &entries[active_account],
                        active_worker_idx,
                        open_windows.len(),
                    );
                    set_window_title(&host_conn, host_win, net_wm_name, utf8_string, &next_title);
                    if source.width < view_w || source.height < view_h {
                        let _ =
                            host_conn.change_gc(host_gc, &ChangeGCAux::new().foreground(0x000000));
                        let _ = host_conn.poly_fill_rectangle(
                            host_win,
                            host_gc,
                            &[Rectangle {
                                x: 0,
                                y: HEADER_HEIGHT as i16,
                                width: view_w,
                                height: view_h,
                            }],
                        );
                    }
                    header_dirty = true;
                    frame_dirty = true;
                }
            }
        } else if let Some(next_wk) = switch_worker_to {
            if let Some(tab) = open_windows.get(next_wk) {
                source.release_all_keys(&mut pressed_keys);
                source.release_all_buttons(&mut pressed_buttons, last_cursor.0, last_cursor.1);
                active_worker_idx = next_wk;
                active_window_id = Some(tab.window);
                let _ = source.raise_window(tab.window);
                let next_title = format_hub_title(
                    &entries[active_account],
                    active_worker_idx,
                    open_windows.len(),
                );
                set_window_title(&host_conn, host_win, net_wm_name, utf8_string, &next_title);
                header_dirty = true;
                frame_dirty = true;
            }
        }

        // 4. Drain Xvfb events (damage notifications, clipboard).
        let mut source_dead = false;
        loop {
            match source.conn.poll_for_event() {
                Ok(Some(ev)) => {
                    had_event = true;
                    last_activity = Instant::now();
                    match ev {
                        Event::DamageNotify(_) => {
                            frame_dirty = true;
                            if let Some(id) = source.damage_id {
                                let _ = source.conn.damage_subtract(id, 0u32, 0u32);
                            }
                        }
                        Event::XfixesSelectionNotify(e) => {
                            if let Some(ref xa) = source.clip_atoms {
                                if e.selection == xa.clipboard && e.owner != source.clip_win {
                                    let _ = source.conn.convert_selection(
                                        source.clip_win,
                                        xa.clipboard,
                                        xa.utf8_string,
                                        xa.prop,
                                        x11rb::CURRENT_TIME,
                                    );
                                    let _ = source.conn.flush();
                                }
                            }
                        }
                        Event::SelectionNotify(e) => {
                            if let Some(data) =
                                read_selection_property(&source.conn, source.clip_win, &e)
                            {
                                clipboard_buf = data;
                                if let Some(ref ha) = host_clip_atoms {
                                    let _ = host_conn.set_selection_owner(
                                        host_win,
                                        ha.clipboard,
                                        x11rb::CURRENT_TIME,
                                    );
                                    let _ = host_conn.flush();
                                }
                            }
                        }
                        Event::SelectionRequest(e) => {
                            if let Some(ref xa) = source.clip_atoms {
                                serve_selection_request(&source.conn, &e, xa, &clipboard_buf);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    source_dead = true;
                    break;
                }
            }
        }

        if !source_dead
            && source.damage_id.is_none()
            && last_blit.elapsed() >= Duration::from_millis(33)
        {
            frame_dirty = true;
        }

        // 5. Render header & 1:1 blit from (0, 0) to (0, HEADER_HEIGHT).
        if !source_dead && header_dirty {
            draw_header(
                &host_conn,
                host_win,
                host_gc,
                view_w,
                &entries,
                active_account,
                &open_windows,
                active_worker_idx,
                tab_font_loaded,
            );
            let _ = host_conn.flush();
            header_dirty = false;
        }

        if !source_dead && frame_dirty && last_blit.elapsed() >= frame_interval {
            // Clamp capture dimensions to the active Xvfb's actual screen size to prevent BadMatch
            // when switching between accounts with different resolutions.
            let cap_w = view_w.min(source.width.max(1));
            let cap_h = view_h.min(source.height.max(1));
            let ok = blit_frame(
                &source,
                &host_conn,
                host_win,
                host_gc,
                host_depth,
                host_shm_seg,
                shm_buf.as_ref(),
                HEADER_HEIGHT as i16,
                cap_w,
                cap_h,
            );
            if !ok {
                source_dead = true;
            } else {
                frame_dirty = false;
                last_blit = Instant::now();
                last_xvfb_ping = Instant::now();
            }
        } else if !source_dead && last_xvfb_ping.elapsed() >= Duration::from_secs(1) {
            if !source.is_alive() {
                source_dead = true;
            }
            last_xvfb_ping = Instant::now();
        }

        if source_dead {
            if !cfg.discover_hub {
                break 'event_loop;
            }
            let dead_display = entries
                .get(active_account)
                .map(|e| e.xvfb_display.clone())
                .unwrap_or_default();
            let refreshed: Vec<BrowserHubEntry> = build_entry_list(&cfg.seed_entry, true)
                .into_iter()
                .filter(|e| e.xvfb_display != dead_display)
                .collect();
            let mut switched = false;
            for (idx, entry) in refreshed.iter().enumerate() {
                if let Ok(next_src) = XvfbDriver::connect(&entry.xvfb_display, shm_buf.as_ref()) {
                    source.detach_shm();
                    source = next_src;
                    entries = refreshed;
                    active_account = idx;
                    let (wins, topmost) = source.list_open_windows();
                    open_windows = wins;
                    active_window_id = topmost.or_else(|| open_windows.first().map(|t| t.window));
                    active_worker_idx = active_window_id
                        .and_then(|wid| open_windows.iter().position(|t| t.window == wid))
                        .unwrap_or(0);
                    let next_title = format_hub_title(
                        &entries[active_account],
                        active_worker_idx,
                        open_windows.len(),
                    );
                    set_window_title(&host_conn, host_win, net_wm_name, utf8_string, &next_title);
                    if source.width < view_w || source.height < view_h {
                        let _ =
                            host_conn.change_gc(host_gc, &ChangeGCAux::new().foreground(0x000000));
                        let _ = host_conn.poly_fill_rectangle(
                            host_win,
                            host_gc,
                            &[Rectangle {
                                x: 0,
                                y: HEADER_HEIGHT as i16,
                                width: view_w,
                                height: view_h,
                            }],
                        );
                    }
                    header_dirty = true;
                    frame_dirty = true;
                    last_xvfb_ping = Instant::now();
                    switched = true;
                    break;
                }
            }
            if !switched {
                break 'event_loop;
            }
        }

        if !had_event {
            let idle_ms = if last_activity.elapsed() < Duration::from_millis(250) {
                2
            } else {
                12
            };
            sleep(Duration::from_millis(idle_ms));
        }
    }

    source.release_all_keys(&mut pressed_keys);
    source.release_all_buttons(&mut pressed_buttons, last_cursor.0, last_cursor.1);
    if let Some(seg) = host_shm_seg {
        let _ = host_conn.shm_detach(seg);
    }
    source.detach_shm();
    let _ = host_conn.destroy_window(host_win);
    let _ = host_conn.flush();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn blit_frame(
    source: &XvfbDriver,
    host_conn: &RustConnection,
    host_win: Window,
    host_gc: u32,
    host_depth: u8,
    host_shm_seg: Option<shm::Seg>,
    shm_buf: Option<&ShmBuffer>,
    dst_y: i16,
    width: u16,
    height: u16,
) -> bool {
    if source.shm_seg.is_some() {
        if let Some(buf) = shm_buf {
            if source.capture_into_shm(0, 0, width, height).is_err() {
                return false;
            }
            if let Some(hseg) = host_shm_seg {
                if host_conn
                    .shm_put_image(
                        host_win,
                        host_gc,
                        width,
                        height,
                        0,
                        0,
                        width,
                        height,
                        0,
                        dst_y,
                        host_depth,
                        ImageFormat::Z_PIXMAP.into(),
                        false,
                        hseg,
                        0,
                    )
                    .is_err()
                {
                    return false;
                }
                return host_conn.flush().is_ok();
            }
            return put_image_for_host_depth(
                host_conn,
                host_win,
                host_gc,
                host_depth,
                dst_y,
                width,
                height,
                buf.as_slice(),
            );
        }
    }

    let Ok(frame) = source.capture_rect(0, 0, width, height) else {
        return false;
    };
    put_image_for_host_depth(
        host_conn,
        host_win,
        host_gc,
        host_depth,
        dst_y,
        width,
        height,
        &frame.bgrx,
    )
}

#[allow(clippy::too_many_arguments)]
fn put_image_for_host_depth(
    host_conn: &RustConnection,
    host_win: Window,
    host_gc: u32,
    host_depth: u8,
    dst_y: i16,
    width: u16,
    height: u16,
    bgrx_pixels: &[u8],
) -> bool {
    if host_depth == 30 {
        // Pack 8-bit BGRX into 10-bit RGB (30-bit TrueColor) to avoid X11 BadMatch on 10bpc hosts.
        let mut packed = Vec::with_capacity(bgrx_pixels.len());
        for px in bgrx_pixels.chunks_exact(4) {
            let b = (u32::from(px[0]) << 2) | (u32::from(px[0]) >> 6);
            let g = (u32::from(px[1]) << 2) | (u32::from(px[1]) >> 6);
            let r = (u32::from(px[2]) << 2) | (u32::from(px[2]) >> 6);
            let v = (r << 20) | (g << 10) | b;
            packed.extend_from_slice(&v.to_ne_bytes());
        }
        return put_image_chunked(
            host_conn, host_win, host_gc, host_depth, dst_y, width, height, &packed,
        );
    }
    put_image_chunked(
        host_conn,
        host_win,
        host_gc,
        host_depth,
        dst_y,
        width,
        height,
        bgrx_pixels,
    )
}

#[allow(clippy::too_many_arguments)]
fn put_image_chunked(
    host_conn: &RustConnection,
    host_win: Window,
    host_gc: u32,
    depth: u8,
    dst_y: i16,
    width: u16,
    height: u16,
    pixels: &[u8],
) -> bool {
    let row_bytes = usize::from(width) * 4;
    if row_bytes == 0 || pixels.len() < row_bytes * usize::from(height) {
        return false;
    }
    let rows_per_chunk = (128 * 1024 / row_bytes).max(1) as u16;
    let mut y: u16 = 0;
    while y < height {
        let chunk_h = rows_per_chunk.min(height - y);
        let start = usize::from(y) * row_bytes;
        let end = start + usize::from(chunk_h) * row_bytes;
        if host_conn
            .put_image(
                ImageFormat::Z_PIXMAP,
                host_win,
                host_gc,
                width,
                chunk_h,
                0,
                dst_y + y as i16,
                0,
                depth,
                &pixels[start..end],
            )
            .is_err()
        {
            return false;
        }
        y += chunk_h;
    }
    host_conn.flush().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_hit_test_distinguishes_account_and_worker_rows() {
        assert_eq!(header_hit_test(10, 12, 1280, 3, 2), HeaderClick::Account(0));
        assert_eq!(
            header_hit_test(200, 12, 1280, 3, 2),
            HeaderClick::Account(1)
        );
        assert_eq!(
            header_hit_test(400, 12, 1280, 3, 2),
            HeaderClick::Account(2)
        );
        assert_eq!(header_hit_test(800, 12, 1280, 3, 2), HeaderClick::None);

        assert_eq!(header_hit_test(20, 42, 1280, 3, 2), HeaderClick::Worker(0));
        assert_eq!(header_hit_test(180, 42, 1280, 3, 2), HeaderClick::Worker(1));
        assert_eq!(header_hit_test(350, 42, 1280, 3, 2), HeaderClick::None);
        assert_eq!(header_hit_test(20, 70, 1280, 3, 2), HeaderClick::None);
    }
}
