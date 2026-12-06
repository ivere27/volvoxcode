use super::{ScrollBottomBadge, SelectionTarget, State};
use crate::tui::{
    dirty::DirtyFlags,
    inspector,
    layout::{preset, InspectorMode, PaneId, Rect},
    transcript::{SplitCacheKey, TranscriptLines},
};
use std::collections::VecDeque;

impl State {
    pub(in crate::tui) fn transcript_lines_for_rect(
        &self,
        rect: Rect,
        side_split: bool,
        spinner: &str,
    ) -> (TranscriptLines, Option<(u16, u16)>, SplitCacheKey) {
        let viewport = usize::from(rect.h);
        let inline_split = if !side_split && self.layout.inspector.mode == InspectorMode::Inline {
            preset::inline_split_rects(rect, &self.layout.inspector).map(|(l, _, r)| (l.w, r.w))
        } else {
            None
        };
        let split_active = side_split || inline_split.is_some();
        let wrap_width = usize::from(rect.w);
        let block_left_width = if let Some((left_w, _)) = inline_split {
            usize::from(left_w)
        } else if side_split {
            usize::from(rect.w)
        } else {
            usize::from(rect.w).saturating_sub(1)
        };
        let split_key = if self.tool_blocks.is_empty() {
            SplitCacheKey::default()
        } else {
            SplitCacheKey {
                block_left_width,
                split_active,
                inline_split_left: inline_split.map_or(0, |(l, _)| l),
                inline_split_right: inline_split.map_or(0, |(_, r)| r),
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
            &self.turn.stream,
            wrap_width,
            &self.tool_blocks,
            &self.turn.tool_approvals,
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
        let w = (width as u16).max(12);
        let (rect, side_split) = self
            .solve_layout_with_editor(w, 24)
            .map(|(solved, _, _)| {
                let side = solved.pane(PaneId::Inspector).is_some() && solved.zoomed.is_none();
                let rect = solved.pane(PaneId::Transcript).unwrap_or(solved.workspace);
                (rect, side)
            })
            .unwrap_or((Rect::new(0, 0, w, 21), false));
        self.transcript_lines_for_rect(rect, side_split, "⠋")
            .0
            .to_vec()
    }

    pub(in crate::tui) fn reset_scroll(&mut self) {
        self.scroll.reset();
        self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::HINT;
    }

    pub(in crate::tui) fn set_scroll_relative(&mut self, next: usize) {
        self.scroll.set_relative(next);
        self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::HINT;
    }

    pub(in crate::tui) fn scroll_bottom_badge(&self) -> ScrollBottomBadge {
        if !self.scroll.has_unread_below {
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
        self.scroll.sync_anchor(
            current_lines,
            evicted_lines,
            wrap_width,
            visible_stream_len,
            self.transcript.revision(),
            self.tool_blocks.content_rev(),
            self.frame.effective_scroll,
            self.turn.active.is_some(),
        );
    }

    pub(in crate::tui) fn scroll_transcript(
        &mut self,
        up: bool,
        lines: usize,
        width: usize,
        height: usize,
    ) {
        let computed = self.solve_layout_with_editor(width as u16, height as u16);
        let transcript_rect = computed
            .as_ref()
            .and_then(|(solved, _, _)| solved.pane(PaneId::Transcript));
        let viewport = transcript_rect.map_or(1, |r| usize::from(r.h).max(1));
        if self.frame.selection.is_some()
            && self.frame.selection_target == SelectionTarget::Transcript
        {
            self.scroll_selection(up, lines, viewport);
            return;
        }
        // Release the previous frame's Rc snapshot so the cache can append new
        // items in-place (Rc refcount -> 1) instead of deep-copying everything.
        self.frame.all_transcript.clear();
        let (all, anchor_w) = if let (Some((solved, _, _)), Some(rect)) =
            (computed, transcript_rect)
        {
            let side_split = solved.pane(PaneId::Inspector).is_some() && solved.zoomed.is_none();
            let (all, _, _) = self.transcript_lines_for_rect(rect, side_split, "⠋");
            (all, usize::from(rect.w))
        } else {
            let empty_approvals = VecDeque::new();
            let split_key = SplitCacheKey {
                block_left_width: width.saturating_sub(1),
                ..SplitCacheKey::default()
            };
            let all = self.transcript.lines_with_blocks(
                &self.turn.stream,
                width,
                &self.tool_blocks,
                &empty_approvals,
                split_key,
                None,
                viewport,
                "⠋",
                &self.highlights,
            );
            (all, width)
        };
        let total_lines = all.len();
        let evicted_lines = all.evicted_lines();
        let visible_stream_len = all.visible_stream_len();
        self.frame.all_transcript = all;
        self.sync_scroll_anchor(total_lines, evicted_lines, anchor_w, visible_stream_len);
        let maximum = total_lines.saturating_sub(viewport);
        let current = self.scroll.offset.min(maximum);
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        }
        .min(maximum);
        self.set_scroll_relative(next);
    }
}
