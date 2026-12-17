//! Transcript viewport scroll offset, bottom-anchor compensation, and unread-below tracking.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) enum ScrollAnchor {
    /// `offset == 0` shows the first line; scrolling down increases `offset`.
    /// Used by top-aligned panes (file viewer, Shortcuts/Alerts overlays, chrome bands).
    Top,
    /// `offset == 0` shows the last line; scrolling up increases `offset`.
    /// Used by tail-following panes (Transcript, Inspector).
    Bottom,
}

/// Returns `(view_start, view_end, effective_scroll)` for either anchor orientation.
/// Also handles non-scrollable targets identically when `offset == 0`.
pub(in crate::tui) fn viewport_line_range(
    total_lines: usize,
    viewport_rows: usize,
    offset: usize,
    anchor: ScrollAnchor,
) -> (usize, usize, usize) {
    let viewport = viewport_rows.max(1);
    let max_scroll = total_lines.saturating_sub(viewport);
    let eff = offset.min(max_scroll);
    match anchor {
        ScrollAnchor::Top => (eff, (eff + viewport).min(total_lines), eff),
        ScrollAnchor::Bottom => {
            let end = total_lines.saturating_sub(eff);
            (end.saturating_sub(viewport), end, eff)
        }
    }
}

/// Computes the next clamped scroll offset when moving `lines` visually `up` or down.
pub(in crate::tui) fn step_scroll_offset(
    current: usize,
    up: bool,
    lines: usize,
    max_scroll: usize,
    anchor: ScrollAnchor,
) -> usize {
    let cur = current.min(max_scroll);
    match (anchor, up) {
        (ScrollAnchor::Top, true) | (ScrollAnchor::Bottom, false) => cur.saturating_sub(lines),
        (ScrollAnchor::Top, false) | (ScrollAnchor::Bottom, true) => {
            cur.saturating_add(lines).min(max_scroll)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum ScrollBottomBadge {
    Idle,
    NewOutput,
    Streaming,
}

impl ScrollBottomBadge {
    pub(in crate::tui) fn label(self, spinner: &str) -> String {
        match self {
            Self::Idle => "[ ↓ Jump to bottom ]".into(),
            Self::NewOutput => "[ ↓ New output ]".into(),
            Self::Streaming => format!("[ {spinner} ↓ New output ]"),
        }
    }

    pub(in crate::tui) fn compact_label(self, spinner: &str) -> String {
        match self {
            Self::Idle => "[ ↓ Bottom ]".into(),
            Self::NewOutput => "[ ↓ New ]".into(),
            Self::Streaming => format!("[ {spinner} ↓ New ]"),
        }
    }
}

#[derive(Default)]
pub(in crate::tui) struct ScrollState {
    pub offset: usize,
    pub relative: bool,
    pub anchor_width: usize,
    pub anchor_total_lines: usize,
    pub anchor_evicted_lines: u64,
    pub anchor_deficit: Option<usize>,
    pub anchor_stream_len: usize,
    pub anchor_revision: u64,
    pub anchor_tool_rev: u64,
    pub has_unread_below: bool,
}

impl ScrollState {
    pub(in crate::tui) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(in crate::tui) fn set_relative(&mut self, next: usize) {
        self.offset = next;
        self.relative = next > 0;
        self.anchor_deficit = None;
        if next == 0 {
            self.has_unread_below = false;
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::tui) fn sync_anchor(
        &mut self,
        current_lines: usize,
        evicted_lines: u64,
        wrap_width: usize,
        visible_stream_len: usize,
        current_revision: u64,
        current_tool_rev: u64,
        painted_effective_scroll: usize,
        has_active_turn: bool,
    ) {
        let content_changed =
            current_revision != self.anchor_revision || current_tool_rev != self.anchor_tool_rev;
        let anchored = self.offset > 0 || self.anchor_deficit.is_some();
        let has_valid_anchor = anchored
            && self.anchor_width > 0
            && self.anchor_total_lines > 0
            && (self.offset == painted_effective_scroll || self.relative);
        if has_valid_anchor {
            if self.anchor_width == wrap_width {
                let evicted_delta = evicted_lines.saturating_sub(self.anchor_evicted_lines);
                let adjusted_lines = (current_lines as u64).saturating_add(evicted_delta);
                let anchor_lines = self.anchor_total_lines as u64;
                if adjusted_lines > anchor_lines {
                    let delta =
                        usize::try_from(adjusted_lines - anchor_lines).unwrap_or(usize::MAX);
                    if let Some(deficit) = self.anchor_deficit {
                        if delta > deficit {
                            self.offset = self.offset.saturating_add(delta - deficit);
                            self.anchor_deficit = None;
                        } else {
                            self.anchor_deficit = Some(deficit - delta);
                        }
                    } else {
                        self.offset = self.offset.saturating_add(delta);
                    }
                    if visible_stream_len > 0 || content_changed {
                        self.has_unread_below = true;
                    }
                } else if adjusted_lines < anchor_lines {
                    let delta =
                        usize::try_from(anchor_lines - adjusted_lines).unwrap_or(usize::MAX);
                    if let Some(deficit) = self.anchor_deficit {
                        self.anchor_deficit = Some(deficit.saturating_add(delta));
                    } else if delta >= self.offset {
                        self.anchor_deficit = Some(delta - self.offset);
                        self.offset = 0;
                    } else {
                        self.offset -= delta;
                    }
                    if content_changed || visible_stream_len > self.anchor_stream_len {
                        self.has_unread_below = true;
                    }
                } else if visible_stream_len > self.anchor_stream_len || content_changed {
                    self.has_unread_below = true;
                }
            } else {
                self.anchor_deficit = None;
                if content_changed || visible_stream_len > self.anchor_stream_len {
                    self.has_unread_below = true;
                }
            }
        } else {
            self.anchor_deficit = None;
        }
        if !has_active_turn {
            self.anchor_deficit = None;
        }
        if self.offset == 0 && self.anchor_deficit.is_none() {
            self.has_unread_below = false;
        }
        self.anchor_total_lines = current_lines;
        self.anchor_evicted_lines = evicted_lines;
        self.anchor_width = wrap_width;
        self.anchor_stream_len = visible_stream_len;
        self.anchor_revision = current_revision;
        self.anchor_tool_rev = current_tool_rev;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_line_range_handles_top_and_bottom_anchors_and_clamping() {
        // Bottom anchor (Transcript / Inspector): offset 0 shows tail, offset increases upward.
        assert_eq!(
            viewport_line_range(50, 10, 0, ScrollAnchor::Bottom),
            (40, 50, 0)
        );
        assert_eq!(
            viewport_line_range(50, 10, 5, ScrollAnchor::Bottom),
            (35, 45, 5)
        );
        assert_eq!(
            viewport_line_range(50, 10, 999, ScrollAnchor::Bottom),
            (0, 10, 40)
        );
        // Short content (`total_lines <= viewport_rows`) clamps offset to 0.
        assert_eq!(
            viewport_line_range(6, 10, 5, ScrollAnchor::Bottom),
            (0, 6, 0)
        );
        assert_eq!(
            viewport_line_range(0, 10, 3, ScrollAnchor::Bottom),
            (0, 0, 0)
        );
        // Zero viewport_rows clamps viewport to 1.
        assert_eq!(
            viewport_line_range(10, 0, 2, ScrollAnchor::Bottom),
            (7, 8, 2)
        );

        // Top anchor (file viewer / overlays / chrome): offset 0 shows head, offset increases downward.
        assert_eq!(
            viewport_line_range(50, 10, 0, ScrollAnchor::Top),
            (0, 10, 0)
        );
        assert_eq!(
            viewport_line_range(50, 10, 5, ScrollAnchor::Top),
            (5, 15, 5)
        );
        assert_eq!(
            viewport_line_range(50, 10, 999, ScrollAnchor::Top),
            (40, 50, 40)
        );
        assert_eq!(viewport_line_range(6, 10, 5, ScrollAnchor::Top), (0, 6, 0));
        assert_eq!(viewport_line_range(0, 10, 3, ScrollAnchor::Top), (0, 0, 0));
        assert_eq!(viewport_line_range(10, 0, 2, ScrollAnchor::Top), (2, 3, 2));
    }

    #[test]
    fn step_scroll_offset_respects_anchor_direction_and_bounds() {
        // Bottom anchor: visual up increases offset, visual down decreases offset.
        assert_eq!(step_scroll_offset(0, true, 3, 20, ScrollAnchor::Bottom), 3);
        assert_eq!(
            step_scroll_offset(19, true, 5, 20, ScrollAnchor::Bottom),
            20
        );
        assert_eq!(step_scroll_offset(5, false, 3, 20, ScrollAnchor::Bottom), 2);
        assert_eq!(step_scroll_offset(2, false, 5, 20, ScrollAnchor::Bottom), 0);
        // Oversized current offset clamps before stepping.
        assert_eq!(
            step_scroll_offset(99, false, 3, 20, ScrollAnchor::Bottom),
            17
        );

        // Top anchor: visual up decreases offset, visual down increases offset.
        assert_eq!(step_scroll_offset(0, false, 3, 20, ScrollAnchor::Top), 3);
        assert_eq!(step_scroll_offset(19, false, 5, 20, ScrollAnchor::Top), 20);
        assert_eq!(step_scroll_offset(5, true, 3, 20, ScrollAnchor::Top), 2);
        assert_eq!(step_scroll_offset(2, true, 5, 20, ScrollAnchor::Top), 0);
        assert_eq!(step_scroll_offset(99, true, 3, 20, ScrollAnchor::Top), 17);
    }
}
