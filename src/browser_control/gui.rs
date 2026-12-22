//! CDP-free interactive browser backend powered purely by OS screenshots, OS input,
//! `BrowserNetworkProxy` (SSRF protection), and `ControlLease` (`Agent` <-> `Human`).
use crate::{
    agent::CancelToken,
    browser_host::{self as browser, PublicBrowser},
    browser_network::BrowserNetworkProxy,
    browser_surface::{
        clear_control_lease_if_matches_in, encode_bgrx_to_png, open_surface_backend,
        read_control_lease_in, write_control_lease_in, BrowserSurfaceBackend, CapturedFrame,
        ControlOwner, SurfaceRegion,
    },
    rpc::pb::{self, browser_control_request::Command},
};
use std::time::{Duration, Instant};

struct LastShot {
    id: String,
    width: u32,
    height: u32,
    region: SurfaceRegion,
}

pub(super) struct GuiSession {
    browser: PublicBrowser,
    // Keep outbound SSRF-validating proxy alive until `browser` finishes dropping.
    _proxy: BrowserNetworkProxy,
    backend: Box<dyn BrowserSurfaceBackend>,
    lease_key: String,
    lease_generation: u64,
    lease_token: Option<String>,
    last_shot: Option<LastShot>,
    last_frame: Option<CapturedFrame>,
}

impl Drop for GuiSession {
    fn drop(&mut self) {
        clear_control_lease_if_matches_in(
            &browser::volvoxcode_home(),
            &self.lease_key,
            self.lease_generation,
            self.lease_token.as_deref(),
        );
    }
}

fn check_budget(cancel: &CancelToken, deadline: Instant) -> Result<(), String> {
    cancel.check()?;
    if Instant::now() >= deadline {
        return Err("browser deadline exceeded".into());
    }
    Ok(())
}

fn sleep_checked(
    duration: Duration,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<(), String> {
    check_budget(cancel, deadline)?;
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err("browser deadline exceeded".into());
    }
    if cancel.sleep_or_cancelled(duration.min(remaining)) {
        return Err("cancelled".into());
    }
    check_budget(cancel, deadline)
}

fn primary_shortcut_mod() -> &'static str {
    if cfg!(target_os = "macos") {
        "Meta"
    } else {
        "Control"
    }
}

/// Fast sampled RGB diff percentage between two BGRX frames (`0.0..=100.0`).
pub(crate) fn frame_diff_percent(a: &CapturedFrame, b: &CapturedFrame) -> f64 {
    if a.width == 0 || a.height == 0 || b.width == 0 || b.height == 0 {
        return 0.0;
    }
    if a.width != b.width || a.height != b.height {
        return 100.0;
    }
    let w = usize::from(a.width);
    let h = usize::from(a.height);
    if a.bgrx.len() < w * h * 4 || b.bgrx.len() < w * h * 4 {
        return 0.0;
    }
    let step = 4usize;
    let mut sampled = 0u64;
    let mut changed = 0u64;
    for y in (0..h).step_by(step) {
        let row = y * w * 4;
        for x in (0..w).step_by(step) {
            let off = row + x * 4;
            let db = (i16::from(a.bgrx[off]) - i16::from(b.bgrx[off])).abs();
            let dg = (i16::from(a.bgrx[off + 1]) - i16::from(b.bgrx[off + 1])).abs();
            let dr = (i16::from(a.bgrx[off + 2]) - i16::from(b.bgrx[off + 2])).abs();
            sampled += 1;
            if db + dg + dr > 24 {
                changed += 1;
            }
        }
    }
    if sampled == 0 {
        0.0
    } else {
        (changed as f64 / sampled as f64) * 100.0
    }
}

/// True when the page body below the browser toolbar (`y = 16%..94%`, `x = 5%..95%`)
/// is still a uniform blank / dark Chrome loading surface.
pub(crate) fn is_blank_loading_frame(frame: &CapturedFrame) -> bool {
    let w = usize::from(frame.width);
    let h = usize::from(frame.height);
    if w < 32 || h < 32 || frame.bgrx.len() < w * h * 4 {
        return true;
    }
    let x0 = (w * 5) / 100;
    let x1 = (w * 95) / 100;
    let y0 = (h * 16) / 100;
    let y1 = (h * 94) / 100;
    let cx = w / 2;
    let cy = h / 2;
    let center_off = (cy * w + cx) * 4;
    let cb = i16::from(frame.bgrx[center_off]);
    let cg = i16::from(frame.bgrx[center_off + 1]);
    let cr = i16::from(frame.bgrx[center_off + 2]);

    let step = 8usize;
    let mut total = 0u64;
    let mut same = 0u64;
    for y in (y0..y1).step_by(step) {
        let row = y * w * 4;
        for x in (x0..x1).step_by(step) {
            let off = row + x * 4;
            let diff = (i16::from(frame.bgrx[off]) - cb).abs()
                + (i16::from(frame.bgrx[off + 1]) - cg).abs()
                + (i16::from(frame.bgrx[off + 2]) - cr).abs();
            total += 1;
            if diff <= 12 {
                same += 1;
            }
        }
    }
    total == 0 || (same as f64 / total as f64) >= 0.985
}

/// Draws a non-occluding hollow magenta-red target ring with a white contrast halo and
/// outer cardinal ticks centered at `(cx, cy)` in BGRX image pixel coordinates.
pub(crate) fn draw_click_ring(frame: &mut CapturedFrame, cx: f64, cy: f64) {
    let w = i32::from(frame.width);
    let h = i32::from(frame.height);
    if w <= 0 || h <= 0 || frame.bgrx.len() < (w as usize) * (h as usize) * 4 {
        return;
    }
    let scale: f64 = if frame.width > 1600 { 2.0 } else { 1.0 };
    let r_inner_halo = 8.0 * scale;
    let r_ring_in = 9.0 * scale;
    let r_ring_out = 12.0 * scale;
    let r_outer_halo = 13.5 * scale;
    let tick_end = (18.0 * scale).ceil() as i32;
    let icx = cx.round() as i32;
    let icy = cy.round() as i32;

    let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8| {
        if x < 0 || y < 0 || x >= w || y >= h {
            return;
        }
        let off = ((y as usize) * (w as usize) + (x as usize)) * 4;
        buf[off] = b;
        buf[off + 1] = g;
        buf[off + 2] = r;
        buf[off + 3] = 0xFF;
    };

    let bound = (r_outer_halo.ceil() as i32).max(tick_end);
    for dy in -bound..=bound {
        for dx in -bound..=bound {
            let dist = ((dx * dx + dy * dy) as f64).sqrt();
            if dist >= r_ring_in && dist <= r_ring_out {
                // Vivid rose-red ring
                set_px(&mut frame.bgrx, icx + dx, icy + dy, 244, 63, 94);
            } else if (dist >= r_inner_halo && dist < r_ring_in)
                || (dist > r_ring_out && dist <= r_outer_halo)
            {
                // White contrast halo for dark/light readability
                set_px(&mut frame.bgrx, icx + dx, icy + dy, 255, 255, 255);
            }
        }
    }
    // 4 tiny cardinal ticks outside the ring to pinpoint center without covering the target.
    let tick_start = (r_outer_halo.ceil() as i32) + 1;
    let half_thick = if frame.width > 1600 { 1 } else { 0 };
    for d in tick_start..=tick_end {
        for t in -half_thick..=half_thick {
            set_px(&mut frame.bgrx, icx + d, icy + t, 244, 63, 94);
            set_px(&mut frame.bgrx, icx - d, icy + t, 244, 63, 94);
            set_px(&mut frame.bgrx, icx + t, icy + d, 244, 63, 94);
            set_px(&mut frame.bgrx, icx + t, icy - d, 244, 63, 94);
        }
    }
}

fn format_change_summary(diff_pct: Option<f64>, clicked: Option<(f64, f64, i16, i16)>) -> String {
    let mut parts = Vec::new();
    if let Some((nx, ny, vx, vy)) = clicked {
        parts.push(format!(
            "Clicked norm1000=({:.0}, {:.0}) [{}, {} vp] (red ring marks click)",
            nx, ny, vx, vy
        ));
    }
    if let Some(pct) = diff_pct {
        if pct < 0.2 {
            parts.push(format!(
                "screen change: {pct:.1}% (unchanged — check the red ring or wait/retry if page is still loading)"
            ));
        } else {
            parts.push(format!("screen change: {pct:.1}% (updated)"));
        }
    }
    parts.join("; ")
}

impl GuiSession {
    pub fn open(
        initial_url: &str,
        lease_key: &str,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<Self, String> {
        check_budget(cancel, deadline)?;
        let proxy = BrowserNetworkProxy::start_with_policy(crate::web::allow_private_env())?;
        let browser =
            PublicBrowser::start_gui(proxy.address(), Some(initial_url), Some(lease_key))?;
        let target = browser.surface_target();
        let backend = open_surface_backend(&target)?;
        // Allow Chrome to map its initial window before capturing the first frame.
        let poll_deadline = (Instant::now() + Duration::from_secs(5)).min(deadline);
        let mut window_ready = false;
        while Instant::now() < poll_deadline {
            check_budget(cancel, deadline)?;
            if backend.windows().is_ok_and(|w| !w.is_empty()) {
                window_ready = true;
                break;
            }
            let wait = Duration::from_millis(80)
                .min(poll_deadline.saturating_duration_since(Instant::now()));
            if wait.is_zero() {
                break;
            }
            sleep_checked(wait, cancel, deadline)?;
        }
        if !window_ready && backend.windows().is_ok_and(|w| w.is_empty()) {
            return Err("isolated GUI Chrome window did not appear before startup timeout".into());
        }
        // Focus the newly mapped window so subsequent keyboard shortcuts work reliably.
        if let Ok(wins) = backend.windows() {
            if let Some(first) = wins.first() {
                let _ = backend.focus_window(&first.id);
            }
        }
        let lease = write_control_lease_in(
            &browser::volvoxcode_home(),
            lease_key,
            ControlOwner::Agent,
            None,
        );
        let session = Self {
            browser,
            _proxy: proxy,
            backend,
            lease_key: lease_key.to_owned(),
            lease_generation: lease.generation,
            lease_token: lease.token,
            last_shot: None,
            last_frame: None,
        };
        // Wait for the initial page to move past Chrome's blank "Loading..." frame and settle.
        session.wait_for_paint_settle(None, 400, 3500, cancel, deadline)?;
        Ok(session)
    }

    fn focus_active_window(&self) {
        if let Ok(wins) = self.backend.windows() {
            if let Some(first) = wins.first() {
                let _ = self.backend.focus_window(&first.id);
            }
        }
    }

    /// Polls captured frames until the page moves past a blank loading screen (or updates from
    /// `prev_frame`) and stabilizes between two consecutive samples, bounded by `max_wait_ms`.
    fn wait_for_paint_settle(
        &self,
        prev_frame: Option<&CapturedFrame>,
        min_wait_ms: u32,
        max_wait_ms: u32,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<(), String> {
        let min_dur = Duration::from_millis(u64::from(min_wait_ms));
        if !min_dur.is_zero() {
            sleep_checked(min_dur, cancel, deadline)?;
        }
        let settle_deadline = (Instant::now()
            + Duration::from_millis(u64::from(max_wait_ms.saturating_sub(min_wait_ms))))
        .min(deadline);
        let mut last_sample: Option<CapturedFrame> = None;
        let mut saw_content = false;
        while Instant::now() < settle_deadline {
            check_budget(cancel, deadline)?;
            if let Ok(frame) = self.backend.capture(None) {
                let blank = is_blank_loading_frame(&frame);
                let changed_from_prev = prev_frame
                    .map(|p| frame_diff_percent(p, &frame) >= 0.8)
                    .unwrap_or(true);
                if !blank && changed_from_prev {
                    if saw_content {
                        if let Some(prev) = &last_sample {
                            if frame_diff_percent(prev, &frame) < 0.8 {
                                return Ok(());
                            }
                        }
                    }
                    saw_content = true;
                }
                last_sample = Some(frame);
            }
            let step = Duration::from_millis(180)
                .min(settle_deadline.saturating_duration_since(Instant::now()));
            if step.is_zero() {
                break;
            }
            sleep_checked(step, cancel, deadline)?;
        }
        Ok(())
    }

    fn require_agent_lease(&self) -> Result<(), String> {
        let lease = read_control_lease_in(&browser::volvoxcode_home(), &self.lease_key);
        if lease.owner == ControlOwner::Human {
            let reason = lease
                .reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default();
            return Err(format!(
                "human currently holds control of the browser{reason}; wait for the user to press Ctrl+Shift+H in the Hub or run hand_back"
            ));
        }
        Ok(())
    }

    /// Maps a screenshot point (defaulting `Unspecified` unit to `norm1000` in GUI mode)
    /// into `(viewport_x, viewport_y, norm1000_x, norm1000_y)`.
    fn map_point(&self, point: &pb::BrowserPoint) -> Result<(i16, i16, f64, f64), String> {
        let shot = self
            .last_shot
            .as_ref()
            .filter(|s| s.id == point.screenshot_id)
            .ok_or("stale or unknown screenshot; take a new screenshot before acting")?;
        let (px, py) =
            super::resolve_point_pixels_with_default(shot.width, shot.height, point, true)?;
        let vx = shot.region.x as f64 + px * shot.region.width as f64 / f64::from(shot.width);
        let vy = shot.region.y as f64 + py * shot.region.height as f64 / f64::from(shot.height);
        let norm_x = (px / f64::from(shot.width) * 1000.0).clamp(0.0, 1000.0);
        let norm_y = (py / f64::from(shot.height) * 1000.0).clamp(0.0, 1000.0);
        Ok((
            vx.round().clamp(0.0, f64::from(i16::MAX)) as i16,
            vy.round().clamp(0.0, f64::from(i16::MAX)) as i16,
            norm_x,
            norm_y,
        ))
    }

    fn capture_with_feedback(
        &mut self,
        region: Option<&pb::BrowserRegion>,
        active_tab_id: &str,
        click_marker_vp: Option<(i16, i16)>,
    ) -> Result<(pb::BrowserSnapshot, Option<f64>), String> {
        let (vw, vh) = self.backend.viewport_size()?;
        let reg = match region {
            Some(r) => SurfaceRegion {
                x: r.x.round().max(0.0) as u32,
                y: r.y.round().max(0.0) as u32,
                width: r.width.round().max(1.0) as u32,
                height: r.height.round().max(1.0) as u32,
            },
            None => SurfaceRegion {
                x: 0,
                y: 0,
                width: vw,
                height: vh,
            },
        };
        let clean_frame = self.backend.capture(Some(reg))?;
        let diff_pct = if region.is_none() {
            self.last_frame
                .as_ref()
                .map(|prev| frame_diff_percent(prev, &clean_frame))
        } else {
            None
        };
        if region.is_none() {
            self.last_frame = Some(clean_frame.clone());
        }
        let mut display_frame = clean_frame;
        if let Some((vx, vy)) = click_marker_vp {
            if reg.width > 0 && reg.height > 0 {
                let fx = (f64::from(vx) - reg.x as f64) * f64::from(display_frame.width)
                    / reg.width as f64;
                let fy = (f64::from(vy) - reg.y as f64) * f64::from(display_frame.height)
                    / reg.height as f64;
                draw_click_ring(&mut display_frame, fx, fy);
            }
        }
        let (w, h, png) = encode_bgrx_to_png(&display_frame, None)?;
        let id = format!("shot_{}", uuid::Uuid::new_v4().simple());
        self.last_shot = Some(LastShot {
            id: id.clone(),
            width: w,
            height: h,
            region: reg,
        });
        let tab_id = if active_tab_id.is_empty() {
            "gui_1".to_string()
        } else {
            active_tab_id.to_string()
        };
        Ok((
            pb::BrowserSnapshot {
                tab_id,
                url: String::new(),
                title: "GUI browser surface (CDP off)".into(),
                text: "CDP-free GUI mode: inspect the attached screenshot PNG. No DOM snapshot is available.".into(),
                screenshot: Some(pb::BrowserScreenshot {
                    id,
                    artifact_id: String::new(),
                    width: w,
                    height: h,
                    region: Some(pb::BrowserRegion {
                        x: reg.x as f64,
                        y: reg.y as f64,
                        width: reg.width as f64,
                        height: reg.height as f64,
                    }),
                    png,
                }),
                ..Default::default()
            },
            diff_pct,
        ))
    }

    fn response(&self, session_id: &str) -> Result<pb::BrowserControlResponse, String> {
        let wins = self.backend.windows().unwrap_or_default();
        let active_tab_id = wins
            .first()
            .map(|w| w.id.clone())
            .unwrap_or_else(|| "gui_1".into());
        Ok(pb::BrowserControlResponse {
            session_id: session_id.into(),
            active_tab_id,
            tabs: wins
                .into_iter()
                .map(|w| pb::BrowserTab {
                    tab_id: w.id,
                    url: String::new(),
                    title: w.title,
                })
                .collect(),
            page: None,
            message: String::new(),
        })
    }

    fn navigate_via_address_bar(
        &mut self,
        session_id: &str,
        url: &str,
        wait_ms: u32,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<pb::BrowserControlResponse, String> {
        self.require_agent_lease()?;
        crate::web::validate_public_url(url, crate::web::allow_private_env())?;
        self.focus_active_window();
        let prev_frame = self
            .last_frame
            .clone()
            .or_else(|| self.backend.capture(None).ok());
        let focus_mod = primary_shortcut_mod();
        let target_url = url.to_owned();
        self.backend.with_input(&mut |input| {
            self.require_agent_lease()?;
            input.press_key("l", &[focus_mod.to_string()])?;
            sleep_checked(Duration::from_millis(140), cancel, deadline)?;
            self.require_agent_lease()?;
            input.type_text(&target_url)?;
            sleep_checked(Duration::from_millis(100), cancel, deadline)?;
            self.require_agent_lease()?;
            input.press_key("Enter", &[])
        })?;
        self.last_shot = None;
        self.wait_for_paint_settle(
            prev_frame.as_ref(),
            wait_ms.max(450),
            wait_ms.max(2800),
            cancel,
            deadline,
        )?;
        let mut resp = self.response(session_id)?;
        let active = resp.active_tab_id.clone();
        let (page, diff) = self.capture_with_feedback(None, &active, None)?;
        resp.page = Some(page);
        resp.message = format_change_summary(diff, None);
        Ok(resp)
    }

    pub fn execute(
        &mut self,
        session_id: &str,
        command: &Command,
        wait_ms: u32,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<pb::BrowserControlResponse, String> {
        check_budget(cancel, deadline)?;
        match command {
            Command::Tabs(_) => self.response(session_id),
            Command::View(_) => {
                browser::set_browser_entry_visible(&self.browser.hub_entry(), true)?;
                let mut resp = self.response(session_id)?;
                resp.message = "Browser Hub opened on this GUI session's [browser] tab.".into();
                Ok(resp)
            }
            Command::Hide(_) => {
                browser::set_browser_entry_visible(&self.browser.hub_entry(), false)?;
                let mut resp = self.response(session_id)?;
                resp.message = "Browser window hidden; GUI session remains active.".into();
                Ok(resp)
            }
            Command::Handoff(_) => {
                let lease = write_control_lease_in(
                    &browser::volvoxcode_home(),
                    &self.lease_key,
                    ControlOwner::Human,
                    Some("agent requested human handoff"),
                );
                self.lease_generation = lease.generation;
                self.lease_token = lease.token;
                browser::set_browser_entry_visible(&self.browser.hub_entry(), true)?;
                let mut resp = self.response(session_id)?;
                resp.message = "Control handed to human on the [browser] tab. Complete sign-in or verification directly, then press Ctrl+Shift+H in the Hub or run hand_back.".into();
                Ok(resp)
            }
            Command::HandBack(_) => {
                let lease = write_control_lease_in(
                    &browser::volvoxcode_home(),
                    &self.lease_key,
                    ControlOwner::Agent,
                    None,
                );
                self.lease_generation = lease.generation;
                self.lease_token = lease.token;
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, _) = self.capture_with_feedback(None, &active, None)?;
                resp.page = Some(page);
                resp.message = "Control returned to agent.".into();
                Ok(resp)
            }
            Command::Screenshot(p) => {
                if wait_ms > 0 {
                    sleep_checked(Duration::from_millis(wait_ms.into()), cancel, deadline)?;
                }
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, _) = self.capture_with_feedback(p.region.as_ref(), &active, None)?;
                resp.page = Some(page);
                Ok(resp)
            }
            Command::Open(p) | Command::Navigate(p) => {
                self.navigate_via_address_bar(session_id, &p.url, wait_ms, cancel, deadline)
            }
            Command::Back(_) | Command::Forward(_) | Command::Reload(_) => {
                self.require_agent_lease()?;
                self.focus_active_window();
                let prev_frame = self.last_frame.clone().or_else(|| self.backend.capture(None).ok());
                let (key, mods): (&str, Vec<String>) = match command {
                    Command::Back(_) => {
                        if cfg!(target_os = "macos") {
                            ("[", vec!["Meta".into()])
                        } else {
                            ("ArrowLeft", vec!["Alt".into()])
                        }
                    }
                    Command::Forward(_) => {
                        if cfg!(target_os = "macos") {
                            ("]", vec!["Meta".into()])
                        } else {
                            ("ArrowRight", vec!["Alt".into()])
                        }
                    }
                    Command::Reload(_) => ("r", vec![primary_shortcut_mod().into()]),
                    _ => unreachable!(),
                };
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    input.press_key(key, &mods)
                })?;
                self.last_shot = None;
                self.wait_for_paint_settle(
                    prev_frame.as_ref(),
                    wait_ms.max(400),
                    wait_ms.max(2500),
                    cancel,
                    deadline,
                )?;
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, diff) = self.capture_with_feedback(None, &active, None)?;
                resp.page = Some(page);
                resp.message = format_change_summary(diff, None);
                Ok(resp)
            }
            Command::ClickPoint(point) => {
                self.require_agent_lease()?;
                let (x, y, nx, ny) = self.map_point(point)?;
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    input.click(crate::browser_surface::MouseButton::Left, x, y)
                })?;
                self.last_shot = None;
                sleep_checked(
                    Duration::from_millis(u64::from(wait_ms.max(300))),
                    cancel,
                    deadline,
                )?;
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, diff) = self.capture_with_feedback(None, &active, Some((x, y)))?;
                resp.page = Some(page);
                resp.message = format_change_summary(diff, Some((nx, ny, x, y)));
                Ok(resp)
            }
            Command::Wheel(p) => {
                self.require_agent_lease()?;
                let point = p.point.as_ref().ok_or("missing wheel point")?;
                let (x, y, nx, ny) = self.map_point(point)?;
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    input.wheel(x, y, p.delta_x, p.delta_y)
                })?;
                self.last_shot = None;
                sleep_checked(
                    Duration::from_millis(u64::from(wait_ms.max(250))),
                    cancel,
                    deadline,
                )?;
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, diff) = self.capture_with_feedback(None, &active, Some((x, y)))?;
                resp.page = Some(page);
                resp.message = format_change_summary(diff, Some((nx, ny, x, y)));
                Ok(resp)
            }
            Command::Scroll(p) => {
                self.require_agent_lease()?;
                if p.target.is_some() {
                    return Err("DOM target is not supported in driver=\"gui\"; omit target to scroll the viewport or use wheel(point)".into());
                }
                let (vw, vh) = self.backend.viewport_size()?;
                let cx = ((vw / 2) as i16).max(1);
                let cy = ((vh / 2) as i16).max(1);
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    input.wheel(cx, cy, f64::from(p.x), f64::from(p.y))
                })?;
                self.last_shot = None;
                sleep_checked(
                    Duration::from_millis(u64::from(wait_ms.max(250))),
                    cancel,
                    deadline,
                )?;
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, diff) = self.capture_with_feedback(None, &active, None)?;
                resp.page = Some(page);
                resp.message = format_change_summary(diff, None);
                Ok(resp)
            }
            Command::Fill(p) => {
                self.require_agent_lease()?;
                if p.target.is_some() {
                    return Err("DOM target is not supported in driver=\"gui\"; pass point={\"screenshot_id\":...,\"x\":X,\"y\":Y,\"unit\":\"norm1000\"} instead".into());
                }
                let mapped = match p.point.as_ref() {
                    Some(pt) => Some(self.map_point(pt)?),
                    None => None,
                };
                if mapped.is_none() {
                    self.focus_active_window();
                }
                let prev_frame = self.last_frame.clone().or_else(|| self.backend.capture(None).ok());
                let text = p.text.clone();
                let submit = p.submit;
                let select_mod = primary_shortcut_mod();
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    if let Some((x, y, _, _)) = mapped {
                        input.click(crate::browser_surface::MouseButton::Left, x, y)?;
                        sleep_checked(Duration::from_millis(180), cancel, deadline)?;
                        self.require_agent_lease()?;
                    }
                    input.press_key("a", &[select_mod.to_string()])?;
                    sleep_checked(Duration::from_millis(60), cancel, deadline)?;
                    self.require_agent_lease()?;
                    input.press_key("Backspace", &[])?;
                    sleep_checked(Duration::from_millis(60), cancel, deadline)?;
                    self.require_agent_lease()?;
                    if !text.is_empty() {
                        input.type_text(&text)?;
                    }
                    if submit {
                        sleep_checked(Duration::from_millis(120), cancel, deadline)?;
                        self.require_agent_lease()?;
                        input.press_key("Enter", &[])?;
                    }
                    Ok(())
                })?;
                self.last_shot = None;
                if submit {
                    self.wait_for_paint_settle(
                        prev_frame.as_ref(),
                        wait_ms.max(900),
                        wait_ms.max(2800),
                        cancel,
                        deadline,
                    )?;
                } else {
                    sleep_checked(
                        Duration::from_millis(u64::from(wait_ms.max(220))),
                        cancel,
                        deadline,
                    )?;
                }
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let marker = mapped.map(|(x, y, _, _)| (x, y));
                let (page, diff) = self.capture_with_feedback(None, &active, marker)?;
                resp.page = Some(page);
                resp.message = format_change_summary(
                    diff,
                    mapped.map(|(x, y, nx, ny)| (nx, ny, x, y)),
                );
                Ok(resp)
            }
            Command::Type(p) => {
                self.require_agent_lease()?;
                if p.target.is_some() {
                    return Err("DOM target is not supported in driver=\"gui\"; click or pass point instead".into());
                }
                let mapped = match p.point.as_ref() {
                    Some(pt) => Some(self.map_point(pt)?),
                    None => None,
                };
                if mapped.is_none() {
                    self.focus_active_window();
                }
                let prev_frame = self.last_frame.clone().or_else(|| self.backend.capture(None).ok());
                let text = p.text.clone();
                let submit = p.submit;
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    if let Some((x, y, _, _)) = mapped {
                        input.click(crate::browser_surface::MouseButton::Left, x, y)?;
                        sleep_checked(Duration::from_millis(100), cancel, deadline)?;
                        self.require_agent_lease()?;
                    }
                    if !text.is_empty() {
                        input.type_text(&text)?;
                    }
                    if submit {
                        sleep_checked(Duration::from_millis(90), cancel, deadline)?;
                        self.require_agent_lease()?;
                        input.press_key("Enter", &[])?;
                    }
                    Ok(())
                })?;
                self.last_shot = None;
                if submit {
                    self.wait_for_paint_settle(
                        prev_frame.as_ref(),
                        wait_ms.max(900),
                        wait_ms.max(2800),
                        cancel,
                        deadline,
                    )?;
                } else {
                    sleep_checked(
                        Duration::from_millis(u64::from(wait_ms.max(200))),
                        cancel,
                        deadline,
                    )?;
                }
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let marker = mapped.map(|(x, y, _, _)| (x, y));
                let (page, diff) = self.capture_with_feedback(None, &active, marker)?;
                resp.page = Some(page);
                resp.message = format_change_summary(
                    diff,
                    mapped.map(|(x, y, nx, ny)| (nx, ny, x, y)),
                );
                Ok(resp)
            }
            Command::Press(p) => {
                self.require_agent_lease()?;
                if p.target.is_some() {
                    return Err("DOM target is not supported in driver=\"gui\"; click by screenshot point first".into());
                }
                self.focus_active_window();
                let prev_frame = self.last_frame.clone().or_else(|| self.backend.capture(None).ok());
                let key = p.key.clone();
                let modifiers = p.modifiers.clone();
                self.backend.with_input(&mut |input| {
                    self.require_agent_lease()?;
                    input.press_key(&key, &modifiers)
                })?;
                self.last_shot = None;
                if key == "Enter" && modifiers.is_empty() {
                    self.wait_for_paint_settle(
                        prev_frame.as_ref(),
                        wait_ms.max(700),
                        wait_ms.max(2400),
                        cancel,
                        deadline,
                    )?;
                } else {
                    sleep_checked(
                        Duration::from_millis(u64::from(wait_ms.max(180))),
                        cancel,
                        deadline,
                    )?;
                }
                let mut resp = self.response(session_id)?;
                let active = resp.active_tab_id.clone();
                let (page, diff) = self.capture_with_feedback(None, &active, None)?;
                resp.page = Some(page);
                resp.message = format_change_summary(diff, None);
                Ok(resp)
            }
            _ => Err(
                "DOM actions (snapshot, select, wait, target click, use, close) require driver=\"cdp\"; in driver=\"gui\" mode use open/navigate/back/forward/reload/scroll/screenshot/click(point)/fill(point)/type/press/wheel/handoff/hand_back"
                    .into(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_frame(w: u16, h: u16, r: u8, g: u8, b: u8) -> CapturedFrame {
        let mut bgrx = Vec::with_capacity(usize::from(w) * usize::from(h) * 4);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            bgrx.extend_from_slice(&[b, g, r, 0xFF]);
        }
        CapturedFrame {
            width: w,
            height: h,
            bgrx,
        }
    }

    #[test]
    fn blank_loading_and_diff_detection_work_cross_platform() {
        let dark = solid_frame(160, 120, 32, 33, 36);
        assert!(is_blank_loading_frame(&dark));
        assert_eq!(frame_diff_percent(&dark, &dark), 0.0);

        let mut loaded = solid_frame(160, 120, 255, 255, 255);
        for y in 40..90 {
            for x in 30..130 {
                let off = (y * 160 + x) * 4;
                loaded.bgrx[off] = 60;
                loaded.bgrx[off + 1] = 32;
                loaded.bgrx[off + 2] = 5;
            }
        }
        assert!(!is_blank_loading_frame(&loaded));
        assert!(frame_diff_percent(&dark, &loaded) > 50.0);
    }

    #[test]
    fn click_ring_leaves_center_unmodified_and_paints_halo() {
        let mut frame = solid_frame(120, 120, 240, 240, 240);
        draw_click_ring(&mut frame, 60.0, 60.0);
        // Exact center stays readable (unchanged).
        let c = (60 * 120 + 60) * 4;
        assert_eq!(&frame.bgrx[c..c + 3], &[240, 240, 240]);
        // Radius 10px is painted rose-red (BGR = 94, 63, 244).
        let ring = (60 * 120 + 70) * 4;
        assert_eq!(&frame.bgrx[ring..ring + 3], &[94, 63, 244]);
    }
}
