//! Non-intrusive alert history, right-corner floating toasts (Layer 1 Popup),
//! and full-detail `!` Alerts overlay (Layer 2 Modal).
use crate::tui::{
    canvas::{Canvas, StyleBits},
    hit_map::{HitAction, HitMap},
    layout::{Corner, Placement, Rect},
    markdown::{self, Face, Span},
    theme::Theme,
    transcript::clip,
    ui::simple_menu::move_index,
};
use std::{
    collections::VecDeque,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use unicode_width::UnicodeWidthStr;

pub(in crate::tui) const MAX_ALERTS: usize = 50;
pub(in crate::tui) const MAX_VISIBLE_TOASTS: usize = 3;
pub(in crate::tui) const DEFAULT_TOAST_CORNER: Corner = Corner::TopRight;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(in crate::tui) enum AlertLevel {
    Info,
    Warning,
    Error,
    Critical,
}

impl AlertLevel {
    pub(in crate::tui) const fn icon(self) -> &'static str {
        match self {
            Self::Info => "i",
            Self::Warning => "!",
            Self::Error => "×",
            Self::Critical => "!!",
        }
    }

    pub(in crate::tui) const fn label(self) -> &'static str {
        match self {
            Self::Info => "Info",
            Self::Warning => "Warning",
            Self::Error => "Error",
            Self::Critical => "Critical",
        }
    }

    pub(in crate::tui) const fn face(self) -> Face {
        match self {
            Self::Info => Face::ACCENT_BOLD,
            Self::Warning => Face::HIGHLIGHT_BOLD,
            Self::Error => Face::DANGER_BOLD,
            Self::Critical => Face::DANGER_BOLD,
        }
    }

    pub(in crate::tui) const fn ttl(self) -> Option<Duration> {
        match self {
            Self::Info => Some(Duration::from_secs(5)),
            Self::Warning => Some(Duration::from_secs(6)),
            Self::Error => Some(Duration::from_secs(8)),
            Self::Critical => None,
        }
    }

    pub(in crate::tui) const fn counts_for_badge(self) -> bool {
        !matches!(self, Self::Info)
    }

    pub(in crate::tui) const fn badge_face(self) -> Face {
        match self {
            Self::Warning => Face::HIGHLIGHT_BOLD,
            Self::Error | Self::Critical => Face::DANGER_BOLD,
            Self::Info => Face::ACCENT_BOLD,
        }
    }
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct AlertEntry {
    pub id: u64,
    pub level: AlertLevel,
    pub source: String,
    pub summary: Option<String>,
    pub message: String,
    pub created_at: Instant,
    pub timestamp: String,
    pub read: bool,
    pub toast_dismissed: bool,
}

impl AlertEntry {
    pub(in crate::tui) fn toast_text(&self) -> String {
        self.summary
            .as_deref()
            .map(single_line_summary)
            .unwrap_or_else(|| single_line_summary(&self.message))
    }

    fn is_toast_active(&self, now: Instant) -> bool {
        if self.toast_dismissed {
            return false;
        }
        match self.level.ttl() {
            Some(ttl) => now.saturating_duration_since(self.created_at) < ttl,
            None => true,
        }
    }
}

/// Session-scoped alert ring buffer backing both Layer 1 floating corner toasts
/// and the Layer 2 `!` Alerts overlay without writing into the transcript.
#[derive(Default)]
pub(in crate::tui) struct AlertStore {
    entries: VecDeque<AlertEntry>,
    next_id: u64,
    rev: u64,
}

impl AlertStore {
    pub(in crate::tui) fn push_with_state(
        &mut self,
        level: AlertLevel,
        source: &str,
        summary: Option<&str>,
        message: &str,
        replace_same_source: bool,
        already_read: bool,
    ) -> u64 {
        self.push_with_options(
            level,
            source,
            summary,
            message,
            replace_same_source,
            already_read,
            Instant::now(),
        )
    }

    #[cfg(test)]
    pub(in crate::tui) fn push_at(
        &mut self,
        level: AlertLevel,
        source: &str,
        message: &str,
        now: Instant,
    ) -> u64 {
        self.push_with_options(level, source, None, message, false, false, now)
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::tui) fn push_with_options(
        &mut self,
        level: AlertLevel,
        source: &str,
        summary: Option<&str>,
        message: &str,
        replace_same_source: bool,
        already_read: bool,
        now: Instant,
    ) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        let clean_source: String = markdown::strip_controls(source.trim(), false).collect();
        let source = if clean_source.is_empty() {
            "tui".to_owned()
        } else {
            clean_source
        };
        if replace_same_source {
            for existing in &mut self.entries {
                if existing.source == source && !existing.toast_dismissed {
                    existing.toast_dismissed = true;
                }
            }
        }
        let clean_summary = summary.and_then(|s| {
            let cleaned: String = markdown::strip_controls(s.trim(), false).collect();
            (!cleaned.is_empty()).then_some(cleaned)
        });
        let clean_msg: String = markdown::strip_controls(message.trim(), true).collect();
        let entry = AlertEntry {
            id,
            level,
            source,
            summary: clean_summary,
            message: if clean_msg.is_empty() {
                "Unknown error".into()
            } else {
                clean_msg
            },
            created_at: now,
            timestamp: local_hms_now(),
            read: already_read,
            toast_dismissed: already_read,
        };
        self.entries.push_front(entry);
        while self.entries.len() > MAX_ALERTS {
            self.entries.pop_back();
        }
        self.rev = self.rev.wrapping_add(1);
        id
    }

    #[inline]
    pub(in crate::tui) fn rev(&self) -> u64 {
        self.rev
    }

    #[inline]
    pub(in crate::tui) fn len(&self) -> usize {
        self.entries.len()
    }

    #[inline]
    pub(in crate::tui) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    #[inline]
    pub(in crate::tui) fn entries(&self) -> &VecDeque<AlertEntry> {
        &self.entries
    }

    pub(in crate::tui) fn get(&self, index: usize) -> Option<&AlertEntry> {
        self.entries.get(index)
    }

    pub(in crate::tui) fn unread_badge_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.level.counts_for_badge() && !e.read)
            .count()
    }

    pub(in crate::tui) fn highest_unread_level(&self) -> Option<AlertLevel> {
        self.entries
            .iter()
            .filter(|e| e.level.counts_for_badge() && !e.read)
            .map(|e| e.level)
            .max()
    }

    pub(in crate::tui) fn active_toasts(&self, now: Instant) -> Vec<&AlertEntry> {
        self.entries
            .iter()
            .filter(|e| e.is_toast_active(now))
            .take(MAX_VISIBLE_TOASTS)
            .collect()
    }

    pub(in crate::tui) fn active_toast_total(&self, now: Instant) -> usize {
        self.entries
            .iter()
            .filter(|e| e.is_toast_active(now))
            .count()
    }

    pub(in crate::tui) fn highest_active_toast_level(&self, now: Instant) -> Option<AlertLevel> {
        self.entries
            .iter()
            .filter(|e| e.is_toast_active(now))
            .map(|e| e.level)
            .max()
    }

    /// Earliest expiry instant among all non-dismissed, non-sticky toasts, for zero-CPU event-loop sleep.
    /// Deliberately includes already-past deadlines (`expires <= now`) so `sleep_until` wakes
    /// immediately and `expire_toasts` clears the toast instead of leaving it stuck on screen.
    pub(in crate::tui) fn next_toast_expiry(&self) -> Option<Instant> {
        self.entries
            .iter()
            .filter(|e| !e.toast_dismissed)
            .filter_map(|e| e.level.ttl().map(|ttl| e.created_at + ttl))
            .min()
    }

    /// Marks expired non-sticky toasts as dismissed so steady-state frames never re-trigger work.
    /// Sticky (`Critical`) toasts remain active until explicitly dismissed.
    pub(in crate::tui) fn expire_toasts(&mut self, now: Instant) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if !entry.toast_dismissed {
                if let Some(ttl) = entry.level.ttl() {
                    if now.saturating_duration_since(entry.created_at) >= ttl {
                        entry.toast_dismissed = true;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.rev = self.rev.wrapping_add(1);
        }
        changed
    }

    pub(in crate::tui) fn dismiss_toasts(&mut self) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if !entry.toast_dismissed {
                entry.toast_dismissed = true;
                changed = true;
            }
        }
        if changed {
            self.rev = self.rev.wrapping_add(1);
        }
        changed
    }

    pub(in crate::tui) fn mark_all_read(&mut self) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if !entry.toast_dismissed {
                entry.toast_dismissed = true;
                changed = true;
            }
            if !entry.read {
                entry.read = true;
                changed = true;
            }
        }
        if changed {
            self.rev = self.rev.wrapping_add(1);
        }
        changed
    }

    pub(in crate::tui) fn clear(&mut self) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        self.entries.clear();
        self.rev = self.rev.wrapping_add(1);
        true
    }
}

fn local_hms_now() -> String {
    let epoch_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    {
        #[allow(irrefutable_let_patterns)]
        if let Ok(raw) = libc::time_t::try_from(epoch_secs) {
            let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
            let ptr = unsafe { libc::localtime_r(&raw, tm.as_mut_ptr()) };
            if !ptr.is_null() {
                let tm = unsafe { tm.assume_init() };
                return format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec);
            }
        }
    }
    let day_secs = epoch_secs.rem_euclid(86_400);
    let h = day_secs / 3600;
    let m = (day_secs % 3600) / 60;
    let s = day_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// First non-empty single-line preview of an alert message.
fn single_line_summary(message: &str) -> String {
    let mut out = String::new();
    for line in message.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(trimmed);
        if out.len() >= 180 {
            break;
        }
    }
    if out.is_empty() {
        "Unknown error".into()
    } else {
        out
    }
}

/// Word/char wrap plain text into lines fitting within `max_w` display columns.
fn wrap_plain(text: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for word in raw_line.split_inclusive(char::is_whitespace) {
            let word_w = word.width();
            if cur_w > 0 && cur_w + word_w > max_w {
                out.push(cur.trim_end().to_owned());
                cur.clear();
                cur_w = 0;
            }
            if word_w <= max_w {
                cur.push_str(word);
                cur_w += word_w;
            } else {
                for ch in word.chars() {
                    let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
                    if cur_w > 0 && cur_w + cw > max_w {
                        out.push(cur);
                        cur = String::new();
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        }
        if !cur.is_empty() {
            out.push(cur.trim_end().to_owned());
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

// ---------------------------------------------------------------------------
// Layer 1: Right-Corner Floating Toast
// ---------------------------------------------------------------------------

pub(in crate::tui) fn toast_placement(
    alerts: &AlertStore,
    workspace: Rect,
    now: Instant,
) -> Option<Placement> {
    if workspace.w < 24 || workspace.h < 4 {
        return None;
    }
    let active = alerts.active_toasts(now);
    if active.is_empty() {
        return None;
    }
    let total = alerts.active_toast_total(now);
    let max_w = ((usize::from(workspace.w) * 45) / 100).clamp(28, 48);
    let box_w = max_w.min(usize::from(workspace.w.saturating_sub(1))) as u16;
    let inner_w = usize::from(box_w.saturating_sub(4)).max(8);
    let body_rows: u16 = if active.len() == 1 {
        let entry = active[0];
        let summary = format!("[{}] {}", entry.source, entry.toast_text());
        let wrapped = wrap_plain(&summary, inner_w);
        wrapped.len().clamp(1, 2) as u16
    } else {
        let extra = usize::from(total > active.len());
        (active.len() + extra).min(4) as u16
    };
    let box_h = (body_rows + 2).min(workspace.h);
    if box_h < 3 || box_w < 16 {
        return None;
    }
    Some(Placement::CornerToast {
        corner: DEFAULT_TOAST_CORNER,
        w: box_w,
        h: box_h,
    })
}

pub(in crate::tui) fn paint_toast(
    alerts: &AlertStore,
    now: Instant,
    canvas: &mut Canvas<'_>,
    rect: Rect,
    hit_map: &mut HitMap,
    theme: &Theme,
) {
    if rect.w < 12 || rect.h < 3 {
        return;
    }
    let active = alerts.active_toasts(now);
    if active.is_empty() {
        return;
    }
    let total = alerts.active_toast_total(now);
    let top_level = alerts
        .highest_active_toast_level(now)
        .unwrap_or(active[0].level);
    let border_fg = match top_level {
        AlertLevel::Error | AlertLevel::Critical => theme.danger,
        AlertLevel::Warning => theme.highlight,
        AlertLevel::Info => theme.accent,
    };
    let bg = theme.background;

    canvas.clear(theme.text.into(), bg.into());

    // Click anywhere on the toast opens the full `!` Alerts panel; top-right `×` dismisses toast.
    hit_map.push_click(rect, HitAction::OpenAlerts);
    if rect.w >= 6 {
        let close_rect = Rect::new(rect.right().saturating_sub(3), rect.y, 2, 1);
        hit_map.push_click(close_rect, HitAction::DismissToasts);
    }

    let w = usize::from(rect.w);
    let h = usize::from(rect.h);
    let inner_w = w.saturating_sub(4);

    // Top border: `╭─ ! Error ──────── ! ×╮`
    let title = if total > 1 {
        format!(" {} {} ({total}) ", top_level.icon(), top_level.label())
    } else {
        format!(" {} {} ", top_level.icon(), top_level.label())
    };
    let right_hint = " ! open ×";
    let title_w = title.width();
    let hint_w = right_hint.width();

    let mut top_line: markdown::Line = Vec::new();
    top_line.push(Span {
        text: "╭─".into(),
        face: top_level.face(),
    });
    if w >= title_w + hint_w + 4 {
        let fill = w - title_w - hint_w - 3;
        top_line.push(Span {
            text: title,
            face: top_level.face(),
        });
        top_line.push(Span {
            text: "─".repeat(fill),
            face: top_level.face(),
        });
        top_line.push(Span {
            text: " ! open ".into(),
            face: Face::MUTED,
        });
        top_line.push(Span {
            text: "×".into(),
            face: top_level.face(),
        });
        top_line.push(Span {
            text: "╮".into(),
            face: top_level.face(),
        });
    } else {
        let avail = w.saturating_sub(4);
        let clipped = clip(&title, avail);
        let fill = avail.saturating_sub(clipped.width());
        top_line.push(Span {
            text: clipped,
            face: top_level.face(),
        });
        if fill > 0 {
            top_line.push(Span {
                text: "─".repeat(fill),
                face: top_level.face(),
            });
        }
        top_line.push(Span {
            text: "×╮".into(),
            face: top_level.face(),
        });
    }
    canvas.draw_line_padded(0, 0, &top_line, theme, false, rect.w);

    // Body rows
    let body_capacity = h.saturating_sub(2);
    let mut body_lines: Vec<Vec<Span>> = Vec::with_capacity(body_capacity);
    if active.len() == 1 {
        let entry = active[0];
        let summary = format!("[{}] {}", entry.source, entry.toast_text());
        let wrapped = wrap_plain(&summary, inner_w.max(1));
        for (idx, line_text) in wrapped.iter().take(body_capacity).enumerate() {
            let is_last_clipped = idx + 1 == body_capacity && wrapped.len() > body_capacity;
            let display = if is_last_clipped {
                clip(&format!("{line_text}…"), inner_w)
            } else {
                clip(line_text, inner_w)
            };
            body_lines.push(vec![Span {
                text: display,
                face: Face::TEXT,
            }]);
        }
    } else {
        let extra = total.saturating_sub(active.len());
        let list_cap = if extra > 0 && body_capacity > 1 {
            body_capacity - 1
        } else {
            body_capacity
        };
        for entry in active.iter().take(list_cap) {
            let tag = format!("[{}] ", entry.source);
            let rem = inner_w.saturating_sub(tag.width());
            let msg = clip(&entry.toast_text(), rem);
            body_lines.push(vec![
                Span {
                    text: clip(&tag, inner_w),
                    face: entry.level.face(),
                },
                Span {
                    text: msg,
                    face: Face::TEXT,
                },
            ]);
        }
        if extra > 0 && body_lines.len() < body_capacity {
            body_lines.push(vec![Span {
                text: clip(&format!("+{extra} more · press ! to inspect"), inner_w),
                face: Face::MUTED,
            }]);
        }
    }

    for row_idx in 0..body_capacity {
        let y = 1 + row_idx as u16;
        canvas.draw_str(0, y, "│ ", border_fg.into(), bg.into(), StyleBits::NONE);
        if let Some(spans) = body_lines.get(row_idx) {
            canvas.draw_line(2, y, spans, theme, false);
        }
        canvas.draw_str(
            rect.w.saturating_sub(2),
            y,
            " │",
            border_fg.into(),
            bg.into(),
            StyleBits::NONE,
        );
    }

    // Bottom border
    let bottom = format!("╰{}╯", "─".repeat(w.saturating_sub(2)));
    canvas.draw_str(
        0,
        (h - 1) as u16,
        &bottom,
        border_fg.into(),
        bg.into(),
        StyleBits::NONE,
    );
}

// ---------------------------------------------------------------------------
// Layer 2: `!` Large Alerts Overlay
// ---------------------------------------------------------------------------

const ALERTS_SPLIT_MIN_WIDTH: usize = 88;

#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct AlertsOverlay {
    pub selected: usize,
    pub detail_scroll: usize,
}

impl AlertsOverlay {
    pub(in crate::tui) fn new() -> Self {
        Self::default()
    }

    pub(in crate::tui) fn placement(&self, workspace: Rect) -> Placement {
        if workspace.h < 3 {
            return Placement::BottomAnchored { max_h: workspace.h };
        }
        let desired = ((usize::from(workspace.h) * 3) / 4)
            .max(12)
            .min(usize::from(workspace.h));
        Placement::BottomAnchored {
            max_h: desired as u16,
        }
    }

    pub(in crate::tui) fn move_selection(&mut self, up: bool, len: usize) {
        let prev = self.selected;
        move_index(&mut self.selected, len, up);
        if self.selected != prev {
            self.detail_scroll = 0;
        }
    }

    pub(in crate::tui) fn page_selection(&mut self, up: bool, step: usize, len: usize) {
        if len == 0 {
            self.selected = 0;
            self.detail_scroll = 0;
            return;
        }
        let prev = self.selected;
        self.selected = if up {
            self.selected.saturating_sub(step)
        } else {
            self.selected.saturating_add(step).min(len - 1)
        };
        if self.selected != prev {
            self.detail_scroll = 0;
        }
    }

    pub(in crate::tui) fn jump_edge(&mut self, top: bool, len: usize) {
        let prev = self.selected;
        self.selected = if top || len == 0 { 0 } else { len - 1 };
        if self.selected != prev {
            self.detail_scroll = 0;
        }
    }

    pub(in crate::tui) fn scroll_detail(&mut self, up: bool, lines: usize, max_scroll: usize) {
        let current = self.detail_scroll.min(max_scroll);
        self.detail_scroll = if up {
            current.saturating_sub(lines)
        } else {
            current.saturating_add(lines).min(max_scroll)
        };
    }

    pub(in crate::tui) fn select_index(&mut self, idx: usize, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let target = idx.min(len - 1);
        if self.selected != target {
            self.selected = target;
            self.detail_scroll = 0;
            true
        } else {
            false
        }
    }

    /// Computes `(list_rect, detail_rect)` inside `overlay_rect` for non-empty alert lists.
    fn pane_rects(&self, alerts_len: usize, overlay_rect: Rect) -> (Option<Rect>, Option<Rect>) {
        if overlay_rect.h < 2 || overlay_rect.w == 0 || alerts_len == 0 {
            return (None, None);
        }
        let body_y = overlay_rect.y + 1;
        let body_h_u16 = overlay_rect.h - 1;
        let w = usize::from(overlay_rect.w);
        let body_h = usize::from(body_h_u16);
        if w >= ALERTS_SPLIT_MIN_WIDTH && body_h >= 3 {
            let left_w = ((w * 38) / 100).clamp(28, 44).min(w.saturating_sub(20)) as u16;
            let right_x = overlay_rect.x + left_w + 1;
            let right_w = overlay_rect.w.saturating_sub(left_w + 1);
            let list =
                (left_w > 0).then_some(Rect::new(overlay_rect.x, body_y, left_w, body_h_u16));
            let detail = (right_w > 0).then_some(Rect::new(right_x, body_y, right_w, body_h_u16));
            (list, detail)
        } else {
            let list_h = if body_h <= 4 {
                body_h
            } else {
                (body_h / 2).clamp(2, 6).min(alerts_len.max(1))
            } as u16;
            let list =
                (list_h > 0).then_some(Rect::new(overlay_rect.x, body_y, overlay_rect.w, list_h));
            let detail = if body_h > usize::from(list_h) + 1 {
                let detail_y = body_y + list_h + 1;
                let detail_h = overlay_rect.bottom().saturating_sub(detail_y);
                (detail_h > 0).then_some(Rect::new(
                    overlay_rect.x,
                    detail_y,
                    overlay_rect.w,
                    detail_h,
                ))
            } else {
                None
            };
            (list, detail)
        }
    }

    pub(in crate::tui) fn is_in_detail_pane(
        &self,
        alerts_len: usize,
        overlay_rect: Rect,
        column: u16,
        row: u16,
    ) -> bool {
        let (_, detail) = self.pane_rects(alerts_len, overlay_rect);
        detail.is_some_and(|r| r.contains(column, row))
    }

    pub(in crate::tui) fn list_index_at(
        &self,
        alerts_len: usize,
        overlay_rect: Rect,
        column: u16,
        row: u16,
    ) -> Option<usize> {
        let (list_rect, _) = self.pane_rects(alerts_len, overlay_rect);
        let list_rect = list_rect?;
        if !list_rect.contains(column, row) {
            return None;
        }
        let height = usize::from(list_rect.h);
        if height == 0 {
            return None;
        }
        let selected = self.selected.min(alerts_len.saturating_sub(1));
        let start = if selected >= height {
            selected + 1 - height
        } else {
            0
        };
        let idx = start + usize::from(row - list_rect.y);
        (idx < alerts_len).then_some(idx)
    }

    pub(in crate::tui) fn detail_max_scroll(
        &self,
        alerts: &AlertStore,
        overlay_rect: Rect,
    ) -> usize {
        if alerts.is_empty() {
            return 0;
        }
        let (_, Some(detail_rect)) = self.pane_rects(alerts.len(), overlay_rect) else {
            return 0;
        };
        let width = usize::from(detail_rect.w);
        let height = usize::from(detail_rect.h);
        if width < 4 || height <= 1 {
            return 0;
        }
        let inner_w = width.saturating_sub(2).max(1);
        let header_rows = if height >= 3 { 2 } else { 1 };
        let body_h = height.saturating_sub(header_rows);
        let selected = self.selected.min(alerts.len() - 1);
        let Some(entry) = alerts.get(selected) else {
            return 0;
        };
        let wrapped = wrap_plain(&entry.message, inner_w);
        wrapped.len().saturating_sub(body_h)
    }

    /// Returns the sub-rectangle (left list pane or right/bottom detail pane) containing
    /// `(column, row)` so mouse drag-selection stays scoped cleanly without pulling in dividers.
    pub(in crate::tui) fn selection_region(
        &self,
        alerts_len: usize,
        overlay_rect: Rect,
        column: u16,
        row: u16,
    ) -> Option<Rect> {
        if overlay_rect.h < 2
            || overlay_rect.w == 0
            || !overlay_rect.contains(column, row)
            || row == overlay_rect.y
        {
            return None;
        }
        if alerts_len == 0 {
            return Some(Rect::new(
                overlay_rect.x,
                overlay_rect.y + 1,
                overlay_rect.w,
                overlay_rect.h - 1,
            ));
        }
        let (list, detail) = self.pane_rects(alerts_len, overlay_rect);
        if let Some(r) = list.filter(|r| r.contains(column, row)) {
            return Some(r);
        }
        detail.filter(|r| r.contains(column, row))
    }

    pub(in crate::tui) fn render(
        &self,
        alerts: &AlertStore,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.h < 2 || rect.w == 0 {
            return None;
        }
        canvas.clear(theme.text.into(), theme.background.into());
        let w = usize::from(rect.w);
        let body_h = usize::from(rect.h.saturating_sub(1));

        // Header rule (matches Shortcuts overlay style)
        let title = if alerts.is_empty() {
            " Alerts ".to_owned()
        } else {
            format!(" Alerts ({}) ", alerts.len())
        };
        let controls = if alerts.is_empty() {
            " Esc / ! close ".to_owned()
        } else {
            " ↑↓ select · [/] scroll · c copy · x clear · Esc/! close ".to_owned()
        };
        let mut header_line: markdown::Line = Vec::new();
        let title_w = title.width();
        let ctrl_w = controls.width();
        if w >= title_w + ctrl_w + 4 {
            let mid = w - title_w - ctrl_w - 2;
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: title,
                face: Face::DANGER_BOLD,
            });
            header_line.push(Span {
                text: "─".repeat(mid),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: controls,
                face: Face::MUTED,
            });
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
        } else if w >= title_w + 2 {
            let right_rules = w - title_w - 1;
            header_line.push(Span {
                text: "─".into(),
                face: Face::SUBTLE,
            });
            header_line.push(Span {
                text: title,
                face: Face::DANGER_BOLD,
            });
            header_line.push(Span {
                text: "─".repeat(right_rules),
                face: Face::SUBTLE,
            });
        } else {
            header_line.push(Span {
                text: clip(" Alerts", w),
                face: Face::DANGER_BOLD,
            });
        }
        canvas.draw_line_padded(0, 0, &header_line, theme, false, rect.w);

        if alerts.is_empty() {
            if body_h >= 1 {
                canvas.draw_str(
                    2,
                    1,
                    &clip("No recent errors or notices.", w.saturating_sub(2)),
                    theme.muted.into(),
                    theme.background.into(),
                    StyleBits::NONE,
                );
            }
            if body_h >= 3 {
                canvas.draw_str(
                    2,
                    3,
                    &clip(
                        "Non-intrusive alerts (such as /usage updates and errors) appear here without splitting tool output.",
                        w.saturating_sub(2),
                    ),
                    theme.subtle.into(),
                    theme.background.into(),
                    StyleBits::NONE,
                );
            }
            return None;
        }

        let selected = self.selected.min(alerts.len() - 1);
        if w >= ALERTS_SPLIT_MIN_WIDTH && body_h >= 3 {
            let left_w = ((w * 38) / 100).clamp(28, 44).min(w.saturating_sub(20));
            let right_x = (left_w + 1) as u16;
            let right_w = w.saturating_sub(left_w + 1);
            self.paint_list(alerts, selected, canvas, 0, 1, left_w, body_h, theme);
            canvas.draw_vline(
                left_w as u16,
                1,
                body_h as u16,
                '│',
                theme.subtle.into(),
                theme.background.into(),
            );
            if let Some(entry) = alerts.get(selected) {
                self.paint_detail(entry, canvas, right_x, 1, right_w, body_h, theme);
            }
        } else {
            let list_h = if body_h <= 4 {
                body_h
            } else {
                (body_h / 2).clamp(2, 6).min(alerts.len().max(1))
            };
            self.paint_list(alerts, selected, canvas, 0, 1, w, list_h, theme);
            if body_h > list_h + 1 {
                let sep_y = 1 + list_h as u16;
                canvas.draw_hline(
                    0,
                    sep_y,
                    rect.w,
                    '─',
                    theme.subtle.into(),
                    theme.background.into(),
                );
                let detail_h = body_h.saturating_sub(list_h + 1);
                if let Some(entry) = alerts.get(selected) {
                    self.paint_detail(entry, canvas, 0, sep_y + 1, w, detail_h, theme);
                }
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_list(
        &self,
        alerts: &AlertStore,
        selected: usize,
        canvas: &mut Canvas<'_>,
        x: u16,
        y: u16,
        width: usize,
        height: usize,
        theme: &Theme,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let total = alerts.len();
        let start = if selected >= height {
            selected + 1 - height
        } else {
            0
        };
        for (row, idx) in (start..total.min(start + height)).enumerate() {
            let Some(entry) = alerts.get(idx) else {
                break;
            };
            let row_y = y + row as u16;
            let is_sel = idx == selected;
            let summary = entry.toast_text();
            if is_sel {
                let row_text = clip(
                    &format!(" › {} [{}] {}", entry.timestamp, entry.source, summary),
                    width,
                );
                canvas.fill_rect(
                    Rect::new(x, row_y, width as u16, 1),
                    ' ',
                    theme.selected_text.into(),
                    theme.selected_background.into(),
                    StyleBits::NONE,
                );
                canvas.draw_str(
                    x,
                    row_y,
                    &row_text,
                    theme.selected_text.into(),
                    theme.selected_background.into(),
                    StyleBits::BOLD,
                );
            } else {
                let prefix = format!(
                    " {} {} [{}] ",
                    entry.level.icon(),
                    entry.timestamp,
                    entry.source
                );
                let rem = width.saturating_sub(prefix.width());
                let line = vec![
                    Span {
                        text: format!(" {} ", entry.level.icon()),
                        face: entry.level.face(),
                    },
                    Span {
                        text: format!("{} ", entry.timestamp),
                        face: Face::MUTED,
                    },
                    Span {
                        text: format!("[{}] ", entry.source),
                        face: Face::ACCENT,
                    },
                    Span {
                        text: clip(&summary, rem),
                        face: Face::TEXT,
                    },
                ];
                canvas.draw_line_padded(x, row_y, &line, theme, false, width as u16);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_detail(
        &self,
        entry: &AlertEntry,
        canvas: &mut Canvas<'_>,
        x: u16,
        y: u16,
        width: usize,
        height: usize,
        theme: &Theme,
    ) {
        if width < 4 || height == 0 {
            return;
        }
        let pad_x = x + 1;
        let inner_w = width.saturating_sub(2);

        // Metadata header row
        let meta = vec![
            Span {
                text: format!("{} ", entry.level.label()),
                face: entry.level.face(),
            },
            Span {
                text: format!("· {} · {}", entry.source, entry.timestamp),
                face: Face::MUTED,
            },
        ];
        canvas.draw_line_padded(pad_x, y, &meta, theme, false, inner_w as u16);
        if height == 1 {
            return;
        }

        let body_y = if height >= 3 {
            canvas.draw_hline(
                pad_x,
                y + 1,
                inner_w as u16,
                '─',
                theme.subtle.into(),
                theme.background.into(),
            );
            y + 2
        } else {
            y + 1
        };
        let body_h = height.saturating_sub(usize::from(body_y - y));
        let wrapped = wrap_plain(&entry.message, inner_w.max(1));
        let max_scroll = wrapped.len().saturating_sub(body_h);
        let scroll = self.detail_scroll.min(max_scroll);
        for (i, line) in wrapped.iter().skip(scroll).take(body_h).enumerate() {
            canvas.draw_str(
                pad_x,
                body_y + i as u16,
                &clip(line, inner_w),
                theme.text.into(),
                theme.background.into(),
                StyleBits::NONE,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_store_tracks_per_level_ttls_sticky_critical_and_ring_capacity() {
        let mut store = AlertStore::default();
        let t0 = Instant::now();
        let id_info = store.push_at(AlertLevel::Info, "usage", "info msg", t0);
        let id_warn = store.push_at(AlertLevel::Warning, "usage", "warn msg", t0);
        let id_err = store.push_at(AlertLevel::Error, "usage", "err msg", t0);
        let id_crit = store.push_at(AlertLevel::Critical, "usage", "crit msg", t0);
        assert!(id_crit > id_err && id_err > id_warn && id_warn > id_info);
        assert_eq!(store.len(), 4);
        assert_eq!(store.entries()[0].id, id_crit, "newest alert must be first");

        // Info is excluded from unread badge count; Warning/Error/Critical are counted.
        assert_eq!(store.unread_badge_count(), 3);
        assert_eq!(store.highest_unread_level(), Some(AlertLevel::Critical));
        assert_eq!(
            store.highest_active_toast_level(t0),
            Some(AlertLevel::Critical)
        );

        // Earliest expiry is Info at t0 + 5s (Critical is sticky and skipped).
        assert_eq!(store.next_toast_expiry(), Some(t0 + Duration::from_secs(5)));

        // At t0 + 5s: Info expires, Warning (6s) / Error (8s) / Critical (sticky) remain.
        let t5 = t0 + Duration::from_secs(5);
        assert!(store.expire_toasts(t5));
        assert_eq!(store.active_toast_total(t5), 3);
        assert_eq!(store.next_toast_expiry(), Some(t0 + Duration::from_secs(6)));

        // At t0 + 6s: Warning expires, Error (8s) / Critical (sticky) remain.
        let t6 = t0 + Duration::from_secs(6);
        assert!(store.expire_toasts(t6));
        assert_eq!(store.active_toast_total(t6), 2);
        assert_eq!(store.next_toast_expiry(), Some(t0 + Duration::from_secs(8)));

        // At t0 + 8s: Error expires, only sticky Critical remains and next_toast_expiry is None.
        let t8 = t0 + Duration::from_secs(8);
        assert!(store.expire_toasts(t8));
        assert_eq!(store.active_toast_total(t8), 1);
        assert_eq!(store.active_toasts(t8)[0].id, id_crit);
        assert_eq!(store.next_toast_expiry(), None);

        // Sticky Critical never auto-expires even much later.
        let t60 = t0 + Duration::from_secs(60);
        assert!(!store.expire_toasts(t60));
        assert_eq!(store.active_toast_total(t60), 1);
        assert_eq!(
            store.unread_badge_count(),
            3,
            "expiry does not clear unread badge"
        );

        // Manual dismiss hides even sticky Critical toasts.
        assert!(store.dismiss_toasts());
        assert!(store.active_toasts(t60).is_empty());
        assert!(!store.dismiss_toasts());

        // Opening alerts (`mark_all_read`) clears unread badge and hides sticky toasts.
        store.push_at(AlertLevel::Critical, "usage", "sticky again", t60);
        assert_eq!(store.active_toast_total(t60), 1);
        assert!(store.mark_all_read());
        assert_eq!(store.unread_badge_count(), 0);
        assert_eq!(store.highest_unread_level(), None);
        assert!(store.active_toasts(t60).is_empty());

        // Ring capacity caps at MAX_ALERTS.
        for i in 0..(MAX_ALERTS + 10) {
            store.push_at(AlertLevel::Error, "usage", &format!("err {i}"), t60);
        }
        assert_eq!(store.len(), MAX_ALERTS);
    }

    #[test]
    fn info_does_not_count_for_badge_and_badge_color_tracks_highest_severity() {
        let mut store = AlertStore::default();
        let t0 = Instant::now();

        store.push_at(AlertLevel::Info, "usage", "Left:≈80%", t0);
        assert_eq!(store.unread_badge_count(), 0);
        assert_eq!(store.highest_unread_level(), None);
        assert_eq!(store.active_toast_total(t0), 1);

        store.push_at(AlertLevel::Warning, "usage", "Left:≈8%", t0);
        assert_eq!(store.unread_badge_count(), 1);
        assert_eq!(store.highest_unread_level(), Some(AlertLevel::Warning));
        assert_eq!(AlertLevel::Warning.badge_face(), Face::HIGHLIGHT_BOLD);

        store.push_at(AlertLevel::Error, "usage", "scrape failed", t0);
        assert_eq!(store.unread_badge_count(), 2);
        assert_eq!(store.highest_unread_level(), Some(AlertLevel::Error));
        assert_eq!(AlertLevel::Error.badge_face(), Face::DANGER_BOLD);
        assert_eq!(AlertLevel::Critical.badge_face(), Face::DANGER_BOLD);
    }

    #[test]
    fn replacing_active_info_toast_deduplicates_same_source_and_preserves_summary_and_history() {
        let mut store = AlertStore::default();
        let t0 = Instant::now();

        let id1 = store.push_with_options(
            AlertLevel::Info,
            "usage",
            Some("Left:≈80%"),
            "Full usage report #1\nLine 2",
            true,
            false,
            t0,
        );
        let id_other = store.push_with_options(
            AlertLevel::Info,
            "status",
            Some("Connected"),
            "Daemon connected",
            true,
            false,
            t0,
        );
        let id_crit = store.push_with_options(
            AlertLevel::Critical,
            "usage",
            Some("Limit reached"),
            "Quota exhausted",
            true,
            false,
            t0,
        );
        let active_after_crit: Vec<u64> = store.active_toasts(t0).iter().map(|e| e.id).collect();
        assert_eq!(active_after_crit, vec![id_crit, id_other]);

        // Quota recovery (`Info` from `"usage"`) also dismisses prior sticky `Critical` toast.
        let id2 = store.push_with_options(
            AlertLevel::Info,
            "usage",
            Some("Left:≈75%"),
            "Full usage report #2\nLine 2",
            true,
            false,
            t0 + Duration::from_secs(1),
        );
        let active_ids: Vec<u64> = store
            .active_toasts(t0 + Duration::from_secs(1))
            .iter()
            .map(|e| e.id)
            .collect();
        assert_eq!(active_ids, vec![id2, id_other]);
        assert!(!active_ids.contains(&id1));
        assert!(!active_ids.contains(&id_crit));
        assert_eq!(store.len(), 4, "history retains replaced entries");
        assert_eq!(store.get(0).unwrap().toast_text(), "Left:≈75%");
        assert!(store
            .get(0)
            .unwrap()
            .message
            .contains("Full usage report #2"));
    }
}
