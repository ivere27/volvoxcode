//! Transcript viewport scroll offset, bottom-anchor compensation, and unread-below tracking.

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
