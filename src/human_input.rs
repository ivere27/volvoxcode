//! Shared human-paced browser input engine for all web providers (`gemini-web`, `claude-web`,
//! `chatgpt-web`, and custom providers).
//!
//! Scales four behaviors consistently with [`HumanPace`] (`Fast` / `Low` / `High`):
//! 1. **Mouse trajectory**: cubic ease-in-out curved pointer motion (`Fast`=0, `Low`=3, `High`=6 steps).
//! 2. **Typing emulation**: short prompts (`<= 240` chars) are typed in jittered bursts; long prompts
//!    use instant paste (`Input.insertText`), matching real human behavior.
//! 3. **File attachment pacing**: natural brief pause before `DOM.setFileInputFiles`.
//! 4. **Inter-turn cooldown**: ensures a natural gap between consecutive submissions on the same
//!    CDP port during rapid `--yolo` / auto-approval loops (0ms wait when tools or manual approval
//!    already took longer than the cooldown).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::agent::CancelToken;
use crate::browser_surface::MouseButton;
use crate::cdp::CdpClient;
use crate::gemini::HumanPace;

const MAX_TYPED_PROMPT_CHARS: usize = 240;

fn jitter_f64() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    // Mix bits with SplitMix-like hash so consecutive calls within the same microsecond vary.
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut x = (u64::from(nanos) << 32) ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    ((x >> 11) as f64) / ((1u64 << 53) as f64)
}

fn jitter_u64(min_ms: u64, max_ms: u64) -> u64 {
    if max_ms <= min_ms {
        return min_ms;
    }
    min_ms + ((max_ms - min_ms) as f64 * jitter_f64()) as u64
}

fn sleep_checked(ms: u64, cancel: &CancelToken, deadline: Instant) -> Result<(), String> {
    if ms == 0 {
        return Ok(());
    }
    if cancel.sleep_or_cancelled(Duration::from_millis(ms)) {
        return Err("cancelled".into());
    }
    if Instant::now() >= deadline {
        return Err("deadline exceeded".into());
    }
    Ok(())
}

/// Computes an ease-in-out curved pointer trajectory from `start` to `target`.
pub fn mouse_trajectory(start: (f64, f64), target: (f64, f64), pace: HumanPace) -> Vec<(f64, f64)> {
    let steps = match pace {
        HumanPace::Fast => 0usize,
        HumanPace::Low => 3usize,
        HumanPace::High | HumanPace::Os => 6usize,
    };
    if steps == 0 {
        return Vec::new();
    }
    let (sx, sy) = start;
    let (tx, ty) = target;
    let arc = (jitter_f64() - 0.5) * 32.0;
    let mut points = Vec::with_capacity(steps);
    for step in 1..=steps {
        let raw_t = (step as f64) / (steps as f64);
        // Smoothstep ease-in-out: 3t^2 - 2t^3
        let t = raw_t * raw_t * (3.0 - 2.0 * raw_t);
        let curve = (raw_t * std::f64::consts::PI).sin() * arc;
        let px = (sx + (tx - sx) * t + curve).max(1.0);
        let py = (sy + (ty - sy) * t - curve * 0.5).max(1.0);
        points.push((px, py));
    }
    points
}

/// Splits a single newline-free line into human-sized typing bursts while respecting UTF-8 char
/// boundaries.
fn split_typing_chunks(text: &str, min_chars: usize, max_chars: usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut chars_in_chunk = 0usize;
    let mut target_len = jitter_u64(min_chars as u64, max_chars as u64).max(1) as usize;

    for (byte_idx, ch) in text.char_indices() {
        if chars_in_chunk >= target_len {
            chunks.push(&text[start..byte_idx]);
            start = byte_idx;
            chars_in_chunk = 0;
            target_len = jitter_u64(min_chars as u64, max_chars as u64).max(1) as usize;
        }
        chars_in_chunk += 1;
        // Prefer breaking naturally right after whitespace when near target length.
        if ch == ' ' && chars_in_chunk >= min_chars {
            let end = byte_idx + ch.len_utf8();
            chunks.push(&text[start..end]);
            start = end;
            chars_in_chunk = 0;
            target_len = jitter_u64(min_chars as u64, max_chars as u64).max(1) as usize;
        }
    }
    if start < text.len() {
        chunks.push(&text[start..]);
    }
    chunks
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TypingStep<'a> {
    Text(&'a str),
    Newline,
}

/// Splits `text` into newline-free text bursts interleaved with explicit newline keystrokes.
///
/// Rich-text editors such as Gemini's Quill composer miscompute the caret offset by `-1` per
/// `\n` when `\n` arrives inside CDP `Input.insertText`, causing subsequent chunks to insert
/// ahead of stranded characters. Separating line breaks into `Shift+Enter` key events keeps
/// the caret aligned across chunks.
fn split_typing_steps(text: &str, min_chars: usize, max_chars: usize) -> Vec<TypingStep<'_>> {
    let mut steps = Vec::new();
    let mut seg_start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' || bytes[i] == b'\r' {
            if seg_start < i {
                for chunk in split_typing_chunks(&text[seg_start..i], min_chars, max_chars) {
                    steps.push(TypingStep::Text(chunk));
                }
            }
            steps.push(TypingStep::Newline);
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
            } else {
                i += 1;
            }
            seg_start = i;
        } else {
            i += 1;
        }
    }
    if seg_start < bytes.len() {
        for chunk in split_typing_chunks(&text[seg_start..], min_chars, max_chars) {
            steps.push(TypingStep::Text(chunk));
        }
    }
    steps
}

fn dispatch_shift_enter(cdp: &mut CdpClient) -> Result<(), String> {
    // Include `text`/`unmodifiedText: "\r"` on `keyDown` so plain `<textarea>` and generic
    // `contenteditable` editors also insert a newline, while Quill/ProseMirror handle
    // `Shift+Enter` (`modifiers: 8`) without submitting.
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyDown",
            "key": "Enter",
            "code": "Enter",
            "windowsVirtualKeyCode": 13,
            "modifiers": 8,
            "text": "\r",
            "unmodifiedText": "\r",
        }),
    )?;
    cdp.call(
        "Input.dispatchKeyEvent",
        json!({
            "type": "keyUp",
            "key": "Enter",
            "code": "Enter",
            "windowsVirtualKeyCode": 13,
            "modifiers": 8,
        }),
    )?;
    Ok(())
}

fn os_click_lock(port: u16) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<u16, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .entry(port)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Attempts an OS-level pointer move + left click when `pace == HumanPace::Os`.
///
/// Returns `Ok(true)` if OS-level input (`XTEST` / `SendInput` / `CGEvent`) was executed,
/// or `Ok(false)` when unavailable (e.g. headless/mock) so callers can fall back to CDP.
pub fn try_os_click(
    port: u16,
    cdp: &mut CdpClient,
    pace: HumanPace,
    start: (f64, f64),
    target: (f64, f64),
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<bool, String> {
    if !pace.uses_os_input() {
        return Ok(false);
    }
    let Some(driver) = crate::browser_surface::os_input_for_port(port) else {
        return Ok(false);
    };
    // Serialize all OS-level clicks on the same browser port (including `attach_inner` and
    // `attach_files` before `set_input_lock`) so concurrent workers cannot interleave
    // `Page.bringToFront` and shared XTEST/OS pointer events.
    let port_lock = os_click_lock(port);
    let _port_guard = port_lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = cdp.call("Page.bringToFront", json!({}));
    let origin_res = cdp.call(
        "Runtime.evaluate",
        json!({
            "expression": "(() => ({ x: window.screenX + Math.max(0, (window.outerWidth - window.innerWidth) / 2), y: window.screenY + Math.max(0, window.outerHeight - window.innerHeight), dpr: window.devicePixelRatio || 1 }))()",
            "returnByValue": true
        }),
    );
    let Some((ox, oy, dpr)) = origin_res.ok().and_then(|v| {
        let val = &v["result"]["value"];
        let x = val["x"].as_f64()?;
        let y = val["y"].as_f64()?;
        let dpr = val["dpr"].as_f64().filter(|d| *d > 0.0).unwrap_or(1.0);
        Some((x, y, dpr))
    }) else {
        // Never fall back to (0, 0), which would click Chrome's tab bar / omnibox.
        return Ok(false);
    };
    #[cfg(target_os = "windows")]
    let scale = dpr;
    #[cfg(not(target_os = "windows"))]
    let scale = {
        let _ = dpr;
        1.0
    };

    let trajectory = mouse_trajectory(start, target, pace);
    for (px, py) in trajectory {
        let sx = ((ox + px) * scale).round().clamp(0.0, i16::MAX as f64) as i16;
        let sy = ((oy + py) * scale).round().clamp(0.0, i16::MAX as f64) as i16;
        if driver.move_mouse(sx, sy).is_err() {
            return Ok(false);
        }
        sleep_checked(jitter_u64(10, 28), cancel, deadline)?;
    }

    let tx = ((ox + target.0) * scale)
        .round()
        .clamp(0.0, i16::MAX as f64) as i16;
    let ty = ((oy + target.1) * scale)
        .round()
        .clamp(0.0, i16::MAX as f64) as i16;
    sleep_checked(jitter_u64(18, 45), cancel, deadline)?;
    if driver.move_mouse(tx, ty).is_err()
        || driver
            .mouse_button(MouseButton::Left, true, tx, ty)
            .is_err()
    {
        return Ok(false);
    }
    let hold_res = sleep_checked(jitter_u64(30, 75), cancel, deadline);
    // Always release the button even on cancel/deadline so the pointer never stays stuck down.
    // Re-position right before release: XTEST ignores (x, y) on ButtonRelease, so if the
    // Browser Hub viewer forwarded a host MotionNotify during the press hold, releasing
    // without re-warping lands off-target (focusing the button via mousedown without firing click).
    let _ = driver.move_mouse(tx, ty);
    let _ = driver.mouse_button(MouseButton::Left, false, tx, ty);
    hold_res?;
    Ok(true)
}

/// Inserts `prompt` into the focused composer via CDP `Input.insertText`, emulating
/// natural typing bursts for short prompts when `pace` is `Low` or `High`.
pub fn insert_prompt_paced(
    cdp: &mut CdpClient,
    pace: HumanPace,
    prompt: &str,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<(), String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    let char_count = prompt.chars().count();

    if pace == HumanPace::Fast
        || char_count == 0
        || char_count > MAX_TYPED_PROMPT_CHARS
        || remaining < Duration::from_secs(5)
    {
        cdp.call("Input.insertText", json!({"text": prompt}))?;
        return Ok(());
    }

    let (min_chunk, max_chunk, min_ms, max_ms) = match pace {
        HumanPace::Fast => unreachable!(),
        HumanPace::Low => (8usize, 16usize, 16u64, 42u64),
        HumanPace::High | HumanPace::Os => (2usize, 5usize, 24u64, 72u64),
    };

    let steps = split_typing_steps(prompt, min_chunk, max_chunk);
    let last_idx = steps.len().saturating_sub(1);
    for (idx, step) in steps.into_iter().enumerate() {
        let natural_break = match step {
            TypingStep::Text(chunk) => {
                cdp.call("Input.insertText", json!({"text": chunk}))?;
                chunk.ends_with(' ')
            }
            TypingStep::Newline => {
                dispatch_shift_enter(cdp)?;
                true
            }
        };
        if idx < last_idx {
            let mut delay = jitter_u64(min_ms, max_ms);
            if matches!(pace, HumanPace::High | HumanPace::Os) && natural_break {
                delay = delay.saturating_add(jitter_u64(25, 75));
            }
            sleep_checked(delay, cancel, deadline)?;
        }
    }
    Ok(())
}

/// Simulates brief human file-picker selection time before `DOM.setFileInputFiles`.
pub fn pause_before_file_select(
    pace: HumanPace,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<(), String> {
    if deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(5) {
        return Ok(());
    }
    let delay = match pace {
        HumanPace::Fast => 0,
        HumanPace::Low => jitter_u64(120, 260),
        HumanPace::High | HumanPace::Os => jitter_u64(350, 750),
    };
    sleep_checked(delay, cancel, deadline)
}

fn next_turn_slots() -> &'static Mutex<HashMap<u16, Instant>> {
    static MAP: OnceLock<Mutex<HashMap<u16, Instant>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Records the timestamp of a completed prompt submission on `port`.
pub fn record_turn_submitted(port: u16) {
    if port == 0 {
        return;
    }
    let now = Instant::now();
    if let Ok(mut map) = next_turn_slots().lock() {
        let entry = map.entry(port).or_insert(now);
        if *entry < now {
            *entry = now;
        }
    }
}

/// Atomically reserves the next allowed submission slot on `port` so concurrent workers
/// cannot both pass the cooldown check and burst-submit back-to-back.
pub fn wait_turn_cooldown(
    port: u16,
    pace: HumanPace,
    cancel: &CancelToken,
    deadline: Instant,
) -> Result<(), String> {
    if port == 0
        || pace == HumanPace::Fast
        || deadline.saturating_duration_since(Instant::now()) < Duration::from_secs(15)
    {
        return Ok(());
    }
    let min_gap = match pace {
        HumanPace::Fast => return Ok(()),
        HumanPace::Low => Duration::from_millis(jitter_u64(1200, 2000)),
        HumanPace::High | HumanPace::Os => Duration::from_millis(jitter_u64(3000, 5500)),
    };
    let wait_until = {
        let Ok(mut map) = next_turn_slots().lock() else {
            return Ok(());
        };
        let now = Instant::now();
        let Some(&prev) = map.get(&port) else {
            map.insert(port, now);
            return Ok(());
        };
        let target = prev + min_gap;
        if target <= now {
            map.insert(port, now);
            return Ok(());
        }
        map.insert(port, target);
        target
    };
    let now = Instant::now();
    if wait_until > now {
        let wait_ms = (wait_until - now).as_millis() as u64;
        sleep_checked(wait_ms, cancel, deadline)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mouse_trajectory_scales_with_pace_and_ends_near_target() {
        assert!(mouse_trajectory((10.0, 10.0), (200.0, 200.0), HumanPace::Fast).is_empty());

        let low = mouse_trajectory((10.0, 10.0), (200.0, 300.0), HumanPace::Low);
        assert_eq!(low.len(), 3);
        let (lx, ly) = *low.last().unwrap();
        assert!((lx - 200.0).abs() < 1e-6 && (ly - 300.0).abs() < 1e-6);

        let high = mouse_trajectory((10.0, 10.0), (200.0, 300.0), HumanPace::High);
        assert_eq!(high.len(), 6);
        let (hx, hy) = *high.last().unwrap();
        assert!((hx - 200.0).abs() < 1e-6 && (hy - 300.0).abs() < 1e-6);
    }

    #[test]
    fn split_typing_chunks_preserves_utf8_and_exact_content() {
        let text = "안녕하세요! Hello world Step 8 tool results 확인합니다.";
        let chunks = split_typing_chunks(text, 2, 5);
        assert!(chunks.len() > 4);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn split_typing_steps_separates_newlines_and_preserves_utf8() {
        for (input, expected) in [
            (
                "[USER_MESSAGE]\nretry\n\nContinue in this conversation.",
                "[USER_MESSAGE]\nretry\n\nContinue in this conversation.",
            ),
            (
                "\n안녕하세요!\r\n줄바꿈\r확인\n\n",
                "\n안녕하세요!\n줄바꿈\n확인\n\n",
            ),
            ("\n\n", "\n\n"),
            ("", ""),
        ] {
            let steps = split_typing_steps(input, 2, 5);
            let mut reconstructed = String::new();
            for step in &steps {
                match step {
                    TypingStep::Text(chunk) => {
                        assert!(!chunk.is_empty());
                        assert!(!chunk.contains('\n') && !chunk.contains('\r'));
                        reconstructed.push_str(chunk);
                    }
                    TypingStep::Newline => reconstructed.push('\n'),
                }
            }
            assert_eq!(reconstructed, expected);
        }
    }

    #[test]
    fn insert_prompt_paced_dispatches_shift_enter_for_newlines_and_keeps_chunks_newline_free() {
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let recorded = calls.clone();
        let server = crate::gemini::mock_cdp::MockCdpServer::start_results(
            1,
            Duration::from_secs(5),
            move |request, _| {
                let method = request["method"].as_str().unwrap_or("").to_owned();
                let params = request["params"].clone();
                recorded.lock().unwrap().push((method, params));
                json!({})
            },
        );
        let mut cdp = CdpClient::connect(server.port, "/devtools/page/test").unwrap();
        let prompt = "[USER_MESSAGE]\nretry\n\nContinue";
        let cancel = CancelToken::new();
        let deadline = Instant::now() + Duration::from_secs(15);

        insert_prompt_paced(&mut cdp, HumanPace::Os, prompt, &cancel, deadline).unwrap();
        drop(cdp);
        server.join();

        let calls = calls.lock().unwrap();
        let mut rebuilt = String::new();
        let mut shift_enters = 0usize;
        let mut i = 0usize;
        while i < calls.len() {
            let (method, params) = &calls[i];
            match method.as_str() {
                "Input.insertText" => {
                    let chunk = params["text"].as_str().unwrap();
                    assert!(
                        !chunk.contains('\n') && !chunk.contains('\r'),
                        "paced Input.insertText chunk must not contain newlines: {chunk:?}"
                    );
                    rebuilt.push_str(chunk);
                    i += 1;
                }
                "Input.dispatchKeyEvent" => {
                    assert_eq!(params["type"], "keyDown");
                    assert_eq!(params["key"], "Enter");
                    assert_eq!(params["code"], "Enter");
                    assert_eq!(params["windowsVirtualKeyCode"], 13);
                    assert_eq!(params["modifiers"], 8);
                    assert_eq!(params["text"], "\r");
                    assert_eq!(params["unmodifiedText"], "\r");

                    let (up_method, up_params) = &calls[i + 1];
                    assert_eq!(up_method, "Input.dispatchKeyEvent");
                    assert_eq!(up_params["type"], "keyUp");
                    assert_eq!(up_params["key"], "Enter");
                    assert_eq!(up_params["code"], "Enter");
                    assert_eq!(up_params["windowsVirtualKeyCode"], 13);
                    assert_eq!(up_params["modifiers"], 8);

                    rebuilt.push('\n');
                    shift_enters += 1;
                    i += 2;
                }
                other => panic!("unexpected CDP method: {other}"),
            }
        }
        assert_eq!(shift_enters, 3);
        assert_eq!(rebuilt, prompt);
    }

    #[test]
    fn insert_prompt_paced_fast_uses_single_insert_text() {
        use std::sync::{Arc, Mutex};

        let calls = Arc::new(Mutex::new(Vec::<(String, serde_json::Value)>::new()));
        let recorded = calls.clone();
        let server = crate::gemini::mock_cdp::MockCdpServer::start_results(
            1,
            Duration::from_secs(5),
            move |request, _| {
                let method = request["method"].as_str().unwrap_or("").to_owned();
                let params = request["params"].clone();
                recorded.lock().unwrap().push((method, params));
                json!({})
            },
        );
        let mut cdp = CdpClient::connect(server.port, "/devtools/page/test").unwrap();
        let prompt = "[USER_MESSAGE]\nretry\n\nContinue";
        let cancel = CancelToken::new();
        let deadline = Instant::now() + Duration::from_secs(15);

        insert_prompt_paced(&mut cdp, HumanPace::Fast, prompt, &cancel, deadline).unwrap();
        drop(cdp);
        server.join();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "Input.insertText");
        assert_eq!(calls[0].1["text"], prompt);
    }
}
