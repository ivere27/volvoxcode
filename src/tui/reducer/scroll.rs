use super::{ScrollBottomBadge, SelectionTarget, State};
use crate::tui::{
    inspector,
    layout::{FrameLayout, HorizontalSplit, InspectorMode},
    transcript::{SplitCacheKey, TranscriptLines},
};
use std::collections::VecDeque;

impl State {
    pub(in crate::tui) fn transcript_lines_for(
        &self,
        layout: FrameLayout,
        spinner: &str,
    ) -> (TranscriptLines, Option<HorizontalSplit>, SplitCacheKey) {
        let viewport = usize::from(layout.transcript.len);
        let side_split = layout.inspector_rect.is_some();
        let inline_split = if self.layout.inspector.mode == InspectorMode::Inline {
            HorizontalSplit::compute(layout.width, &self.layout.inspector)
        } else {
            None
        };
        let split_active = side_split || inline_split.is_some();
        let wrap_width = if side_split {
            usize::from(layout.transcript_left.len)
        } else {
            usize::from(layout.width)
        };
        let block_left_width = if let Some(split) = inline_split {
            usize::from(split.left.len)
        } else if side_split {
            usize::from(layout.transcript_left.len)
        } else {
            usize::from(layout.width).saturating_sub(1)
        };
        let split_key = if self.tool_blocks.is_empty() {
            SplitCacheKey::default()
        } else {
            SplitCacheKey {
                block_left_width,
                split_active,
                inline_split_left: inline_split.map_or(0, |s| s.left.len),
                inline_split_right: inline_split.map_or(0, |s| s.right.len),
                after_turn: self.layout.inspector.after_turn,
                thoughts_cfg: self.thoughts_config,
                min_block_rows: if inline_split.is_some() {
                    inspector::sealed_expanded_block_rows(viewport)
                } else {
                    0
                },
            }
        };
        let lines = self.transcript.lines_with_blocks(
            &self.stream,
            wrap_width,
            &self.tool_blocks,
            &self.tool_approvals,
            split_key,
            inline_split,
            viewport,
            spinner,
            &self.highlights,
        );
        (lines, inline_split, split_key)
    }

    #[cfg(test)]
    pub(in crate::tui) fn transcript_lines(&self, width: usize) -> Vec<crate::tui::markdown::Line> {
        let layout = self
            .compute_layout(width as u16, 24)
            .map(|(l, _)| l)
            .unwrap_or_else(|| {
                FrameLayout::compute_with_inspector(
                    &self.layout,
                    (width as u16).max(12),
                    24,
                    1,
                    (0, 0),
                    0,
                    0,
                    !self.tool_blocks.is_empty(),
                )
                .unwrap()
            });
        self.transcript_lines_for(layout, "⠋").0.to_vec()
    }

    pub(in crate::tui) fn reset_scroll(&mut self) {
        self.scroll = 0;
        self.scroll_relative = false;
        self.scroll_anchor_width = 0;
        self.scroll_anchor_total_lines = 0;
        self.scroll_anchor_evicted_lines = 0;
        self.scroll_anchor_deficit = None;
        self.scroll_anchor_stream_len = 0;
        self.scroll_anchor_revision = 0;
        self.scroll_anchor_tool_rev = 0;
        self.has_unread_below = false;
    }

    pub(in crate::tui) fn set_scroll_relative(&mut self, next: usize) {
        self.scroll = next;
        self.scroll_relative = next > 0;
        self.scroll_anchor_deficit = None;
        if next == 0 {
            self.has_unread_below = false;
        }
    }

    pub(in crate::tui) fn scroll_bottom_badge(&self) -> ScrollBottomBadge {
        if !self.has_unread_below {
            ScrollBottomBadge::Idle
        } else if self.needs_animation() {
            ScrollBottomBadge::Streaming
        } else {
            ScrollBottomBadge::NewOutput
        }
    }

    pub(in crate::tui) fn sync_scroll_anchor(
        &mut self,
        current_lines: usize,
        evicted_lines: u64,
        wrap_width: usize,
        visible_stream_len: usize,
    ) {
        let current_revision = self.transcript.revision();
        let current_tool_rev = self.tool_blocks.content_rev();
        let content_changed = current_revision != self.scroll_anchor_revision
            || current_tool_rev != self.scroll_anchor_tool_rev;
        let anchored = self.scroll > 0 || self.scroll_anchor_deficit.is_some();
        let has_valid_anchor = anchored
            && self.scroll_anchor_width > 0
            && self.scroll_anchor_total_lines > 0
            && (self.scroll == self.painted_effective_scroll || self.scroll_relative);
        if has_valid_anchor {
            if self.scroll_anchor_width == wrap_width {
                let evicted_delta = evicted_lines.saturating_sub(self.scroll_anchor_evicted_lines);
                let adjusted_lines = (current_lines as u64).saturating_add(evicted_delta);
                let anchor_lines = self.scroll_anchor_total_lines as u64;
                if adjusted_lines > anchor_lines {
                    let delta =
                        usize::try_from(adjusted_lines - anchor_lines).unwrap_or(usize::MAX);
                    if let Some(deficit) = self.scroll_anchor_deficit {
                        if delta > deficit {
                            self.scroll = self.scroll.saturating_add(delta - deficit);
                            self.scroll_anchor_deficit = None;
                        } else {
                            self.scroll_anchor_deficit = Some(deficit - delta);
                        }
                    } else {
                        self.scroll = self.scroll.saturating_add(delta);
                    }
                    if visible_stream_len > 0 || content_changed {
                        self.has_unread_below = true;
                    }
                } else if adjusted_lines < anchor_lines {
                    let delta =
                        usize::try_from(anchor_lines - adjusted_lines).unwrap_or(usize::MAX);
                    if let Some(deficit) = self.scroll_anchor_deficit {
                        self.scroll_anchor_deficit = Some(deficit.saturating_add(delta));
                    } else if delta >= self.scroll {
                        self.scroll_anchor_deficit = Some(delta - self.scroll);
                        self.scroll = 0;
                    } else {
                        self.scroll -= delta;
                    }
                    if content_changed || visible_stream_len > self.scroll_anchor_stream_len {
                        self.has_unread_below = true;
                    }
                } else if visible_stream_len > self.scroll_anchor_stream_len || content_changed {
                    self.has_unread_below = true;
                }
            } else {
                self.scroll_anchor_deficit = None;
                if content_changed || visible_stream_len > self.scroll_anchor_stream_len {
                    self.has_unread_below = true;
                }
            }
        } else {
            self.scroll_anchor_deficit = None;
        }
        if self.active.is_none() {
            self.scroll_anchor_deficit = None;
        }
        if self.scroll == 0 && self.scroll_anchor_deficit.is_none() {
            self.has_unread_below = false;
        }
        self.scroll_anchor_total_lines = current_lines;
        self.scroll_anchor_evicted_lines = evicted_lines;
        self.scroll_anchor_width = wrap_width;
        self.scroll_anchor_stream_len = visible_stream_len;
        self.scroll_anchor_revision = current_revision;
        self.scroll_anchor_tool_rev = current_tool_rev;
    }

    pub(in crate::tui) fn scroll_transcript(
        &mut self,
        up: bool,
        lines: usize,
        width: usize,
        height: usize,
    ) {
        let computed = self.compute_layout(width as u16, height as u16);
        let viewport = computed
            .as_ref()
            .map_or(1, |(layout, _)| usize::from(layout.transcript.len).max(1));
        if self.selection.is_some() && self.selection_target == SelectionTarget::Transcript {
            self.scroll_selection(up, lines, viewport);
            return;
        }
        // Release the previous frame's Rc snapshot so the cache can append new
        // items in-place (Rc refcount → 1) instead of deep-copying everything.
        self.painted_all_transcript.clear();
        let (total_lines, evicted_lines, visible_stream_len, anchor_w) =
            if let Some((layout, _)) = computed {
                let (all, _, _) = self.transcript_lines_for(layout, "⠋");
                let w = if layout.inspector_rect.is_some() {
                    usize::from(layout.transcript_left.len)
                } else {
                    usize::from(layout.width)
                };
                (all.len(), all.evicted_lines(), all.visible_stream_len(), w)
            } else {
                let empty_approvals = VecDeque::new();
                let split_key = SplitCacheKey {
                    block_left_width: width.saturating_sub(1),
                    ..SplitCacheKey::default()
                };
                let all = self.transcript.lines_with_blocks(
                    &self.stream,
                    width,
                    &self.tool_blocks,
                    &empty_approvals,
                    split_key,
                    None,
                    viewport,
                    "⠋",
                    &self.highlights,
                );
                (
                    all.len(),
                    all.evicted_lines(),
                    all.visible_stream_len(),
                    width,
                )
            };
        self.sync_scroll_anchor(total_lines, evicted_lines, anchor_w, visible_stream_len);
        let maximum = total_lines.saturating_sub(viewport);
        let current = self.scroll.min(maximum);
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        }
        .min(maximum);
        self.set_scroll_relative(next);
    }
}
