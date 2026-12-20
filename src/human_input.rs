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

use std::borrow::Cow;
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

/// Normalizes CRLF (`\r\n`) and standalone CR (`\r`) line endings to LF (`\n`).
///
/// Rich-text `contenteditable` editors normalize line breaks on insertion, so normalizing before
/// `Input.insertText` keeps single-shot paste behavior aligned with paced typing (`Shift+Enter`).
pub fn normalize_prompt_newlines(prompt: &str) -> Cow<'_, str> {
    if !prompt.contains('\r') {
        return Cow::Borrowed(prompt);
    }
    let mut out = String::with_capacity(prompt.len());
    let mut chars = prompt.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(ch);
        }
    }
    Cow::Owned(out)
}

fn is_invisible_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}' // ZERO WIDTH SPACE
        | '\u{200C}' // ZERO WIDTH NON-JOINER
        | '\u{200D}' // ZERO WIDTH JOINER
        | '\u{2060}' // WORD JOINER
        | '\u{FEFF}' // ZERO WIDTH NO-BREAK SPACE / BOM
        | '\u{00AD}' // SOFT HYPHEN
    )
}

fn normalize_for_verification(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if is_invisible_format_char(ch) {
            continue;
        }
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn canonicalize_smart_punctuation(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        match ch {
            '“' | '”' => out.push('"'),
            '‘' | '’' => out.push('\''),
            '—' | '–' => out.push_str("--"),
            '…' => out.push_str("..."),
            _ => out.push(ch),
        }
    }
    out
}

fn strip_line_markdown_prefix(line: &str) -> &str {
    let mut s = line.trim_start();
    loop {
        let next = if let Some(rest) = s.strip_prefix('>') {
            Some(rest.trim_start())
        } else if s.starts_with('#') {
            let hashes = s.bytes().take_while(|&b| b == b'#').count();
            let rest = &s[hashes..];
            if (1..=6).contains(&hashes) && rest.starts_with(char::is_whitespace) {
                Some(rest.trim_start())
            } else {
                None
            }
        } else {
            let mut chars = s.chars();
            match chars.next() {
                Some('-' | '*' | '+' | '•') => {
                    let rest = chars.as_str();
                    if rest.starts_with(char::is_whitespace) {
                        Some(rest.trim_start())
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        match next {
            // Never strip a prefix if nothing remains (e.g. standalone `>` or `- `).
            Some(candidate) if !candidate.is_empty() => s = candidate,
            _ => break,
        }
    }
    s
}

fn strip_inline_markdown_slice(chars: &[char], out: &mut String) {
    let len = chars.len();
    let mut i = 0usize;
    while i < len {
        let ch = chars[i];
        // Inline code span: `code` (leave fenced runs like ``` untouched).
        if ch == '`' {
            if chars.get(i + 1) == Some(&'`') {
                while i < len && chars[i] == '`' {
                    out.push('`');
                    i += 1;
                }
                continue;
            }
            if let Some(rel) = chars[i + 1..].iter().position(|&c| c == '`') {
                if rel > 0 {
                    for &inner in &chars[i + 1..i + 1 + rel] {
                        out.push(inner);
                    }
                    i += rel + 2;
                    continue;
                }
            }
        }

        // Paired double delimiters: **bold** and ~~strike~~.
        if (ch == '*' || ch == '~')
            && chars.get(i + 1) == Some(&ch)
            && i + 2 < len
            && !chars[i + 2].is_whitespace()
        {
            let mut found = None;
            let mut j = i + 3;
            while j + 1 < len {
                if chars[j] == ch
                    && chars[j + 1] == ch
                    && !chars[j - 1].is_whitespace()
                    && chars.get(j + 2) != Some(&ch)
                    && chars[i + 2..j].iter().any(|&c| c != ch)
                {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(close) = found {
                strip_inline_markdown_slice(&chars[i + 2..close], out);
                i = close + 2;
                continue;
            }
        }

        // Paired single delimiters: *italic* and _italic_.
        // Underscore requires non-alphanumeric boundaries on both sides (preserves `foo_bar_baz`).
        // Asterisk skips infix multiplication like `2*3*4` or `a*b*c`.
        if (ch == '*' || ch == '_')
            && chars.get(i + 1) != Some(&ch)
            && i + 1 < len
            && !chars[i + 1].is_whitespace()
        {
            let prev_is_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            if ch == '_' && prev_is_alnum {
                out.push(ch);
                i += 1;
                continue;
            }
            let mut found = None;
            let mut j = i + 2;
            while j < len {
                if chars[j] == ch
                    && !chars[j - 1].is_whitespace()
                    && chars.get(j + 1) != Some(&ch)
                    && chars[i + 1..j].iter().any(|&c| c != ch)
                {
                    let next_is_alnum = j + 1 < len && chars[j + 1].is_alphanumeric();
                    let blocked_by_word_boundary = (ch == '_' && next_is_alnum)
                        || (ch == '*' && prev_is_alnum && next_is_alnum);
                    if !blocked_by_word_boundary {
                        found = Some(j);
                        break;
                    }
                }
                j += 1;
            }
            if let Some(close) = found {
                strip_inline_markdown_slice(&chars[i + 1..close], out);
                i = close + 1;
                continue;
            }
        }

        out.push(ch);
        i += 1;
    }
}

fn parse_opening_code_fence(trimmed_line: &str) -> Option<usize> {
    let ticks = trimmed_line.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    let info = trimmed_line[ticks..].trim();
    if info.is_empty()
        || info
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.' | '#'))
    {
        Some(ticks)
    } else {
        None
    }
}

fn is_closing_code_fence(trimmed_line: &str, min_ticks: usize) -> bool {
    let ticks = trimmed_line.bytes().take_while(|&b| b == b'`').count();
    ticks >= min_ticks && trimmed_line[ticks..].trim().is_empty()
}

/// Identifies opening and closing delimiter line indices of complete, paired fenced
/// code blocks (```` ```lang ... ``` ````), recursing into nested blocks (e.g. a 3-tick
/// block inside a 4-tick wrapper) so normalization is idempotent even if the browser
/// strips only the outer fence wrapper. Unclosed fences are intentionally NOT marked so
/// truncated prompts remain rejected.
fn paired_code_fence_lines(lines: &[String]) -> Vec<bool> {
    let mut skip = vec![false; lines.len()];
    mark_paired_code_fence_lines(lines, &mut skip);
    skip
}

fn mark_paired_code_fence_lines(lines: &[String], skip: &mut [bool]) {
    let mut i = 0usize;
    while i < lines.len() {
        if let Some(open_ticks) = parse_opening_code_fence(lines[i].trim()) {
            if let Some(close_idx) =
                ((i + 1)..lines.len()).find(|&j| is_closing_code_fence(lines[j].trim(), open_ticks))
            {
                skip[i] = true;
                skip[close_idx] = true;
                if close_idx > i + 1 {
                    mark_paired_code_fence_lines(
                        &lines[i + 1..close_idx],
                        &mut skip[i + 1..close_idx],
                    );
                }
                i = close_idx + 1;
                continue;
            }
        }
        i += 1;
    }
}

/// Normalizes only concrete rich-text transformations that `contenteditable` editors
/// (ProseMirror, Lexical, Quill) apply on insertion, while preserving word boundaries,
/// operators, identifiers, emojis, and arbitrary symbols:
/// - Smart typography (`“”` -> `"`, `‘’` -> `'`, `—`/`–` -> `--`, `…` -> `...`)
/// - Paired multi-line fenced code block delimiters (```` ```lang ... ``` ```` -> `<pre><code>`)
/// - Line-start Markdown block prefixes (`# `, `> `, `- `, `* `, `+ `, `• `)
/// - Paired inline Markdown wrappers (`**...**`, `~~...~~`, `` `...` ``, `*...*`, `_..._`)
fn normalize_rich_text(text: &str) -> String {
    let cleaned_lines = normalize_prompt_newlines(text);
    let no_invisible_lines: Vec<String> = cleaned_lines
        .split('\n')
        .map(|raw_line| {
            raw_line
                .chars()
                .filter(|&ch| !is_invisible_format_char(ch))
                .collect()
        })
        .collect();
    let skip_fence = paired_code_fence_lines(&no_invisible_lines);
    let mut rich = String::with_capacity(cleaned_lines.len());
    for (idx, line) in no_invisible_lines.iter().enumerate() {
        if skip_fence[idx] {
            continue;
        }
        if !rich.is_empty() {
            rich.push('\n');
        }
        let smart = canonicalize_smart_punctuation(line);
        let stripped_prefix = strip_line_markdown_prefix(&smart);
        let line_chars: Vec<char> = stripped_prefix.chars().collect();
        strip_inline_markdown_slice(&line_chars, &mut rich);
    }
    normalize_for_verification(&rich)
}

fn first_mismatch_char_index(a: &[char], b: &[char]) -> usize {
    a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count()
}

fn snippet_around(chars: &[char], idx: usize, radius: usize) -> String {
    let start = idx.saturating_sub(radius);
    let end = (idx + radius).min(chars.len());
    let mut out = String::new();
    if start > 0 {
        out.push('…');
    }
    for &ch in &chars[start..end] {
        out.push(ch);
    }
    if end < chars.len() {
        out.push('…');
    }
    out
}

fn format_char_codes(chars: &[char], idx: usize, count: usize) -> String {
    if idx >= chars.len() {
        return "eof".to_owned();
    }
    chars[idx..]
        .iter()
        .take(count)
        .map(|&ch| {
            let code = ch as u32;
            format!("U+{code:04X}({code})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Verifies that the text read back from the browser composer (`actual`) faithfully matches
/// `expected`, returning a remote-debuggable diagnostic error on mismatch.
///
/// Verification uses two strict, content-preserving stages (never a length tolerance):
/// 1. **Normalized exact match**: strips zero-width/invisible format characters and collapses all
///    Unicode whitespace and line breaks (`\r\n`, `\r`, `\u{00A0}`, `\t`, etc.) into single spaces.
/// 2. **Rich-text formatting match**: normalizes only concrete `contenteditable` transforms (smart
///    punctuation, line-start Markdown block markers, and paired inline Markdown wrappers) while
///    preserving whitespace boundaries, code operators, identifiers, emojis, and symbols.
pub fn verify_inserted_prompt(
    expected: &str,
    actual: &str,
    editor_found: bool,
) -> Result<(), String> {
    let norm_expected = normalize_for_verification(expected);
    let norm_actual = normalize_for_verification(actual);
    if editor_found && norm_expected == norm_actual {
        return Ok(());
    }

    let rich_expected = normalize_rich_text(expected);
    let rich_actual = normalize_rich_text(actual);
    if editor_found && rich_expected == rich_actual {
        return Ok(());
    }

    let exp_chars: Vec<char> = norm_expected.chars().collect();
    let act_chars: Vec<char> = norm_actual.chars().collect();
    let norm_diff = first_mismatch_char_index(&exp_chars, &act_chars);

    let rich_exp_chars: Vec<char> = rich_expected.chars().collect();
    let rich_act_chars: Vec<char> = rich_actual.chars().collect();
    let rich_diff = first_mismatch_char_index(&rich_exp_chars, &rich_act_chars);

    let (basis, cmp_exp, cmp_act, diff_index) = if !act_chars.is_empty() && rich_diff > norm_diff {
        ("rich_text", rich_exp_chars, rich_act_chars, rich_diff)
    } else {
        ("normalized", exp_chars, act_chars, norm_diff)
    };

    let editor_note = if editor_found {
        ""
    } else {
        "editor_found=false; "
    };
    let exp_snippet = snippet_around(&cmp_exp, diff_index, 16);
    let act_snippet = snippet_around(&cmp_act, diff_index, 16);
    let exp_codes = format_char_codes(&cmp_exp, diff_index, 4);
    let act_codes = format_char_codes(&cmp_act, diff_index, 4);

    Err(format!(
        "UI contract changed: inserted prompt differs (expected {} chars, observed {}; {editor_note}norm={} vs {}; diff at index {diff_index} [{basis}]: expected={exp_snippet:?} [codes: {exp_codes}], actual={act_snippet:?} [codes: {act_codes}])",
        expected.chars().count(),
        actual.chars().count(),
        norm_expected.chars().count(),
        norm_actual.chars().count(),
    ))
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
    let normalized = normalize_prompt_newlines(prompt);
    let prompt = normalized.as_ref();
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

    #[test]
    fn normalize_prompt_newlines_handles_crlf_cr_and_borrows_clean_text() {
        assert!(matches!(
            normalize_prompt_newlines("plain\nmultiline\ntext"),
            Cow::Borrowed("plain\nmultiline\ntext")
        ));
        assert_eq!(
            normalize_prompt_newlines("line1\r\nline2\rline3\r\n\r\nend\r"),
            "line1\nline2\nline3\n\nend\n"
        );
    }

    #[test]
    fn insert_prompt_paced_normalizes_crlf_and_cr_in_single_insert_text_paths() {
        use std::sync::{Arc, Mutex};

        for (pace, prompt, expected) in [
            (
                HumanPace::Fast,
                "Line 1\r\nLine 2\rLine 3",
                "Line 1\nLine 2\nLine 3",
            ),
            (
                HumanPace::Os,
                &format!(
                    "{}\r\n{}\r{}",
                    "a".repeat(140),
                    "b".repeat(140),
                    "c".repeat(40)
                ),
                &format!(
                    "{}\n{}\n{}",
                    "a".repeat(140),
                    "b".repeat(140),
                    "c".repeat(40)
                ),
            ),
        ] {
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
            let cancel = CancelToken::new();
            let deadline = Instant::now() + Duration::from_secs(15);

            insert_prompt_paced(&mut cdp, pace, prompt, &cancel, deadline).unwrap();
            drop(cdp);
            server.join();

            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].0, "Input.insertText");
            assert_eq!(calls[0].1["text"], expected);
        }
    }

    #[test]
    fn verify_inserted_prompt_accepts_contenteditable_normalizations() {
        for (name, expected, actual) in [
            ("exact", "Hello world", "Hello world"),
            (
                "crlf_and_cr",
                "Line 1\r\nLine 2\rLine 3",
                "Line 1\nLine 2\nLine 3",
            ),
            (
                "unicode_whitespace",
                "  foo   bar\n\n\tbaz\u{3000}qux  ",
                "foo\u{00A0}bar\nbaz qux",
            ),
            (
                "zero_width",
                "Hello\u{200B} world",
                "\u{200B}Hello\u{FEFF} world\u{2060}\u{00AD}",
            ),
            (
                "markdown_and_smart_punct",
                "Check **bold**, *italic*, _em_, `code_x`, ~~del~~ -- don't say \"hello\"...\n- item 1\n> quote\n## Title",
                "Check bold, italic, em, code_x, del — don’t say “hello”…\nitem 1\nquote\nTitle",
            ),
            (
                "identifiers_and_math_preserved_alongside_emphasis",
                "Use _em_ on foo_bar_baz and 2*3*4",
                "Use em on foo_bar_baz and 2*3*4",
            ),
            ("symbol_only_match", "  ???\r\n---  ", "???\u{00A0}\n---"),
            ("emoji_only_match", "🚀🔥", "🚀🔥"),
            ("both_empty", "   \r\n", ""),
        ] {
            verify_inserted_prompt(expected, actual, true)
                .unwrap_or_else(|err| panic!("case {name} should pass: {err}"));
        }
    }

    #[test]
    fn verify_inserted_prompt_rejects_mismatches_with_diagnostics() {
        // 1. Same-length content substitution (abc vs CCC)
        let err = verify_inserted_prompt("abc", "CCC", true).unwrap_err();
        assert!(
            err.contains("UI contract changed: inserted prompt differs"),
            "{err}"
        );
        assert!(err.contains("expected 3 chars, observed 3"), "{err}");
        assert!(err.contains("norm=3 vs 3"), "{err}");
        assert!(err.contains("diff at index 0 [normalized]"), "{err}");
        assert!(
            err.contains("expected=\"abc\" [codes: U+0061(97), U+0062(98), U+0063(99)]"),
            "{err}"
        );
        assert!(
            err.contains("actual=\"CCC\" [codes: U+0043(67), U+0043(67), U+0043(67)]"),
            "{err}"
        );

        // 2. Empty actual & missing editor
        let err = verify_inserted_prompt("Hello world", "", false).unwrap_err();
        assert!(err.contains("editor_found=false"), "{err}");
        assert!(err.contains("diff at index 0 [normalized]"), "{err}");
        assert!(err.contains("actual=\"\" [codes: eof]"), "{err}");

        // 3. Single-char truncation
        let err = verify_inserted_prompt("Hello world", "Hello worl", true).unwrap_err();
        assert!(err.contains("diff at index 10 [normalized]"), "{err}");
        assert!(err.contains("U+0064(100)"), "{err}");
        assert!(err.contains("[codes: eof]"), "{err}");

        // 4. Large truncation (600 -> 100)
        let prefix = "x".repeat(100);
        let expected = format!("{prefix}{}", "y".repeat(500));
        let err = verify_inserted_prompt(&expected, &prefix, true).unwrap_err();
        assert!(err.contains("expected 600 chars, observed 100"), "{err}");
        assert!(err.contains("diff at index 100 [normalized]"), "{err}");
        assert!(err.contains("expected=\"…"), "{err}");

        // 5. Caret scramble (including punctuation-ended line where alnum order is unchanged)
        for (expected, actual) in [
            (
                "[USER_MESSAGE]\nretry\n\nContinue",
                "[USER_MESSAGretryContinueE]",
            ),
            ("[USER_MESSAGE]\nretry", "[USER_MESSAGEretry]"),
        ] {
            let err = verify_inserted_prompt(expected, actual, true).unwrap_err();
            assert!(err.contains("diff at index"), "{expected:?} -> {err}");
        }

        // 6. Whitespace/newline boundary loss, code/math/identifier/emoji/symbol corruption
        for (name, expected, actual) in [
            ("newline_lost", "foo\nbar", "foobar"),
            ("space_lost", "a b", "ab"),
            ("operator_changed", "x != y", "x == y"),
            ("negative_sign_lost", "return -1", "return 1"),
            ("decimal_point_lost", "1.0", "10"),
            ("underscore_lost", "a_b", "ab"),
            ("snake_case_stripped", "foo_bar_baz", "foobarbaz"),
            ("infix_multiply_stripped", "2*3*4", "234"),
            ("preprocessor_hash_stripped", "#define FOO", "define FOO"),
            ("emoji_dropped", "hello 🚀", "hello"),
            ("garbage_symbols_injected", "a + b", "a ??? b"),
            ("unclosed_markdown_dropped", "**bold", "bold"),
        ] {
            assert!(
                verify_inserted_prompt(expected, actual, true).is_err(),
                "case {name} ({expected:?} vs {actual:?}) must be rejected"
            );
        }

        // 7. Korean substitution
        let err = verify_inserted_prompt("안녕하세요", "안녕하세오", true).unwrap_err();
        assert!(err.contains("diff at index 4 [normalized]"), "{err}");
        assert!(err.contains("U+C694(50836)"), "{err}");
        assert!(err.contains("U+C624(50724)"), "{err}");

        // 8. Markdown prefix followed by real mismatch -> switches to rich_text basis at 'f' vs 'b'
        let err =
            verify_inserted_prompt("**Hello** world foo", "Hello world bar", true).unwrap_err();
        assert!(err.contains("diff at index 12 [rich_text]"), "{err}");
        assert!(err.contains("expected=\"Hello world foo\""), "{err}");
        assert!(err.contains("actual=\"Hello world bar\""), "{err}");
        assert!(err.contains("U+0066(102)"), "{err}");
        assert!(err.contains("U+0062(98)"), "{err}");

        // 9. Symbol-only empty & mismatch
        assert!(verify_inserted_prompt("???", "", true).is_err());
        let err = verify_inserted_prompt("???", "!!!", true).unwrap_err();
        assert!(err.contains("diff at index 0 [normalized]"), "{err}");
        assert!(err.contains("U+003F(63)"), "{err}");
        assert!(err.contains("U+0021(33)"), "{err}");

        // 10. Emoji mismatch reports full Unicode code point at index 0
        let err = verify_inserted_prompt("🚀", "🔥", true).unwrap_err();
        assert!(err.contains("diff at index 0 [normalized]"), "{err}");
        assert!(err.contains("expected=\"🚀\""), "{err}");
        assert!(err.contains("actual=\"🔥\""), "{err}");
        assert!(err.contains("U+1F680(128640)"), "{err}");
        assert!(err.contains("U+1F525(128293)"), "{err}");

        // 11. Whitespace/ZWSP-only actual when expected has content
        let err = verify_inserted_prompt("abc", "   \u{200B}", true).unwrap_err();
        assert!(err.contains("norm=3 vs 0"), "{err}");
        assert!(err.contains("actual=\"\" [codes: eof]"), "{err}");

        // 12. Missing editor fails even if expected is empty
        let err = verify_inserted_prompt("", "", false).unwrap_err();
        assert!(err.contains("editor_found=false"), "{err}");
    }

    #[test]
    fn verify_inserted_prompt_handles_paired_fenced_code_blocks_and_full_initial_prompt() {
        // 1. Paired multi-line fenced code block converted to `<pre><code>` (fences dropped) passes.
        let fenced = "Example:\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\"}}]}\n```\nDone.";
        let rendered_code_node =
            "Example:\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"src/main.rs\"}}]}\nDone.";
        verify_inserted_prompt(fenced, rendered_code_node, true)
            .expect("paired code fence converted to rich code block must pass");

        // 2. Unclosed fence dropped is STILL rejected (prevents silently accepting truncation).
        let unclosed = "Example:\n```json\n{\"tool_calls\": []}";
        let dropped_open = "Example:\n{\"tool_calls\": []}";
        assert!(
            verify_inserted_prompt(unclosed, dropped_open, true).is_err(),
            "unclosed code fence must not be stripped"
        );

        // 3. Truncated JSON inside a paired code block is STILL rejected.
        let truncated_body = "Example:\n{\"tool_calls\": [{\"tool\": \"read_file\"}]}\nDone.";
        assert!(
            verify_inserted_prompt(fenced, truncated_body, true).is_err(),
            "corrupted code block body must be rejected"
        );

        // 4. Nested code fences (4-tick wrapper containing 3-tick block) + inline backticks:
        //    idempotent whether the browser strips only the outer 4-tick fence or both fences.
        let nested = "Run `read_file` with:\n````markdown\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a.rs\"}}]}\n```\n````\nThen check `src/main.rs`.";
        let outer_stripped_only = "Run read_file with:\n```json\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a.rs\"}}]}\n```\nThen check src/main.rs.";
        let both_stripped = "Run read_file with:\n{\"tool_calls\": [{\"tool\": \"read_file\", \"args\": {\"path\": \"a.rs\"}}]}\nThen check src/main.rs.";
        verify_inserted_prompt(nested, outer_stripped_only, true)
            .expect("outer-only stripped nested code fence must pass");
        verify_inserted_prompt(nested, both_stripped, true)
            .expect("fully stripped nested code fence must pass");
        let corrupted_nested =
            "Run read_file with:\n```json\n{\"tool_calls\": []}\n```\nThen check src/main.rs.";
        assert!(
            verify_inserted_prompt(nested, corrupted_nested, true).is_err(),
            "corrupted inner body of nested code fence must fail"
        );
        let unclosed_outer = "````markdown\n```json\n{\"a\": 1}\n```";
        assert!(
            verify_inserted_prompt(unclosed_outer, "```json\n{\"a\": 1}\n```", true).is_err(),
            "dropping an unclosed 4-tick outer fence must fail"
        );

        // 5. Real `CodingAgent::build_initial_prompt` passes verbatim and after simulated
        //    Lexical/Quill conversions (bullets -> <ul><li>, smart dashes/quotes, paired fences -> <pre><code>).
        let cfg = crate::agent::AgentConfig {
            is_web_provider: true,
            ..Default::default()
        };
        struct NoopBackend;
        impl crate::agent::AgentBackend for NoopBackend {
            fn ask_step(
                &mut self,
                _: &str,
                _: bool,
                _: &mut dyn FnMut(&str),
            ) -> Result<String, String> {
                Ok(String::new())
            }
        }
        let agent = crate::agent::CodingAgent::new(NoopBackend, cfg);
        let initial = agent.build_initial_prompt("Check files and fetch https://example.com");

        verify_inserted_prompt(&initial, &initial, true)
            .expect("verbatim initial prompt must pass");

        let simulated_lexical = initial
            .lines()
            .filter(|line| {
                let t = line.trim();
                t != "```json" && t != "```"
            })
            .map(|line| {
                let stripped = line.strip_prefix("- ").unwrap_or(line);
                stripped.replace('—', "--").replace('"', "“")
            })
            .collect::<Vec<_>>()
            .join("\n");
        verify_inserted_prompt(&initial, &simulated_lexical, true)
            .expect("rich-text converted initial prompt must pass");

        let truncated_initial = &initial[..initial.len() - 10];
        assert!(
            verify_inserted_prompt(&initial, truncated_initial, true).is_err(),
            "truncated initial prompt must fail verification"
        );
    }
}
