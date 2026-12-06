use super::{EffectSink, LastClick, SelectionDrag, SelectionTarget, State};
use crate::tui::{
    inspector::{BlockId, BlockRowKind, InspectorBadgeAction},
    layout::{INSPECTOR_MAX_WIDTH_PCT, INSPECTOR_MIN_WIDTH_PCT},
    markdown, selection,
};
use crossterm::event::{self, MouseButton, MouseEventKind};
use std::time::{Duration, Instant};

struct InspectorSelectionTarget {
    rect: crate::tui::layout::Rect,
    header_rows: u16,
    body_rows: usize,
    body_start: usize,
    lines: Vec<markdown::Line>,
    inline_target: Option<BlockId>,
}

impl State {
    pub(in crate::tui) fn clear_selection(&mut self) {
        self.frame.clear_selection();
    }

    pub(in crate::tui) fn clear_painted_regions(&mut self) {
        if (self.scroll.offset > 0 || self.scroll.anchor_deficit.is_some())
            && self.scroll.offset == self.frame.effective_scroll
        {
            self.scroll.relative = true;
        }
        self.frame.clear_regions();
    }

    pub(in crate::tui) fn approval_mouse(
        &mut self,
        mouse: event::MouseEvent,
        sink: &mut dyn EffectSink,
    ) -> bool {
        if self.turn.tool_approvals.is_empty() || !self.allows_tool_approval() {
            return false;
        }
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return false;
        }
        let Some(buttons) = self.frame.approval_buttons else {
            return false;
        };
        if mouse.row != buttons.row {
            return false;
        }
        enum ApprovalClick {
            Approve,
            Always,
            Reject,
        }
        let click = if buttons
            .approve
            .is_some_and(|(s, e)| mouse.column >= s && mouse.column < e)
        {
            Some(ApprovalClick::Approve)
        } else if buttons
            .always
            .is_some_and(|(s, e)| mouse.column >= s && mouse.column < e)
        {
            Some(ApprovalClick::Always)
        } else if buttons
            .reject
            .is_some_and(|(s, e)| mouse.column >= s && mouse.column < e)
        {
            Some(ApprovalClick::Reject)
        } else {
            None
        };
        let Some(click) = click else {
            return false;
        };
        self.clear_selection();
        self.frame.last_click = None;
        self.frame.clipboard_notice = None;
        match click {
            ApprovalClick::Approve => {
                self.respond_tool_approval(true, sink);
            }
            ApprovalClick::Always => {
                self.respond_tool_approval_always(sink);
            }
            ApprovalClick::Reject => {
                self.respond_tool_approval(false, sink);
            }
        }
        true
    }

    pub(in crate::tui) fn scroll_wheel(&mut self, up: bool, width: usize, height: usize) {
        self.clear_selection();
        self.frame.last_click = None;
        self.frame.clipboard_notice = None;
        if self.turn.deleting_conversation.is_some() {
            return;
        }
        if self.handle_overlay_wheel(up) {
            return;
        }
        self.scroll_transcript(up, 3, width, height);
    }

    pub(in crate::tui) fn scroll_wheel_at(
        &mut self,
        up: bool,
        column: u16,
        row: u16,
        width: usize,
        height: usize,
    ) {
        if self.turn.deleting_conversation.is_some() {
            return;
        }
        if self.has_overlay() {
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            self.handle_overlay_wheel(up);
            return;
        }
        if self.frame.selection.is_some()
            && self.frame.selection_target == SelectionTarget::Transcript
        {
            let (_, _, viewport) = self.transcript_bounds();
            self.scroll_selection(up, 3, viewport);
            self.extend_transcript_selection(column, row);
            if let Some(drag) = self.frame.selection_drag.as_mut() {
                drag.moved = true;
                drag.column = column;
                drag.row = row;
            }
            return;
        }
        if self.composer.mention.is_some()
            && self
                .frame
                .layout
                .is_some_and(|layout| layout.completion.contains(row))
        {
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            self.move_mention(up);
            return;
        }
        // Right Inspector wheel (Side mode pane)
        if let Some(pane) = self
            .frame
            .inspector
            .as_ref()
            .filter(|pane| pane.rect.contains(column, row))
            .map(|pane| (pane.block_id, pane.detail_lines.len(), pane.body_rows))
        {
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            let max_scroll = pane.1.saturating_sub(pane.2.max(1));
            self.tool_blocks.scroll_block(pane.0, up, 3, max_scroll);
            return;
        }
        // Right Inspector wheel (Inline sticky block pane)
        if let Some((block_id, total, body_rows)) = self.frame.blocks.iter().find_map(|pb| {
            pb.inspector_rect
                .filter(|rect| rect.contains(column, row))
                .map(|_| {
                    (
                        pb.block_id,
                        pb.inspector_detail_lines.as_ref().map_or(0, |d| d.len()),
                        pb.inspector_body_rows,
                    )
                })
        }) {
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            let max_scroll = total.saturating_sub(body_rows.max(1));
            self.tool_blocks.scroll_block(block_id, up, 3, max_scroll);
            return;
        }
        self.scroll_wheel(up, width, height);
    }

    fn transcript_bounds(&self) -> (u16, u16, usize) {
        let fallback_start = u16::from(self.layout.show_header);
        if let Some(layout) = self.frame.layout {
            (
                layout.transcript.start,
                layout.transcript.end(),
                usize::from(layout.transcript.len).max(1),
            )
        } else {
            let len = self.frame.transcript.len().max(1);
            let end = fallback_start.saturating_add(len.min(usize::from(u16::MAX)) as u16);
            (fallback_start, end, len)
        }
    }

    pub(in crate::tui) fn selection_view_range(
        &self,
        lines_len: usize,
        viewport: usize,
    ) -> (usize, usize) {
        let viewport = viewport.max(1);
        let max_scroll = lines_len.saturating_sub(viewport);
        let effective_scroll = self.scroll.offset.min(max_scroll);
        let end = lines_len.saturating_sub(effective_scroll);
        let start = end.saturating_sub(viewport);
        (start, end)
    }

    pub(in crate::tui) fn scroll_selection(
        &mut self,
        up: bool,
        lines: usize,
        viewport: usize,
    ) -> bool {
        let Some(selection) = self.frame.selection.as_ref() else {
            return false;
        };
        if self.frame.selection_target != SelectionTarget::Transcript {
            return false;
        }
        let viewport = viewport.max(1);
        let max_scroll = selection.lines.len().saturating_sub(viewport);
        if max_scroll == 0 {
            return false;
        }
        let current = self.scroll.offset.min(max_scroll);
        let next = if up {
            current.saturating_add(lines)
        } else {
            current.saturating_sub(lines)
        }
        .min(max_scroll);
        self.set_scroll_relative(next);
        next != current
    }

    fn extend_transcript_selection(&mut self, column: u16, row: u16) {
        let (transcript_start, transcript_end, viewport) = self.transcript_bounds();
        let max_col = self
            .frame
            .layout
            .map_or(self.frame.size.0, |l| l.transcript_left.end())
            .max(1);
        let Some(selection_len) = self.frame.selection.as_ref().map(|s| s.lines.len()) else {
            return;
        };
        let (view_start, view_end) = self.selection_view_range(selection_len, viewport);
        let (sel_col, sel_row) = if row < transcript_start {
            (0, view_start)
        } else if row >= transcript_end {
            (usize::from(max_col), view_end.saturating_sub(1))
        } else {
            let abs_row = view_start + usize::from(row - transcript_start);
            if abs_row >= selection_len {
                (usize::from(max_col), selection_len.saturating_sub(1))
            } else {
                (usize::from(column.min(max_col.saturating_sub(1))), abs_row)
            }
        };
        if let Some(selection) = self.frame.selection.as_mut() {
            selection.extend(sel_col, sel_row);
        }
    }

    fn active_inspector_selection_metrics(
        &self,
    ) -> Option<(crate::tui::layout::Rect, u16, usize, usize)> {
        if let Some(target_id) = self.frame.inline_inspector_target {
            if let Some(pb) = self.frame.blocks.iter().find(|p| p.block_id == target_id) {
                if let Some(rect) = pb.inspector_rect {
                    return Some((
                        rect,
                        pb.inspector_header_rows,
                        pb.inspector_body_rows,
                        pb.inspector_body_start,
                    ));
                }
            }
        }
        self.frame
            .inspector
            .as_ref()
            .map(|pane| (pane.rect, pane.header_rows, pane.body_rows, pane.body_start))
    }

    fn extend_inspector_selection(&mut self, column: u16, row: u16) {
        let Some((rect, header_rows, body_rows, body_start)) =
            self.active_inspector_selection_metrics()
        else {
            return;
        };
        let Some(selection) = self.frame.selection.as_mut() else {
            return;
        };
        if selection.lines.is_empty() || body_rows == 0 {
            return;
        }
        let body_top = rect.row.start.saturating_add(header_rows);
        let body_bottom = body_top.saturating_add(body_rows as u16);
        let text_col_start = rect.col.start.saturating_add(1);
        let max_rel_col = usize::from(rect.col.len.saturating_sub(2));
        let (sel_col, sel_row) = if row < body_top {
            (0, body_start.min(selection.lines.len() - 1))
        } else if row >= body_bottom {
            let last_vis = (body_start + body_rows.saturating_sub(1))
                .min(selection.lines.len().saturating_sub(1));
            (max_rel_col, last_vis)
        } else {
            let rel_row = usize::from(row - body_top);
            let abs_row = (body_start + rel_row).min(selection.lines.len().saturating_sub(1));
            let rel_col = usize::from(column.saturating_sub(text_col_start)).min(max_rel_col);
            (rel_col, abs_row)
        };
        selection.extend(sel_col, sel_row);
    }

    fn target_band(&self, target: SelectionTarget) -> Option<(u16, u16, usize)> {
        let layout = self.frame.layout?;
        let (span, col_offset) = match target {
            SelectionTarget::Transcript | SelectionTarget::Inspector => return None,
            SelectionTarget::Hint => (layout.hint, 0),
            SelectionTarget::Composer => (layout.composer, 2),
            SelectionTarget::Subagents => (layout.subagents, 0),
            SelectionTarget::Footer => (layout.footer, 0),
        };
        (span.len > 0).then_some((span.start, span.end(), col_offset))
    }

    fn extend_band_selection(&mut self, column: u16, row: u16) {
        let Some((band_start, band_end, col_offset)) =
            self.target_band(self.frame.selection_target)
        else {
            return;
        };
        let Some(selection) = self.frame.selection.as_mut() else {
            return;
        };
        let (sel_col, sel_row) = if row < band_start {
            (0, 0)
        } else if row >= band_end || usize::from(row - band_start) >= selection.lines.len() {
            (
                usize::from(self.frame.size.0),
                selection.lines.len().saturating_sub(1),
            )
        } else {
            (
                usize::from(column.min(self.frame.size.0.saturating_sub(1)))
                    .saturating_sub(col_offset),
                usize::from(row - band_start),
            )
        };
        selection.extend(sel_col, sel_row);
    }

    fn hit_test_selection_target(&self, row: u16) -> Option<(SelectionTarget, u16, usize)> {
        if let Some(layout) = self.frame.layout {
            if layout.transcript.contains(row) {
                Some((SelectionTarget::Transcript, layout.transcript.start, 0))
            } else if layout.hint.contains(row) {
                Some((SelectionTarget::Hint, layout.hint.start, 0))
            } else if layout.composer.contains(row) {
                Some((SelectionTarget::Composer, layout.composer.start, 2))
            } else if layout.subagents.contains(row) {
                Some((SelectionTarget::Subagents, layout.subagents.start, 0))
            } else if layout.footer.contains(row) {
                Some((SelectionTarget::Footer, layout.footer.start, 0))
            } else {
                None
            }
        } else {
            let fallback_start = u16::from(self.layout.show_header);
            (row >= fallback_start).then_some((SelectionTarget::Transcript, fallback_start, 0))
        }
    }

    pub(in crate::tui) fn tick_selection_autoscroll(&mut self) -> bool {
        if self.frame.selection.is_none()
            || self.frame.selection_target != SelectionTarget::Transcript
        {
            return false;
        }
        let Some(drag) = self.frame.selection_drag else {
            return false;
        };
        let (transcript_start, transcript_end, viewport) = self.transcript_bounds();
        let now = Instant::now();
        let interval = Duration::from_millis(50);
        if now.saturating_duration_since(drag.last_autoscroll) < interval {
            return false;
        }
        let scrolled = if drag.row < transcript_start {
            self.scroll_selection(true, 1, viewport)
        } else if drag.row >= transcript_end {
            let step = if drag.row >= transcript_end.saturating_add(2) {
                2
            } else {
                1
            };
            self.scroll_selection(false, step, viewport)
        } else if transcript_start == 0 && drag.row == 0 && drag.moved {
            let dwell = if drag.anchor_viewport_row > 0 {
                Duration::from_millis(180)
            } else {
                Duration::from_millis(350)
            };
            if drag
                .entered_top_at
                .is_some_and(|at| now.saturating_duration_since(at) >= dwell)
            {
                self.scroll_selection(true, 1, viewport)
            } else {
                false
            }
        } else {
            false
        };
        if !scrolled {
            return false;
        }
        if let Some(drag) = self.frame.selection_drag.as_mut() {
            drag.last_autoscroll = now;
        }
        self.extend_transcript_selection(drag.column, drag.row);
        true
    }

    fn start_inspector_selection(
        &mut self,
        mouse: event::MouseEvent,
        target: InspectorSelectionTarget,
    ) {
        let InspectorSelectionTarget {
            rect,
            header_rows,
            body_rows,
            body_start,
            lines,
            inline_target,
        } = target;
        let body_top = rect.row.start.saturating_add(header_rows);
        let body_bottom = body_top.saturating_add(body_rows as u16);
        if body_rows == 0 || mouse.row < body_top || mouse.row >= body_bottom {
            self.clear_selection();
            self.frame.last_click = None;
            return;
        }
        let is_double = self.is_double_click(mouse);
        let rel_row = usize::from(mouse.row - body_top);
        let abs_row = body_start + rel_row;
        let text_col_start = rect.col.start.saturating_add(1);
        let rel_col = usize::from(mouse.column.saturating_sub(text_col_start));
        if is_double {
            self.frame.last_click = None;
            self.frame.selection = selection::Selection::new_block(lines, rel_col, abs_row);
        } else {
            self.frame.last_click = Some(LastClick {
                at: Instant::now(),
                column: mouse.column,
                row: mouse.row,
            });
            self.frame.selection = selection::Selection::new(lines, rel_col, abs_row);
        }
        if self.frame.selection.is_some() {
            self.frame.selection_target = SelectionTarget::Inspector;
            self.frame.selection_drag = None;
            self.frame.inline_inspector_target = inline_target;
        } else {
            self.frame.last_click = None;
            self.frame.inline_inspector_target = None;
        }
    }

    fn is_double_click(&self, mouse: event::MouseEvent) -> bool {
        const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(600);
        self.frame.last_click.is_some_and(|prev| {
            prev.at.elapsed() <= DOUBLE_CLICK_WINDOW
                && prev.row == mouse.row
                && prev.column.abs_diff(mouse.column) <= 2
        })
    }

    pub(in crate::tui) fn transcript_mouse(&mut self, mouse: event::MouseEvent) -> Option<String> {
        if self
            .overlay
            .as_ref()
            .is_some_and(crate::tui::ui::overlay::Overlay::blocks_background_mouse)
        {
            self.clear_selection();
            self.frame.divider_drag = false;
            self.frame.last_click = None;
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.on_mouse_down(mouse);
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                self.on_mouse_drag(mouse);
                None
            }
            MouseEventKind::Up(MouseButton::Left) => self.on_mouse_up(mouse),
            _ => None,
        }
    }

    fn try_click_inspector_badge(&mut self, mouse: event::MouseEvent) -> bool {
        if let Some((block_id, action)) = self.frame.inspector.as_ref().and_then(|pane| {
            pane.live_badge.and_then(|(r, s, e, act)| {
                (mouse.row == r && mouse.column >= s && mouse.column < e)
                    .then_some((pane.block_id, act))
            })
        }) {
            match action {
                InspectorBadgeAction::ToggleFollow => {
                    self.toggle_inspector_follow();
                }
                InspectorBadgeAction::JumpToBottom => {
                    if self.is_inspector_zoom() {
                        self.set_inspector_zoom_scroll(0);
                    } else {
                        self.tool_blocks.jump_to_live(block_id);
                    }
                }
            }
            self.clear_selection();
            self.frame.last_click = None;
            return true;
        }
        if let Some((block_id, action)) = self.frame.blocks.iter().find_map(|pb| {
            pb.live_badge.and_then(|(r, s, e, act)| {
                (mouse.row == r && mouse.column >= s && mouse.column < e)
                    .then_some((pb.block_id, act))
            })
        }) {
            match action {
                InspectorBadgeAction::ToggleFollow => {
                    self.toggle_inspector_follow();
                }
                InspectorBadgeAction::JumpToBottom => {
                    self.tool_blocks.jump_to_live(block_id);
                }
            }
            self.clear_selection();
            self.frame.last_click = None;
            return true;
        }
        false
    }

    fn on_mouse_down(&mut self, mouse: event::MouseEvent) {
        if self
            .frame
            .scroll_bottom_button
            .is_some_and(|(row, start, end)| {
                mouse.row == row && mouse.column >= start && mouse.column < end
            })
        {
            self.reset_scroll();
            self.clear_selection();
            self.frame.last_click = None;
            self.frame.clipboard_notice = None;
            return;
        }
        self.frame.clipboard_notice = None;

        // 1. Divider drag hit (±1 col), disabled during Alt+Z zoom overlay.
        if !self.is_inspector_zoom() {
            let hit_side_divider = self.frame.layout.is_some_and(|layout| {
                layout.transcript.contains(mouse.row)
                    && layout
                        .divider_x
                        .is_some_and(|dx| mouse.column.abs_diff(dx) <= 1)
            });
            let hit_inline_divider = self.frame.blocks.iter().any(|pb| {
                mouse.row >= pb.vis_row_start
                    && mouse.row < pb.vis_row_end
                    && pb
                        .divider_x
                        .is_some_and(|dx| mouse.column.abs_diff(dx) <= 1)
            });
            if hit_side_divider || hit_inline_divider {
                self.frame.divider_drag = true;
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
        }

        // 2. Inspector footer badge click (`[● Follow]` / `[▶ Follow]` / `[↓ Live]`).
        if self.try_click_inspector_badge(mouse) {
            return;
        }

        // 3. Alt+Z fullscreen zoom overlay body selection.
        if self.is_inspector_zoom() {
            if let Some(target) = self.frame.inspector.as_ref().and_then(|pane| {
                pane.rect
                    .contains(mouse.column, mouse.row)
                    .then(|| InspectorSelectionTarget {
                        rect: pane.rect,
                        header_rows: pane.header_rows,
                        body_rows: pane.body_rows,
                        body_start: pane.body_start,
                        lines: (*pane.detail_lines).clone(),
                        inline_target: None,
                    })
            }) {
                self.start_inspector_selection(mouse, target);
            } else {
                self.clear_selection();
                self.frame.last_click = None;
            }
            return;
        }

        // 4. Side mode right Inspector selection.
        if let Some((block_id, target)) = self.frame.inspector.as_ref().and_then(|pane| {
            pane.rect.contains(mouse.column, mouse.row).then(|| {
                (
                    pane.block_id,
                    InspectorSelectionTarget {
                        rect: pane.rect,
                        header_rows: pane.header_rows,
                        body_rows: pane.body_rows,
                        body_start: pane.body_start,
                        lines: (*pane.detail_lines).clone(),
                        inline_target: None,
                    },
                )
            })
        }) {
            self.tool_blocks.set_focused(block_id);
            self.start_inspector_selection(mouse, target);
            return;
        }

        // 5. Inline ToolBlock right Inspector selection or left list item / collapse click.
        if let Some((block_id, target)) = self.frame.blocks.iter().find_map(|pb| {
            let rect = pb.inspector_rect?;
            rect.contains(mouse.column, mouse.row).then(|| {
                (
                    pb.block_id,
                    InspectorSelectionTarget {
                        rect,
                        header_rows: pb.inspector_header_rows,
                        body_rows: pb.inspector_body_rows,
                        body_start: pb.inspector_body_start,
                        lines: pb
                            .inspector_detail_lines
                            .as_ref()
                            .map(|d| (**d).clone())
                            .unwrap_or_default(),
                        inline_target: Some(pb.block_id),
                    },
                )
            })
        }) {
            self.tool_blocks.set_focused(block_id);
            self.start_inspector_selection(mouse, target);
            return;
        }

        if let Some((block_id, kind)) = self.frame.blocks.iter().find_map(|pb| {
            (mouse.row >= pb.vis_row_start
                && mouse.row < pb.vis_row_end
                && mouse.column >= pb.left_col_start
                && mouse.column < pb.left_col_end)
                .then(|| {
                    pb.row_map
                        .iter()
                        .find(|(r, _)| *r == mouse.row)
                        .map(|(_, k)| (pb.block_id, *k))
                })
                .flatten()
        }) {
            match kind {
                BlockRowKind::CollapsedHeader | BlockRowKind::Header => {
                    self.tool_blocks.toggle_collapse(block_id);
                    self.clear_selection();
                    self.frame.last_click = None;
                    return;
                }
                BlockRowKind::ToolItem(idx) => {
                    self.tool_blocks.select_item(block_id, idx);
                    self.clear_selection();
                    self.frame.last_click = None;
                    return;
                }
                _ => {}
            }
        }

        // 6. Standard Transcript / band selection.
        let hit = self
            .hit_test_selection_target(mouse.row)
            .filter(|(target, _, _)| {
                *target != SelectionTarget::Composer || !self.composer.editor.text.is_empty()
            });
        if let Some((target, band_start, col_offset)) = hit {
            if mouse.column >= self.frame.size.0 {
                self.frame.last_click = None;
                self.clear_selection();
                return;
            }
            let is_double = self.is_double_click(mouse);
            let viewport_row = usize::from(mouse.row - band_start);
            let column = usize::from(mouse.column).saturating_sub(col_offset);
            let (lines, abs_row) = match target {
                SelectionTarget::Transcript => {
                    if !self.frame.all_transcript.is_empty() {
                        let (_, _, viewport) = self.transcript_bounds();
                        let max_scroll = self.frame.all_transcript.len().saturating_sub(viewport);
                        let next = self.scroll.offset.min(max_scroll);
                        if next == 0 {
                            self.set_scroll_relative(0);
                        } else {
                            self.scroll.offset = next;
                        }
                        (
                            self.frame.all_transcript.to_vec(),
                            self.frame.transcript_start + viewport_row,
                        )
                    } else {
                        (self.frame.transcript.clone(), viewport_row)
                    }
                }
                SelectionTarget::Inspector => return,
                SelectionTarget::Hint => (self.frame.hint.clone(), viewport_row),
                SelectionTarget::Composer => (self.frame.composer.clone(), viewport_row),
                SelectionTarget::Subagents => (self.frame.subagents.clone(), viewport_row),
                SelectionTarget::Footer => (self.frame.footer.clone(), viewport_row),
            };
            if is_double {
                self.frame.last_click = None;
                self.frame.selection = selection::Selection::new_block(lines, column, abs_row);
            } else {
                self.frame.last_click = Some(LastClick {
                    at: Instant::now(),
                    column: mouse.column,
                    row: mouse.row,
                });
                self.frame.selection = selection::Selection::new(lines, column, abs_row);
            }
            if self.frame.selection.is_some() {
                self.frame.selection_target = target;
                self.frame.selection_drag =
                    (target == SelectionTarget::Transcript).then(|| SelectionDrag {
                        anchor_viewport_row: viewport_row,
                        column: mouse.column,
                        row: mouse.row,
                        moved: false,
                        entered_top_at: None,
                        last_autoscroll: Instant::now(),
                    });
            } else {
                self.frame.last_click = None;
                self.frame.selection_drag = None;
            }
        } else {
            self.frame.last_click = None;
            self.clear_selection();
        }
    }

    fn on_mouse_drag(&mut self, mouse: event::MouseEvent) {
        if self.frame.divider_drag {
            let total = self.frame.size.0.max(1);
            let right_cols = total.saturating_sub(mouse.column.saturating_add(1));
            let pct = ((u32::from(right_cols) * 100 + u32::from(total) / 2) / u32::from(total))
                .clamp(
                    u32::from(INSPECTOR_MIN_WIDTH_PCT),
                    u32::from(INSPECTOR_MAX_WIDTH_PCT),
                ) as u8;
            if self.layout.inspector.width_pct != pct {
                self.layout.inspector.width_pct = pct;
                self.tool_blocks.bump_layout_rev();
            }
            return;
        }
        if self
            .frame
            .last_click
            .is_some_and(|prev| prev.row != mouse.row || prev.column.abs_diff(mouse.column) > 1)
        {
            self.frame.last_click = None;
        }
        if self.frame.selection.is_none() {
            return;
        }
        if self.frame.selection_target == SelectionTarget::Transcript {
            let (transcript_start, transcript_end, viewport) = self.transcript_bounds();
            let now = Instant::now();
            let same_top_cell = self.frame.selection_drag.as_ref().is_some_and(|drag| {
                drag.moved && drag.column == mouse.column && drag.row == mouse.row
            });
            let scrolled = if mouse.row < transcript_start {
                self.scroll_selection(true, 1, viewport)
            } else if mouse.row >= transcript_end {
                let step = if mouse.row >= transcript_end.saturating_add(2) {
                    2
                } else {
                    1
                };
                self.scroll_selection(false, step, viewport)
            } else if transcript_start == 0 && mouse.row == 0 && same_top_cell {
                self.scroll_selection(true, 1, viewport)
            } else {
                false
            };
            if let Some(drag) = self.frame.selection_drag.as_mut() {
                let pos_changed = drag.column != mouse.column || drag.row != mouse.row;
                drag.moved = true;
                drag.column = mouse.column;
                drag.row = mouse.row;
                if transcript_start == 0 && mouse.row == 0 {
                    if drag.entered_top_at.is_none() || pos_changed {
                        drag.entered_top_at = Some(now);
                    }
                } else {
                    drag.entered_top_at = None;
                }
                if scrolled {
                    drag.last_autoscroll = now;
                }
            }
            self.extend_transcript_selection(mouse.column, mouse.row);
        } else if self.frame.selection_target == SelectionTarget::Inspector {
            self.extend_inspector_selection(mouse.column, mouse.row);
        } else {
            self.extend_band_selection(mouse.column, mouse.row);
        }
    }

    fn on_mouse_up(&mut self, mouse: event::MouseEvent) -> Option<String> {
        if self.frame.divider_drag {
            self.frame.divider_drag = false;
            let cfg = self.layout.inspector.normalized();
            self.layout.inspector = cfg;
            if let Some(prefs) = &self.session.preferences {
                let _ = prefs.set_inspector_config(&cfg);
            }
            return None;
        }
        if self.frame.selection.is_some() {
            if self.frame.selection_target == SelectionTarget::Transcript {
                self.extend_transcript_selection(mouse.column, mouse.row);
            } else if self.frame.selection_target == SelectionTarget::Inspector {
                self.extend_inspector_selection(mouse.column, mouse.row);
            } else {
                self.extend_band_selection(mouse.column, mouse.row);
            }
        }
        let copied = self
            .frame
            .selection
            .take()
            .and_then(|selection| selection.text());
        self.frame.selection_drag = None;
        self.frame.inline_inspector_target = None;
        let keep_arm_on_tap_jitter = self.frame.last_click.is_some_and(|prev| {
            prev.at.elapsed() <= Duration::from_millis(250)
                && prev.row == mouse.row
                && prev.column.abs_diff(mouse.column) <= 1
        });
        if copied.is_some() && !keep_arm_on_tap_jitter {
            self.frame.last_click = None;
        }
        copied
    }
}
