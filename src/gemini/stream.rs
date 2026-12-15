use super::GeminiTab;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamUpdate<'a> {
    Delta(&'a str),
    Thinking { summary: &'a str, elapsed_secs: u64 },
    Answering { chars: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ObservedStreamUpdate {
    Thinking { summary: String, elapsed_secs: u64 },
    Answering { chars: usize },
}

pub struct AskResult {
    pub response: String,
    pub model: Option<String>,
    pub chat_url: String,
}

pub(crate) struct StreamWaitTracker {
    idle_window: Duration,
    wait_start: Instant,
    hard_cap: Instant,
    last_thinking_text: String,
    last_thinking_len: u64,
    reported_thinking: bool,
    last_thinking_emit: Option<Instant>,
    last_text_change: Option<Instant>,
    reported_answering: bool,
}

impl StreamWaitTracker {
    pub(crate) fn new(idle_window: Duration, now: Instant) -> Self {
        let idle_window = idle_window.max(Duration::from_secs(1));
        let cap_secs = crate::domain::max_turn_timeout_secs(idle_window.as_secs().max(1));
        Self {
            idle_window,
            wait_start: now,
            hard_cap: now + Duration::from_secs(cap_secs),
            last_thinking_text: String::new(),
            last_thinking_len: 0,
            reported_thinking: false,
            last_thinking_emit: None,
            last_text_change: None,
            reported_answering: false,
        }
    }

    pub(crate) fn observe(
        &mut self,
        state: &Value,
        initial_resp_count: u64,
        text_changed: bool,
        now: Instant,
        deadline: &mut Instant,
    ) -> Option<ObservedStreamUpdate> {
        let resp_count = state["respCount"].as_u64().unwrap_or(0);
        let text = if resp_count > initial_resp_count {
            state["text"].as_str().unwrap_or("")
        } else {
            ""
        };
        let has_stop = state["hasStop"] == true;
        let aria_busy = state["ariaBusy"] == "true";
        let stale_prev_resp = resp_count <= initial_resp_count && state["hasActionBar"] == true;
        let is_thinking = !stale_prev_resp && state["thinking"] == true;
        let thinking_text = if stale_prev_resp {
            ""
        } else {
            state["thinkingText"].as_str().unwrap_or("").trim()
        };
        let thinking_len = if stale_prev_resp {
            0
        } else {
            state["thinkingLen"].as_u64().unwrap_or(0)
        };
        let summary_text = if thinking_text.is_empty() && (is_thinking || has_stop || aria_busy) {
            "Thinking..."
        } else {
            thinking_text
        };

        let thinking_changed = thinking_len > self.last_thinking_len
            || (!summary_text.is_empty() && summary_text != self.last_thinking_text);
        if thinking_len > self.last_thinking_len {
            self.last_thinking_len = thinking_len;
        }
        if !summary_text.is_empty() && summary_text != self.last_thinking_text {
            self.last_thinking_text = summary_text.to_owned();
        }

        let is_active = has_stop || aria_busy || is_thinking || text_changed || thinking_changed;
        if is_active {
            let extended = (now + self.idle_window).min(self.hard_cap);
            if extended > *deadline {
                *deadline = extended;
            }
        }

        if text_changed {
            self.last_text_change = Some(now);
        }

        if !text.is_empty() && (!is_thinking || text_changed) {
            if !self.reported_answering {
                self.reported_answering = true;
                return Some(ObservedStreamUpdate::Answering {
                    chars: text.chars().count(),
                });
            }
            return None;
        }

        if is_thinking || has_stop || aria_busy || thinking_changed {
            if self.reported_answering {
                let text_stalled = self
                    .last_text_change
                    .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(1));
                if !(is_thinking && (thinking_changed || text_stalled)) {
                    return None;
                }
            }
            let resumed_thinking = self.reported_answering && is_thinking;
            if resumed_thinking {
                self.last_thinking_len = thinking_len;
            }
            let throttled_change = thinking_changed
                && self
                    .last_thinking_emit
                    .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(300));
            let heartbeat = self
                .last_thinking_emit
                .is_some_and(|t| now.saturating_duration_since(t) >= Duration::from_secs(10));
            if !self.reported_thinking || resumed_thinking || throttled_change || heartbeat {
                self.reported_thinking = true;
                self.reported_answering = false;
                self.last_thinking_emit = Some(now);
                let elapsed_secs = now.saturating_duration_since(self.wait_start).as_secs();
                let summary = if summary_text.is_empty() {
                    "Thinking...".to_owned()
                } else {
                    summary_text.to_owned()
                };
                return Some(ObservedStreamUpdate::Thinking {
                    summary,
                    elapsed_secs,
                });
            }
        }
        None
    }
}

const ACTION_BAR_SETTLE_MS: u64 = 500;
const IDLE_FALLBACK_SETTLE_SECS: u64 = 6;

fn unclosed_cite_start(line: &str) -> Option<usize> {
    let start = line.rfind('[')?;
    let rest = &line[start + 1..];
    if rest.len() < 5 {
        return b"cite:"[..rest.len()]
            .eq_ignore_ascii_case(rest.as_bytes())
            .then_some(start);
    }
    if !rest.as_bytes()[..5].eq_ignore_ascii_case(b"cite:") {
        return None;
    }
    rest[5..]
        .bytes()
        .all(|b| b.is_ascii_digit() || matches!(b, b' ' | b',' | b'\t'))
        .then_some(start)
}

/// Compute the safe byte end of `text` that can be streamed right now.
///
/// Streams single paragraphs and in-progress lines immediately while holding back synthetic
/// trailing closing syntax emitted by `extract-response.js` for still-streaming DOM nodes:
/// - code block closing fence (`\n````)
/// - incomplete trailing Markdown table row (`| ...`)
/// - trailing inline link target (`](http://...)` / `](https://...)`)
/// - incomplete trailing Gemini citation marker (`[cite: 7, `)
/// - trailing inline formatting closers (`**`, `*`, `` ` ``)
pub(crate) fn safe_stream_end(text: &str, finished: bool) -> usize {
    if finished {
        return text.len();
    }
    let mut slice = text;
    loop {
        let before = slice.len();
        if let Some(prefix) = slice.strip_suffix("\n```") {
            slice = prefix;
        } else if let Some(prefix) = slice.strip_suffix("**") {
            slice = prefix;
        } else if let Some(prefix) = slice.strip_suffix('*') {
            slice = prefix;
        } else if let Some(prefix) = slice.strip_suffix('`') {
            slice = prefix;
        } else if slice.ends_with(')') {
            let line_start = slice.rfind('\n').map_or(0, |i| i + 1);
            let last_line = &slice[line_start..];
            if let Some(rel) = last_line
                .rfind("](http://")
                .or_else(|| last_line.rfind("](https://"))
            {
                slice = &slice[..line_start + rel];
            }
        } else {
            let line_start = slice.rfind('\n').map_or(0, |i| i + 1);
            let last_line = &slice[line_start..];
            if last_line.trim_start().starts_with('|') {
                slice = &slice[..line_start];
            } else if let Some(rel) = unclosed_cite_start(last_line) {
                slice = &slice[..line_start + rel];
            }
        }
        if slice.len() == before {
            break;
        }
    }
    slice.len()
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

fn find_closest_anchor_end(
    candidate: &str,
    win_start: usize,
    win_end: usize,
    anchor: &str,
    target_end: usize,
) -> Option<usize> {
    if anchor.is_empty() || win_start >= win_end {
        return None;
    }
    let window = &candidate[win_start..win_end];
    let mut best: Option<(usize, usize)> = None;
    let mut search_from = 0usize;
    while let Some(rel) = window[search_from..].find(anchor) {
        let abs_end = win_start + search_from + rel + anchor.len();
        let dist = abs_end.abs_diff(target_end);
        if best.is_none_or(|(best_dist, _)| dist < best_dist) {
            best = Some((dist, abs_end));
        }
        let step = window[search_from + rel..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        search_from += rel + step;
        if search_from >= window.len() {
            break;
        }
    }
    best.map(|(_, abs_end)| abs_end)
}

fn strip_inline_md_with_byte_map(s: &str) -> (String, Vec<usize>) {
    let mut norm = String::with_capacity(s.len());
    let mut end_map = Vec::with_capacity(s.len() + 1);
    end_map.push(0);
    for (orig_idx, ch) in s.char_indices() {
        if matches!(ch, '*' | '`' | '_' | '[' | ']') {
            continue;
        }
        let orig_end = orig_idx + ch.len_utf8();
        norm.push(ch);
        end_map.resize(norm.len() + 1, orig_end);
    }
    (norm, end_map)
}

fn find_closest_normalized_anchor_end(
    candidate: &str,
    win_start: usize,
    win_end: usize,
    trimmed_emitted: &str,
    target_end: usize,
) -> Option<usize> {
    if win_start >= win_end {
        return None;
    }
    let (norm_win, end_map) = strip_inline_md_with_byte_map(&candidate[win_start..win_end]);
    let (norm_emitted, _) = strip_inline_md_with_byte_map(trimmed_emitted);
    if norm_win.is_empty() || norm_emitted.is_empty() {
        return None;
    }
    let char_indices: Vec<usize> = norm_emitted.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_indices.len();
    let try_anchor = |anchor: &str| -> Option<usize> {
        if anchor.is_empty() {
            return None;
        }
        let mut best: Option<(usize, usize)> = None;
        let mut search_from = 0usize;
        while let Some(rel) = norm_win[search_from..].find(anchor) {
            let norm_end = search_from + rel + anchor.len();
            let abs_end = win_start + end_map[norm_end];
            let dist = abs_end.abs_diff(target_end);
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, abs_end));
            }
            let step = norm_win[search_from + rel..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
            search_from += rel + step;
            if search_from >= norm_win.len() {
                break;
            }
        }
        best.map(|(_, abs_end)| abs_end)
    };
    for window in [64usize, 32, 16, 8] {
        if total_chars >= window {
            let start_byte = char_indices[total_chars - window];
            if let Some(abs_end) = try_anchor(&norm_emitted[start_byte..]) {
                return Some(abs_end);
            }
        }
    }
    if total_chars < 8 {
        return try_anchor(&norm_emitted);
    }
    None
}

/// Compute the next delta slice `(start, end)` in `text` given previously `emitted` text.
///
/// Fast path: when `text[..end]` starts with `emitted`, emit `emitted.len()..end`.
/// Recovery path: when live DOM re-serialization mutates an earlier prefix (including when
/// Gemini Web retroactively wraps already-streamed plain text in `<strong>`/`<em>`/`<code>`
/// so `**`/`*`/`` ` `` is inserted inside the last few chars of `emitted`), search for a
/// trailing anchor of `emitted` strictly within a bounded window around `emitted.len()`,
/// choosing the occurrence closest to `emitted.len()` to prevent far-away duplicates or skips.
pub(crate) fn next_stream_delta(
    emitted: &str,
    text: &str,
    finished: bool,
) -> Option<(usize, usize)> {
    let end = safe_stream_end(text, finished);
    if end == 0 {
        return None;
    }
    let candidate = &text[..end];
    if candidate.starts_with(emitted) {
        return (end > emitted.len()).then_some((emitted.len(), end));
    }
    let trimmed_emitted = emitted.trim_end();
    if trimmed_emitted.is_empty() {
        return Some((0, end));
    }

    const WINDOW_BACK: usize = 256;
    const WINDOW_AHEAD: usize = 512;
    let win_start = floor_char_boundary(candidate, emitted.len().saturating_sub(WINDOW_BACK));
    let win_end = ceil_char_boundary(
        candidate,
        emitted.len().saturating_add(WINDOW_AHEAD).min(end),
    );

    let char_indices: Vec<usize> = trimmed_emitted.char_indices().map(|(i, _)| i).collect();
    let total_chars = char_indices.len();
    for window in [64usize, 32, 16, 8] {
        if total_chars >= window {
            let start_byte = char_indices[total_chars - window];
            let anchor = &trimmed_emitted[start_byte..];
            if let Some(resume) =
                find_closest_anchor_end(candidate, win_start, win_end, anchor, emitted.len())
            {
                return (resume < end).then_some((resume, end));
            }
        }
    }
    // For very short emitted prefixes (e.g. `"Hi"` -> `"**Hi** there"`), match the entire
    // trimmed prefix inside the bounded window rather than blindly slicing at `emitted.len()`.
    if total_chars < 8 {
        if let Some(resume) = find_closest_anchor_end(
            candidate,
            win_start,
            win_end,
            trimmed_emitted,
            emitted.len(),
        ) {
            return (resume < end).then_some((resume, end));
        }
    }
    // Formatting-tolerant fallback: recover when Gemini Web retroactively inserts inline
    // markdown delimiters (`**`, `*`, `` ` ``, `[`, `]`) inside the trailing chars of `emitted`
    // (e.g. `1. Composer` -> `1. **Composer highlight...**` or `- Hi` -> `- **Hint-guided**`).
    if let Some(resume) = find_closest_normalized_anchor_end(
        candidate,
        win_start,
        win_end,
        trimmed_emitted,
        emitted.len(),
    ) {
        return (resume < end).then_some((resume, end));
    }
    None
}

pub(crate) fn is_stream_finished(state: &Value, stable_for: Duration) -> bool {
    if state["hasStop"] == true || state["ariaBusy"] == "true" {
        return false;
    }
    if state["hasActionBar"] == true {
        return stable_for >= Duration::from_millis(ACTION_BAR_SETTLE_MS);
    }
    if state["thinking"] == true {
        return false;
    }
    let has_text = !state["text"].as_str().unwrap_or("").is_empty();
    let media_ready = state["mediaReady"] == true;
    let media_pending = state["hasMedia"] == true && !media_ready;
    (has_text || media_ready)
        && !media_pending
        && stable_for >= Duration::from_secs(IDLE_FALLBACK_SETTLE_SECS)
}

pub(crate) fn emit_observed<F: FnMut(StreamUpdate<'_>)>(
    observed: Option<ObservedStreamUpdate>,
    updates: &mut Option<&mut F>,
) {
    let (Some(update), Some(callback)) = (observed, updates.as_deref_mut()) else {
        return;
    };
    match &update {
        ObservedStreamUpdate::Thinking {
            summary,
            elapsed_secs,
        } => callback(StreamUpdate::Thinking {
            summary,
            elapsed_secs: *elapsed_secs,
        }),
        ObservedStreamUpdate::Answering { chars } => {
            callback(StreamUpdate::Answering { chars: *chars })
        }
    }
}

impl GeminiTab {
    fn prepare_composer(&mut self) -> Result<(), String> {
        let prepare_deadline = (Instant::now() + Duration::from_secs(4)).min(self.deadline);
        let mut clear_attempts = 0u8;
        loop {
            let prep = self.action("prepare", json!({}))?;
            if prep["ok"] == true {
                return Ok(());
            }
            let reason = prep["reason"].as_str().unwrap_or("");
            if reason == "composer_not_empty" && clear_attempts < 2 {
                clear_attempts += 1;
                if self.action("select_draft", json!({}))?["ok"] == true {
                    for kind in ["keyDown", "keyUp"] {
                        self.cdp.call(
                            "Input.dispatchKeyEvent",
                            json!({"type":kind,"key":"Backspace","code":"Backspace","windowsVirtualKeyCode":8}),
                        )?;
                    }
                    self.pause_jitter(30, 70)?;
                    continue;
                }
            }
            if Instant::now() >= prepare_deadline {
                return Err("UI contract changed: composer is not empty or ready".into());
            }
            self.pause_jitter(80, 140)?;
        }
    }

    fn wait_submit_acknowledged(
        &mut self,
        initial_responses: u64,
        timeout: Duration,
    ) -> Result<bool, String> {
        let confirm_deadline = (Instant::now() + timeout).min(self.deadline);
        loop {
            self.check()?;
            let state = self.probe()?;
            let generating = state["generating"] == true;
            let resp_grew = state["response_count"].as_u64().unwrap_or(0) > initial_responses;
            let draft_cleared = state["has_draft"].as_bool() != Some(true);
            if generating || resp_grew || draft_cleared {
                return Ok(true);
            }
            if Instant::now() >= confirm_deadline {
                return Ok(false);
            }
            self.pause_jitter(80, 150)?;
        }
    }

    fn verify_inserted_input(&mut self, prompt: &str, timeout: Duration) -> Result<(), String> {
        let input_ready = (Instant::now() + timeout).min(self.deadline);
        let mut last_err: Option<String> = None;
        loop {
            self.cancel.check()?;
            let snapshot = match self.action("read_input", json!({})) {
                Ok(snapshot) => snapshot,
                Err(action_err) => {
                    self.cancel.check()?;
                    if let Some(mismatch) = last_err {
                        if Instant::now() >= input_ready {
                            return Err(mismatch);
                        }
                    }
                    return Err(action_err);
                }
            };
            let actual = snapshot["text"].as_str().unwrap_or("");
            let editor_found = snapshot["editor_found"].as_bool().unwrap_or(false);
            match crate::human_input::verify_inserted_prompt(prompt, actual, editor_found) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let now = Instant::now();
                    if now >= input_ready {
                        return Err(err);
                    }
                    let remaining_ms =
                        input_ready.saturating_duration_since(now).as_millis() as u64;
                    let sleep_ms = super::jitter_u64(25, 55).min(remaining_ms);
                    if sleep_ms == 0 {
                        return Err(err);
                    }
                    if self
                        .cancel
                        .sleep_or_cancelled(Duration::from_millis(sleep_ms))
                    {
                        return Err("cancelled".into());
                    }
                    if Instant::now() >= input_ready {
                        return Err(err);
                    }
                    last_err = Some(err);
                }
            }
        }
    }

    pub fn ask_with_stream<F: FnMut(StreamUpdate<'_>)>(
        &mut self,
        prompt: &str,
        mut updates: Option<&mut F>,
    ) -> Result<AskResult, String> {
        self.check()?;
        crate::human_input::wait_turn_cooldown(self.port, self.pace, &self.cancel, self.deadline)?;
        let (initial, mut events) = {
            // Serialize only the short window where Chrome input insertion runs across accounts
            // in the same browser; never hold across streaming wait. Use focus emulation rather
            // than Page.bringToFront so visible `/account view` windows do not steal OS focus.
            let input_lock = self.input_lock.clone();
            let _input_guard = input_lock
                .as_ref()
                .map(|m| m.lock().unwrap_or_else(|e| e.into_inner()));
            let _ = self.cdp.call(
                "Emulation.setFocusEmulationEnabled",
                json!({"enabled": true}),
            );
            let initial = self.probe()?["response_count"].as_u64().unwrap_or(0);
            self.prepare_composer()?;
            let _ = self.human_click("editor", json!({}))?;
            // Event-driven focus & layout stability check (focusin + 2 stable rAF frames; no sleep).
            // If an attachment preview animation shifted the 24px editor during the click, retry once.
            if let Ok(focus_res) = self.action("editor_focused", json!({})) {
                if focus_res["focused"] == false {
                    let _ = self.human_click("editor", json!({}))?;
                    if let Ok(recheck) = self.action("editor_focused", json!({})) {
                        if recheck["focused"] == false {
                            let _ = self.action("prepare", json!({}));
                        }
                    }
                }
            }
            self.human_pause(30, 75)?;
            let normalized_prompt = crate::human_input::normalize_prompt_newlines(prompt);
            crate::human_input::insert_prompt_paced(
                &mut self.cdp,
                self.pace,
                normalized_prompt.as_ref(),
                &self.cancel,
                self.deadline,
            )?;
            self.verify_inserted_input(normalized_prompt.as_ref(), Duration::from_secs(5))?;
            self.cdp
                .call("Runtime.addBinding", json!({"name":"geminiCdpChanged"}))?;
            self.eval(&crate::adapter::script("observer.js")?)?;
            let mut events = self.cdp.subscribe();
            self.human_pause(70, 160)?;
            let mut sent = false;
            let send_ready_deadline = self
                .deadline
                .min(Instant::now() + crate::gemini::CHIP_UPLOAD_TIMEOUT);
            loop {
                self.check()?;
                if self.human_click("send", json!({}))?["ok"] == true {
                    sent = true;
                    break;
                }
                if Instant::now() >= send_ready_deadline {
                    break;
                }
                let wait_until =
                    send_ready_deadline.min(Instant::now() + Duration::from_millis(1000));
                loop {
                    match events.try_recv() {
                        Ok(e) if e["method"] == "Runtime.bindingCalled" => break,
                        Ok(_) => continue,
                        Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
                        Err(_) => break,
                    }
                    if Instant::now() >= wait_until {
                        break;
                    }
                    self.pause(35)?;
                }
            }
            if !sent {
                return Err("UI contract changed: send control is disabled".into());
            }
            // Confirm that the click actually triggered submission (composer cleared, stop
            // control appeared, or a new response mounted). In `/pace os` mode a single OS
            // click can be lost to viewer cursor motion or click-to-focus; retry once and
            // fall back to DOM click so the turn never hangs until deadline.
            if !self.wait_submit_acknowledged(initial, Duration::from_millis(1600))? {
                let _ = self.human_click("send", json!({}));
                if !self.wait_submit_acknowledged(initial, Duration::from_millis(1600))? {
                    let _ = self.action("send", json!({}));
                }
            }
            crate::human_input::record_turn_submitted(self.port);
            (initial, events)
        };
        let mut emitted = String::new();
        let mut stable = String::new();
        let mut since = Instant::now();
        let wait_start = Instant::now();
        let mut tracker = StreamWaitTracker::new(
            self.deadline.saturating_duration_since(wait_start),
            wait_start,
        );
        loop {
            self.check()?;
            self.collect_image_requests();
            let state = self.eval(&crate::adapter::script("extract-response.js")?)?;
            if state["verification"] == true {
                return Err("verification required".into());
            }
            let mut text_changed = false;
            let has_response = state["respCount"].as_u64().unwrap_or(0) > initial;
            let text = if has_response {
                let text = state["text"].as_str().unwrap_or("");
                if text.len() > 512 * 1024 {
                    return Err("response exceeds 512 KiB".into());
                }
                if text != stable {
                    stable = text.into();
                    since = Instant::now();
                    text_changed = true;
                }
                Some(text)
            } else {
                None
            };
            let prev_deadline = self.deadline;
            let observed = tracker.observe(
                &state,
                initial,
                text_changed,
                Instant::now(),
                &mut self.deadline,
            );
            if self.deadline != prev_deadline {
                self.sync_deadline();
            }
            emit_observed(observed, &mut updates);
            if let Some(text) = text {
                let finished = is_stream_finished(&state, since.elapsed());
                if let Some((start, end)) = next_stream_delta(&emitted, text, finished) {
                    if let Some(callback) = updates.as_deref_mut() {
                        callback(StreamUpdate::Delta(&text[start..end]));
                    }
                    emitted = text[..end].into();
                }
                if finished && (!text.is_empty() || state["mediaReady"] == true) {
                    return Ok(AskResult {
                        response: text.into(),
                        model: state["modePill"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned),
                        chat_url: state["url"].as_str().unwrap_or("").into(),
                    });
                }
            }
            let until = Instant::now() + Duration::from_millis(300);
            loop {
                match events.try_recv() {
                    Ok(e) if e["method"] == "Runtime.bindingCalled" => break,
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
                    Err(_) => break,
                }
                if Instant::now() >= until {
                    break;
                }
                self.pause(25)?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        agent::CancelToken,
        gemini::{mock_cdp::MockCdpServer, ChatSessionMode},
    };

    #[test]
    fn stream_wait_tracker_extends_deadline_during_active_thinking_and_stops_when_idle() {
        let start = Instant::now();
        let idle = Duration::from_secs(120);
        let mut deadline = start + idle;
        let mut tracker = StreamWaitTracker::new(idle, start);

        // Initial thinking observation at +5s extends deadline to +125s and emits Thinking.
        let t1 = start + Duration::from_secs(5);
        let u1 = tracker.observe(
            &json!({
                "respCount": 1,
                "hasStop": true,
                "ariaBusy": "true",
                "thinking": true,
                "thinkingText": "Analyzing Cargo.toml",
                "thinkingLen": 20,
                "text": ""
            }),
            0,
            false,
            t1,
            &mut deadline,
        );
        assert_eq!(
            u1,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Analyzing Cargo.toml".into(),
                elapsed_secs: 5
            })
        );
        assert_eq!(deadline, t1 + idle);

        // At +100s, still thinking with updated thoughts -> extends deadline past initial 120s (to 220s).
        let t2 = start + Duration::from_secs(100);
        let u2 = tracker.observe(
            &json!({
                "respCount": 1,
                "hasStop": true,
                "ariaBusy": "true",
                "thinking": true,
                "thinkingText": "Checking build.rs dependencies",
                "thinkingLen": 65,
                "text": ""
            }),
            0,
            false,
            t2,
            &mut deadline,
        );
        assert_eq!(
            u2,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Checking build.rs dependencies".into(),
                elapsed_secs: 100
            })
        );
        assert_eq!(deadline, t2 + idle);

        // Idle/hung page (hasStop=false, thinking=false, no text change) never extends deadline.
        let frozen_deadline = deadline;
        let t3 = start + Duration::from_secs(150);
        let u3 = tracker.observe(
            &json!({
                "respCount": 0,
                "hasStop": false,
                "ariaBusy": "",
                "thinking": false,
                "thinkingText": "",
                "thinkingLen": 0,
                "text": ""
            }),
            0,
            false,
            t3,
            &mut deadline,
        );
        assert_eq!(u3, None);
        assert_eq!(deadline, frozen_deadline);

        // Even before hard_cap (1800s), active answering emits Answering once and is capped cleanly.
        let t4 = start + Duration::from_secs(1790);
        let u4 = tracker.observe(
            &json!({
                "respCount": 1,
                "hasStop": true,
                "ariaBusy": "true",
                "thinking": false,
                "thinkingText": "",
                "thinkingLen": 65,
                "text": "Here is the summary"
            }),
            0,
            true,
            t4,
            &mut deadline,
        );
        assert_eq!(u4, Some(ObservedStreamUpdate::Answering { chars: 19 }));
        assert_eq!(deadline, start + Duration::from_secs(1800));
    }

    #[test]
    fn stream_wait_tracker_surfaces_transient_thinking_and_clears() {
        let start = Instant::now();
        let idle = Duration::from_secs(60);
        let mut deadline = start + idle;
        let mut tracker = StreamWaitTracker::new(idle, start);

        let t1 = start + Duration::from_millis(100);
        let u1 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Reading Cargo.toml", "thinkingLen": 18, "text": ""}),
            0,
            false,
            t1,
            &mut deadline,
        );
        assert_eq!(
            u1,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Reading Cargo.toml".into(),
                elapsed_secs: 0
            })
        );

        // Clearing back to empty while still thinking emits "Thinking..." once 300ms elapsed.
        let t2 = start + Duration::from_millis(450);
        let u2 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "", "thinkingLen": 18, "text": ""}),
            0,
            false,
            t2,
            &mut deadline,
        );
        assert_eq!(
            u2,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Thinking...".into(),
                elapsed_secs: 0
            })
        );

        // Next transient thought line surfaces right away after 300ms throttle.
        let t3 = start + Duration::from_millis(800);
        let u3 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Checking src/main.rs", "thinkingLen": 38, "text": ""}),
            0,
            false,
            t3,
            &mut deadline,
        );
        assert_eq!(
            u3,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Checking src/main.rs".into(),
                elapsed_secs: 0
            })
        );
    }

    #[test]
    fn stream_wait_tracker_tracks_interleaved_thinking_after_text() {
        let start = Instant::now();
        let idle = Duration::from_secs(60);
        let mut deadline = start + idle;
        let mut tracker = StreamWaitTracker::new(idle, start);

        // 1. Initial text streams out first.
        let t1 = start + Duration::from_secs(1);
        let u1 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": false, "thinkingText": "", "thinkingLen": 0, "text": "Reading patch..."}),
            0,
            true,
            t1,
            &mut deadline,
        );
        assert_eq!(u1, Some(ObservedStreamUpdate::Answering { chars: 16 }));

        // 2. Interleaved thinking starts while prior text stays unchanged.
        let t2 = start + Duration::from_secs(2);
        let u2 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Checking edge cases", "thinkingLen": 19, "text": "Reading patch..."}),
            0,
            false,
            t2,
            &mut deadline,
        );
        assert_eq!(
            u2,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Checking edge cases".into(),
                elapsed_secs: 2
            })
        );

        // 3. Thinking summary updates after 300ms throttle while text is still unchanged.
        let t3 = start + Duration::from_millis(2500);
        let u3 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Verifying web trim", "thinkingLen": 37, "text": "Reading patch..."}),
            0,
            false,
            t3,
            &mut deadline,
        );
        assert_eq!(
            u3,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Verifying web trim".into(),
                elapsed_secs: 2
            })
        );

        // 4. Text resumes after interleaved thinking finishes -> emits Answering again.
        let t4 = start + Duration::from_secs(4);
        let u4 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": false, "thinkingText": "", "thinkingLen": 0, "text": "Reading patch...\nDone."}),
            0,
            true,
            t4,
            &mut deadline,
        );
        assert_eq!(u4, Some(ObservedStreamUpdate::Answering { chars: 22 }));
    }

    #[test]
    fn stream_wait_tracker_avoids_answering_thinking_flicker_during_stale_thinking_overlap() {
        let start = Instant::now();
        let idle = Duration::from_secs(60);
        let mut deadline = start + idle;
        let mut tracker = StreamWaitTracker::new(idle, start);

        // 1. Initial thinking.
        let t1 = start + Duration::from_millis(200);
        let u1 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Planning", "thinkingLen": 8, "text": ""}),
            0,
            false,
            t1,
            &mut deadline,
        );
        assert!(matches!(u1, Some(ObservedStreamUpdate::Thinking { .. })));

        // 2. First text chunk arrives while provider still reports stale `thinking: true`.
        let t2 = start + Duration::from_millis(500);
        let u2 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Planning", "thinkingLen": 8, "text": "Hello"}),
            0,
            true,
            t2,
            &mut deadline,
        );
        assert_eq!(u2, Some(ObservedStreamUpdate::Answering { chars: 5 }));

        // 3. Brief pause (300ms) with no new token and unchanged stale thinking must NOT flicker back to Thinking.
        let t3 = start + Duration::from_millis(800);
        let u3 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Planning", "thinkingLen": 8, "text": "Hello"}),
            0,
            false,
            t3,
            &mut deadline,
        );
        assert_eq!(u3, None);

        // 4. Next token arrives: still Answering, no duplicate Answering emit.
        let t4 = start + Duration::from_millis(1000);
        let u4 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Planning", "thinkingLen": 8, "text": "Hello world"}),
            0,
            true,
            t4,
            &mut deadline,
        );
        assert_eq!(u4, None);

        // 5. After text actually stalls for >= 1s while thinking stays active, resumes Thinking.
        let t5 = start + Duration::from_millis(2100);
        let u5 = tracker.observe(
            &json!({"respCount": 1, "hasStop": true, "thinking": true, "thinkingText": "Planning", "thinkingLen": 8, "text": "Hello world"}),
            0,
            false,
            t5,
            &mut deadline,
        );
        assert_eq!(
            u5,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Planning".into(),
                elapsed_secs: 2
            })
        );
    }

    #[test]
    fn ask_with_stream_syncs_cdp_deadline_when_thinking_extends_past_initial_timeout() {
        let mut extract_polls = 0usize;
        let mut prompt_verified = false;
        let server = MockCdpServer::start_results(1, Duration::from_secs(5), move |request, _| {
            let method = request["method"].as_str().unwrap_or("");
            if method == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains(r#""op":"probe""#) {
                    json!({"result":{"type":"object","value":{
                        "editor":true,"models":true,"signed_in":true,"verification":false,
                        "url":"https://gemini.google.com/app",
                        "response_count": 0
                    }}})
                } else if expr.contains(r#""op":"prepare""#) {
                    json!({"result":{"type":"object","value":{"ok":true}}})
                } else if expr.contains(r#""op":"read_input""#) {
                    prompt_verified = true;
                    json!({"result":{"type":"object","value":{"editor_found":true,"text":"hello"}}})
                } else if expr.contains(r#""target":"editor""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":10.0,"y":10.0,"width":40.0,"height":20.0}}})
                } else if expr.contains(r#""target":"send""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":20.0,"y":20.0,"width":40.0,"height":20.0}}})
                } else if expr.contains("respCount") && prompt_verified {
                    extract_polls += 1;
                    if extract_polls < 4 {
                        // 3 thinking polls * 750ms > 1.8s initial deadline (1.5s) -> requires synced CDP deadline.
                        json!({"result":{"type":"object","value":{
                            "url":"https://gemini.google.com/app/chat_1",
                            "respCount":1,
                            "hasStop":true,
                            "ariaBusy":"true",
                            "hasActionBar":false,
                            "hasMedia":false,
                            "mediaReady":false,
                            "thinking":true,
                            "thinkingText": format!("Step {extract_polls}"),
                            "thinkingLen": extract_polls * 10,
                            "modePill":"Pro",
                            "text":""
                        }}})
                    } else {
                        json!({"result":{"type":"object","value":{
                            "url":"https://gemini.google.com/app/chat_1",
                            "respCount":1,
                            "hasStop":false,
                            "ariaBusy":"false",
                            "hasActionBar":true,
                            "hasMedia":false,
                            "mediaReady":false,
                            "thinking":false,
                            "thinkingText":"",
                            "thinkingLen": 30,
                            "modePill":"Pro",
                            "text":"Done thinking"
                        }}})
                    }
                } else {
                    json!({"result":{"type":"object","value":{}}})
                }
            } else {
                json!({})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();

        // Set tight initial deadline (1500ms) right before asking; 3 thinking polls * 750ms (~2.25s)
        // must survive past 1500ms without hitting CDP deadline exceeded.
        tab.set_control(
            CancelToken::new(),
            Instant::now() + Duration::from_millis(1500),
        );
        let mut updates = Vec::new();
        let mut on_update = |u: StreamUpdate<'_>| match u {
            StreamUpdate::Thinking { summary, .. } => updates.push(summary.to_owned()),
            StreamUpdate::Answering { .. } => updates.push("ANSWERING".into()),
            StreamUpdate::Delta(_) => {}
        };
        let res = tab.ask_with_stream("hello", Some(&mut on_update)).unwrap();
        assert_eq!(res.response, "Done thinking");
        assert!(updates.iter().any(|u| u.starts_with("Step ")));

        drop(tab);
        server.join();
    }

    #[test]
    fn stream_finished_handles_action_bar_and_idle_fallback() {
        let with_bar = json!({
            "hasStop": false,
            "ariaBusy": "",
            "hasActionBar": true,
            "thinking": false,
            "hasMedia": false,
            "mediaReady": false,
            "text": "Line 1\nFinal line"
        });
        assert!(!is_stream_finished(&with_bar, Duration::from_millis(400)));
        assert!(is_stream_finished(&with_bar, Duration::from_millis(500)));

        let without_bar = json!({
            "hasStop": false,
            "ariaBusy": "",
            "hasActionBar": false,
            "thinking": false,
            "hasMedia": false,
            "mediaReady": false,
            "text": "Line 1\nFinal line"
        });
        assert!(!is_stream_finished(&without_bar, Duration::from_secs(5)));
        assert!(is_stream_finished(&without_bar, Duration::from_secs(6)));

        // Active indicators must keep blocking fallback even past 6s.
        assert!(!is_stream_finished(
            &json!({"hasStop": true, "ariaBusy": "", "hasActionBar": false, "thinking": false, "text": "x"}),
            Duration::from_secs(30)
        ));
        assert!(!is_stream_finished(
            &json!({"hasStop": false, "ariaBusy": "true", "hasActionBar": false, "thinking": false, "text": "x"}),
            Duration::from_secs(30)
        ));
        assert!(!is_stream_finished(
            &json!({"hasStop": false, "ariaBusy": "", "hasActionBar": false, "thinking": true, "text": "x"}),
            Duration::from_secs(30)
        ));
        // Empty text or pending media must not trigger idle fallback.
        assert!(!is_stream_finished(
            &json!({"hasStop": false, "ariaBusy": "", "hasActionBar": false, "thinking": false, "text": ""}),
            Duration::from_secs(30)
        ));
        assert!(!is_stream_finished(
            &json!({"hasStop": false, "ariaBusy": "", "hasActionBar": false, "thinking": false, "hasMedia": true, "mediaReady": false, "text": "Rendering"}),
            Duration::from_secs(30)
        ));
        // Completed media without action bar can settle after fallback threshold.
        assert!(is_stream_finished(
            &json!({"hasStop": false, "ariaBusy": "", "hasActionBar": false, "thinking": false, "hasMedia": true, "mediaReady": true, "text": ""}),
            Duration::from_secs(6)
        ));
    }

    #[test]
    fn ask_with_stream_never_calls_bring_to_front_and_clears_leftover_draft() {
        let mut prepare_calls = 0usize;
        let mut saw_bring_to_front = false;
        let mut cleared_draft = false;
        let mut prompt_verified = false;
        let server = MockCdpServer::start_results(1, Duration::from_secs(5), move |request, _| {
            let method = request["method"].as_str().unwrap_or("");
            if method == "Page.bringToFront" {
                saw_bring_to_front = true;
            }
            if method == "Input.dispatchKeyEvent"
                && request["params"]["key"].as_str() == Some("Backspace")
            {
                cleared_draft = true;
            }
            if method == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains(r#""op":"probe""#) {
                    json!({"result":{"type":"object","value":{
                        "editor":true,"models":true,"signed_in":true,"verification":false,
                        "url":"https://gemini.google.com/app/chat_1",
                        "response_count": 1
                    }}})
                } else if expr.contains(r#""op":"prepare""#) {
                    prepare_calls += 1;
                    if prepare_calls == 1 {
                        json!({"result":{"type":"object","value":{"ok":false,"reason":"editor_unavailable"}}})
                    } else if prepare_calls == 2 {
                        json!({"result":{"type":"object","value":{"ok":false,"reason":"composer_not_empty"}}})
                    } else {
                        assert!(
                            cleared_draft,
                            "should have cleared draft before third prepare"
                        );
                        assert!(
                            !saw_bring_to_front,
                            "ask_with_stream must not call Page.bringToFront"
                        );
                        json!({"result":{"type":"object","value":{"ok":true}}})
                    }
                } else if expr.contains(r#""op":"select_draft""#) {
                    json!({"result":{"type":"object","value":{"ok":true}}})
                } else if expr.contains(r#""op":"read_input""#) {
                    prompt_verified = true;
                    json!({"result":{"type":"object","value":{"editor_found":true,"text":"hello"}}})
                } else if expr.contains(r#""target":"editor""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":10.0,"y":10.0,"width":40.0,"height":20.0}}})
                } else if expr.contains(r#""target":"send""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":20.0,"y":20.0,"width":40.0,"height":20.0}}})
                } else if expr.contains("respCount") && prompt_verified {
                    json!({"result":{"type":"object","value":{
                        "url":"https://gemini.google.com/app/chat_1",
                        "respCount":2,
                        "hasStop":false,
                        "ariaBusy":"false",
                        "hasActionBar":true,
                        "hasMedia":false,
                        "mediaReady":false,
                        "thinking":false,
                        "thinkingText":"",
                        "thinkingLen": 0,
                        "modePill":"Pro",
                        "text":"Recovered!"
                    }}})
                } else {
                    json!({"result":{"type":"object","value":{}}})
                }
            } else {
                json!({})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();
        let res = tab
            .ask_with_stream("hello", None::<&mut fn(StreamUpdate<'_>)>)
            .unwrap();
        assert_eq!(res.response, "Recovered!");
        drop(tab);
        server.join();
    }

    #[test]
    fn ask_with_stream_retries_and_falls_back_to_dom_send_when_draft_remains() {
        let mut prompt_verified = false;
        let mut send_rect_clicks = 0usize;
        let mut dom_send_clicks = 0usize;
        let server = MockCdpServer::start_results(1, Duration::from_secs(10), move |request, _| {
            let method = request["method"].as_str().unwrap_or("");
            if method == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains(r#""op":"probe""#) {
                    let submitted = dom_send_clicks > 0;
                    json!({"result":{"type":"object","value":{
                        "editor":true,"models":true,"signed_in":true,"verification":false,
                        "url":"https://gemini.google.com/app",
                        "has_draft": prompt_verified && !submitted,
                        "generating": submitted,
                        "response_count": if submitted { 1 } else { 0 }
                    }}})
                } else if expr.contains(r#""op":"prepare""#) {
                    json!({"result":{"type":"object","value":{"ok":true}}})
                } else if expr.contains(r#""op":"read_input""#) {
                    prompt_verified = true;
                    json!({"result":{"type":"object","value":{"editor_found":true,"text":"hello"}}})
                } else if expr.contains(r#""target":"editor""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":10.0,"y":10.0,"width":40.0,"height":20.0}}})
                } else if expr.contains(r#""target":"send""#) {
                    send_rect_clicks += 1;
                    json!({"result":{"type":"object","value":{"ok":true,"x":20.0,"y":20.0,"width":40.0,"height":20.0}}})
                } else if expr.contains(r#""op":"send""#) {
                    dom_send_clicks += 1;
                    assert!(
                        send_rect_clicks >= 2,
                        "should retry pointer send before DOM fallback"
                    );
                    json!({"result":{"type":"object","value":{"ok":true}}})
                } else if expr.contains("respCount") && dom_send_clicks > 0 {
                    json!({"result":{"type":"object","value":{
                        "url":"https://gemini.google.com/app/chat_1",
                        "respCount":1,
                        "hasStop":false,
                        "ariaBusy":"false",
                        "hasActionBar":true,
                        "hasMedia":false,
                        "mediaReady":false,
                        "thinking":false,
                        "thinkingText":"",
                        "thinkingLen": 0,
                        "modePill":"Pro",
                        "text":"Submitted via fallback!"
                    }}})
                } else {
                    json!({"result":{"type":"object","value":{}}})
                }
            } else {
                json!({})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();
        let res = tab
            .ask_with_stream("hello", None::<&mut fn(StreamUpdate<'_>)>)
            .unwrap();
        assert_eq!(res.response, "Submitted via fallback!");
        drop(tab);
        server.join();
    }

    #[test]
    fn stream_wait_tracker_ignores_stale_previous_turn_thinking_before_new_response_mounts() {
        let start = Instant::now();
        let idle = Duration::from_secs(60);
        let mut deadline = start + idle;
        let mut tracker = StreamWaitTracker::new(idle, start);

        // Turn 2 just submitted on an existing tab (initial_resp_count == 1):
        // before <model-response> #2 mounts, `last` is still Turn 1's completed response
        // (hasActionBar=true, thinkingText="Turn 1 old thought").
        let t1 = start + Duration::from_millis(100);
        let u1 = tracker.observe(
            &json!({
                "respCount": 1,
                "hasStop": true,
                "ariaBusy": "",
                "hasActionBar": true,
                "thinking": false,
                "thinkingText": "Turn 1 old thought",
                "thinkingLen": 18,
                "text": "Turn 1 answer"
            }),
            1,
            false,
            t1,
            &mut deadline,
        );
        assert_eq!(
            u1,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Thinking...".into(),
                elapsed_secs: 0,
            })
        );

        // Once <model-response> #2 mounts (respCount=2 > initial=1), Turn 2's real thinking surfaces.
        let t2 = start + Duration::from_millis(500);
        let u2 = tracker.observe(
            &json!({
                "respCount": 2,
                "hasStop": true,
                "ariaBusy": "true",
                "hasActionBar": false,
                "thinking": true,
                "thinkingText": "Turn 2 fresh thought",
                "thinkingLen": 20,
                "text": ""
            }),
            1,
            false,
            t2,
            &mut deadline,
        );
        assert_eq!(
            u2,
            Some(ObservedStreamUpdate::Thinking {
                summary: "Turn 2 fresh thought".into(),
                elapsed_secs: 0,
            })
        );
    }

    #[test]
    fn next_stream_delta_streams_single_paragraph_without_waiting_for_newline() {
        let mut emitted = String::new();
        let mut chunks = Vec::new();
        for snapshot in [
            "안녕하세요",
            "안녕하세요, 본문 스트리밍",
            "안녕하세요, 본문 스트리밍 테스트입니다.",
        ] {
            if let Some((s, e)) = next_stream_delta(&emitted, snapshot, false) {
                chunks.push(snapshot[s..e].to_owned());
                emitted = snapshot[..e].to_owned();
            }
        }
        assert_eq!(
            chunks,
            vec!["안녕하세요", ", 본문 스트리밍", " 테스트입니다."]
        );
    }

    #[test]
    fn next_stream_delta_holds_back_synthetic_closing_fence_until_finished() {
        let mut emitted = String::new();
        let mut chunks = Vec::new();
        for (snapshot, finished) in [
            ("```rust\nfn main() {\n```", false),
            ("```rust\nfn main() {\n    println!(\"hi\");\n```", false),
            ("```rust\nfn main() {\n    println!(\"hi\");\n}\n```", true),
        ] {
            if let Some((s, e)) = next_stream_delta(&emitted, snapshot, finished) {
                chunks.push(snapshot[s..e].to_owned());
                emitted = snapshot[..e].to_owned();
            }
        }
        assert_eq!(
            chunks,
            vec![
                "```rust\nfn main() {",
                "\n    println!(\"hi\");",
                "\n}\n```"
            ]
        );
        assert_eq!(
            chunks.concat(),
            "```rust\nfn main() {\n    println!(\"hi\");\n}\n```"
        );
    }

    #[test]
    fn next_stream_delta_recovers_when_live_dom_mutates_prefix() {
        let mut emitted = String::new();
        let mut chunks = Vec::new();
        // Poll 1: raw paragraph before DOM upgrades formatting / code fence language.
        let s1 = "Hello world\n```\nlet x = 1;\n```";
        if let Some((s, e)) = next_stream_delta(&emitted, s1, false) {
            chunks.push(s1[s..e].to_owned());
            emitted = s1[..e].to_owned();
        }
        // Poll 2: prefix changed (`**Hello**` + ```rust), plus new line appended.
        let s2 = "**Hello** world\n```rust\nlet x = 1;\nlet y = 2;\n```";
        if let Some((s, e)) = next_stream_delta(&emitted, s2, false) {
            chunks.push(s2[s..e].to_owned());
            emitted = s2[..e].to_owned();
        }
        // Poll 3: finished -> closing fence emitted.
        let s3 = "**Hello** world\n```rust\nlet x = 1;\nlet y = 2;\n```";
        if let Some((s, e)) = next_stream_delta(&emitted, s3, true) {
            chunks.push(s3[s..e].to_owned());
        }
        assert_eq!(chunks[0], "Hello world\n```\nlet x = 1;");
        assert_eq!(chunks[1], "\nlet y = 2;");
        assert_eq!(chunks[2], "\n```");
    }

    #[test]
    fn next_stream_delta_preserves_inline_markdown_and_links_without_dropping_chars() {
        // Bold: "**Hel**" -> "**Hello world**" -> "**Hello world** done"
        let mut emitted = String::new();
        let mut chunks = Vec::new();
        for (snapshot, finished) in [
            ("**Hel**", false),
            ("**Hello world**", false),
            ("**Hello world** done", true),
        ] {
            if let Some((s, e)) = next_stream_delta(&emitted, snapshot, finished) {
                chunks.push(snapshot[s..e].to_owned());
                emitted = snapshot[..e].to_owned();
            }
        }
        assert_eq!(chunks.concat(), "**Hello world** done");

        // Inline code: "`foo`" -> "`foobar`"
        emitted.clear();
        chunks.clear();
        for (snapshot, finished) in [("`foo`", false), ("`foobar`", false), ("`foobar`", true)] {
            if let Some((s, e)) = next_stream_delta(&emitted, snapshot, finished) {
                chunks.push(snapshot[s..e].to_owned());
                emitted = snapshot[..e].to_owned();
            }
        }
        assert_eq!(chunks.concat(), "`foobar`");

        // Inline link: "[Ant](https://example.com)" -> "[Antigravity](https://example.com)!"
        emitted.clear();
        chunks.clear();
        for (snapshot, finished) in [
            ("[Ant](https://example.com)", false),
            ("[Antigravity](https://example.com)", false),
            ("[Antigravity](https://example.com)!", true),
        ] {
            if let Some((s, e)) = next_stream_delta(&emitted, snapshot, finished) {
                chunks.push(snapshot[s..e].to_owned());
                emitted = snapshot[..e].to_owned();
            }
        }
        assert_eq!(chunks.concat(), "[Antigravity](https://example.com)!");
    }

    #[test]
    fn next_stream_delta_bounded_anchor_avoids_far_duplicates_skips_and_short_prefix_duplication() {
        // 1. Far-away repeated text in the beginning must not trigger massive duplicate re-emission.
        let filler = "a".repeat(400);
        let emitted = format!("repeated_anchor\n{filler}\nchanged_tail");
        let drifted = format!("repeated_anchor\n{filler}\n**completely_different**");
        assert_eq!(next_stream_delta(&emitted, &drifted, false), None);

        // 2. Repeated anchor in newly appended suffix must pick the match closest to emitted.len()
        //    instead of jumping to the last occurrence and skipping intermediate text.
        let emitted = "intro\nanchor_token_1234";
        let drifted = "**intro**\nanchor_token_1234 middle_content anchor_token_1234 tail";
        let (s, e) = next_stream_delta(emitted, drifted, false).expect("should recover");
        assert_eq!(&drifted[s..e], " middle_content anchor_token_1234 tail");

        // 3. Short emitted prefix ("Hi") upgraded to "**Hi** there" must not duplicate "HiHi".
        let (s, e) = next_stream_delta("Hi", "**Hi** there", false).expect("should recover");
        assert_eq!(&"**Hi** there"[s..e], "** there");
    }

    #[test]
    fn next_stream_delta_recovers_when_gemini_retroactively_wraps_trailing_text_in_bold() {
        // Real-world Gemini Web streaming pattern: plain text is rendered first (`1. Composer`, `- Trial`, `- Hi`),
        // then retroactively wrapped in `<strong>` (`1. **Composer highlight...**`), inserting `**`
        // inside the last 8 chars of `emitted`.
        let cases = [
            (
                "Ordered by priority.\n\n### High (Functional Bugs)\n\n1. Composer",
                "Ordered by priority.\n\n### High (Functional Bugs)\n\n1. **Composer highlight ignores paste-local isolation**",
                " highlight ignores paste-local isolation",
            ),
            (
                "Many reasoning paths exist.\n- Trial",
                "Many reasoning paths exist.\n- **Trial-and-error loss:** value of reasoning models",
                "-and-error loss:** value of reasoning models",
            ),
            (
                "Used as training data.\n- Hi",
                "Used as training data.\n- **Hint-guided RL**",
                "nt-guided RL",
            ),
        ];
        for (emitted, upgraded, expected_delta) in cases {
            let (s, e) = next_stream_delta(emitted, upgraded, false)
                .expect("must recover across retroactively inserted **");
            assert_eq!(&upgraded[s..e], expected_delta);
        }
    }

    #[test]
    fn verify_inserted_input_surfaces_diagnostic_details_on_mismatch() {
        let server = MockCdpServer::start_results(1, Duration::from_secs(5), move |request, _| {
            if request["method"] == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains(r#""op":"probe""#) {
                    json!({"result":{"type":"object","value":{
                        "editor":true,"models":true,"signed_in":true,"verification":false,
                        "url":"https://gemini.google.com/app",
                        "response_count":0
                    }}})
                } else if expr.contains(r#""op":"read_input""#) {
                    json!({"result":{"type":"object","value":{
                        "editor_found":true,
                        "text":"Hello worl"
                    }}})
                } else {
                    json!({"result":{"type":"object","value":{}}})
                }
            } else {
                json!({})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();
        let err = tab
            .verify_inserted_input("Hello world", Duration::ZERO)
            .unwrap_err();
        assert!(err.contains("expected 11 chars, observed 10"), "{err}");
        assert!(err.contains("diff at index 10 [normalized]"), "{err}");
        assert!(
            err.contains("expected=\"Hello world\" [codes: U+0064(100)]"),
            "{err}"
        );
        assert!(err.contains("actual=\"Hello worl\" [codes: eof]"), "{err}");

        // Clamping to a tight turn deadline must preserve the prompt-diff diagnostic.
        tab.set_control(
            CancelToken::new(),
            Instant::now() + Duration::from_millis(80),
        );
        let clamped_err = tab
            .verify_inserted_input("Hello world", Duration::from_secs(5))
            .unwrap_err();
        assert!(
            clamped_err.contains("UI contract changed: inserted prompt differs"),
            "{clamped_err}"
        );
        assert!(clamped_err.contains("diff at index 10"), "{clamped_err}");

        // Cancelled token exits immediately with `"cancelled"`.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        tab.set_control(cancelled, Instant::now() + Duration::from_secs(5));
        assert_eq!(
            tab.verify_inserted_input("Hello world", Duration::from_secs(5))
                .unwrap_err(),
            "cancelled"
        );
        drop(tab);
        server.join();
    }

    #[test]
    fn ask_with_stream_normalizes_crlf_before_insert_and_verifies_via_read_input() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let inserted = Arc::new(Mutex::new(Vec::<String>::new()));
        let read_calls = Arc::new(AtomicUsize::new(0));
        let inserted_rec = inserted.clone();
        let read_counter = read_calls.clone();
        let mut prompt_verified = false;
        let server = MockCdpServer::start_results(1, Duration::from_secs(5), move |request, _| {
            let method = request["method"].as_str().unwrap_or("");
            if method == "Input.insertText" {
                if let Some(t) = request["params"]["text"].as_str() {
                    inserted_rec.lock().unwrap().push(t.to_owned());
                }
                return json!({});
            }
            if method == "Runtime.evaluate" {
                let expr = request["params"]["expression"].as_str().unwrap_or("");
                if expr.contains(r#""op":"probe""#) {
                    json!({"result":{"type":"object","value":{
                        "editor":true,"models":true,"signed_in":true,"verification":false,
                        "url":"https://gemini.google.com/app",
                        "response_count":0
                    }}})
                } else if expr.contains(r#""op":"prepare""#) {
                    json!({"result":{"type":"object","value":{"ok":true}}})
                } else if expr.contains(r#""op":"read_input""#) {
                    read_counter.fetch_add(1, Ordering::SeqCst);
                    prompt_verified = true;
                    json!({"result":{"type":"object","value":{
                        "editor_found":true,
                        "text":"Line\u{00A0}1\u{200B}\nLine 2"
                    }}})
                } else if expr.contains(r#""target":"editor""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":10.0,"y":10.0,"width":40.0,"height":20.0}}})
                } else if expr.contains(r#""target":"send""#) {
                    json!({"result":{"type":"object","value":{"ok":true,"x":20.0,"y":20.0,"width":40.0,"height":20.0}}})
                } else if expr.contains("respCount") && prompt_verified {
                    json!({"result":{"type":"object","value":{
                        "url":"https://gemini.google.com/app/chat_1",
                        "respCount":1,
                        "hasStop":false,
                        "ariaBusy":"false",
                        "hasActionBar":true,
                        "hasMedia":false,
                        "mediaReady":false,
                        "thinking":false,
                        "thinkingText":"",
                        "thinkingLen":0,
                        "modePill":"Pro",
                        "text":"Normalized!"
                    }}})
                } else {
                    json!({"result":{"type":"object","value":{}}})
                }
            } else {
                json!({})
            }
        });
        let mut tab = GeminiTab::attach(
            server.port,
            server.gemini_target(),
            ChatSessionMode::Continue,
            CancelToken::new(),
            Instant::now() + Duration::from_secs(10),
            false,
        )
        .unwrap();
        tab.set_pace(crate::gemini::HumanPace::Fast);
        let res = tab
            .ask_with_stream("Line 1\r\nLine 2", None::<&mut fn(StreamUpdate<'_>)>)
            .unwrap();
        assert_eq!(res.response, "Normalized!");
        assert_eq!(*inserted.lock().unwrap(), vec!["Line 1\nLine 2".to_owned()]);
        assert_eq!(read_calls.load(Ordering::SeqCst), 1);
        drop(tab);
        server.join();
    }

    #[test]
    fn safe_stream_end_holds_back_incomplete_cite_marker_until_closed() {
        for partial in [
            "About 4 times per week[",
            "About 4 times per week[c",
            "About 4 times per week[ci",
            "About 4 times per week[cit",
            "About 4 times per week[cite",
            "About 4 times per week[cite:",
            "About 4 times per week[cite: 7, ",
        ] {
            assert_eq!(
                &partial[..safe_stream_end(partial, false)],
                "About 4 times per week",
                "failed for {partial}"
            );
            assert_eq!(safe_stream_end(partial, true), partial.len());
        }

        let bare = "[cite:";
        assert_eq!(safe_stream_end(bare, false), 0);

        let closed = "About 4 times per week[7, 8]";
        assert_eq!(safe_stream_end(closed, false), closed.len());

        // End-to-end streaming transition: partial `[cite` held back, then normalized `[7] done` emitted cleanly.
        let step1 = "About 4 times per week[cite";
        let (s1, e1) = next_stream_delta("", step1, false).unwrap();
        let emitted = &step1[s1..e1];
        assert_eq!(emitted, "About 4 times per week");

        let step2 = "About 4 times per week[7] done";
        let (s2, e2) = next_stream_delta(emitted, step2, false).unwrap();
        assert_eq!(&step2[s2..e2], "[7] done");
    }
}
