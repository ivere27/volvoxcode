//! Unified `HitMap`-driven mouse click, divider drag (`Ratio`/`Fixed`/Inline),
//! tab switching, wheel routing, and on-demand `Selection` management.
use super::{
    ActiveDividerDrag, EffectSink, FocusTarget, LastClick, SelectionDrag, SelectionTarget, State,
};
use crate::tui::{
    dirty::DirtyFlags,
    hit_map::{HitAction, WheelTarget},
    inspector::{BlockId, InspectorBadgeAction, InspectorPaneMeta},
    layout::{preset, Axis, DividerHitbox, DividerId, PaneId, Rect, SplitSize},
    markdown, selection,
};
use crossterm::event::{self, MouseButton, MouseEventKind};
use std::time::{Duration, Instant};

fn dirty_flags_for_selection_target(target: SelectionTarget) -> DirtyFlags {
    match target {
        SelectionTarget::Transcript | SelectionTarget::Inspector => DirtyFlags::WORKSPACE,
        SelectionTarget::Hint => DirtyFlags::HINT,
        SelectionTarget::Composer => DirtyFlags::COMPOSER,
        SelectionTarget::Subagents => DirtyFlags::SUBAGENTS,
        SelectionTarget::Footer => DirtyFlags::FOOTER,
        SelectionTarget::Overlay => DirtyFlags::OVERLAY,
    }
}

impl State {
    pub(in crate::tui) fn clear_selection(&mut self) {
        let prev_rev = self.frame.selection_rev;
        let target = self.frame.selection_target;
        self.frame.clear_selection();
        if self.frame.selection_rev != prev_rev {
            self.dirty |= dirty_flags_for_selection_target(target) | DirtyFlags::HINT;
        }
    }

    fn focus_composer(&mut self) {
        if self.focus != FocusTarget::Composer && self.layout.zoomed_pane.is_none() {
            self.focus = FocusTarget::Composer;
            self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::COMPOSER;
        }
    }

    pub(in crate::tui) fn clear_painted_regions(&mut self) {
        if (self.scroll.offset > 0 || self.scroll.anchor_deficit.is_some())
            && self.scroll.offset == self.frame.effective_scroll
        {
            self.scroll.relative = true;
        }
        self.frame.clear_regions();
        self.dirty |= DirtyFlags::ALL;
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
        let action = match self.frame.hit_map().hit_click(mouse.column, mouse.row) {
            Some(
                act @ (HitAction::ApprovalApprove
                | HitAction::ApprovalAlways
                | HitAction::ApprovalReject),
            ) => act,
            _ => return false,
        };
        self.clear_selection();
        self.frame.last_click = None;
        self.frame.clipboard_notice = None;
        match action {
            HitAction::ApprovalApprove => {
                self.respond_tool_approval(true, sink);
            }
            HitAction::ApprovalAlways => {
                self.respond_tool_approval_always(sink);
            }
            HitAction::ApprovalReject => {
                self.respond_tool_approval(false, sink);
            }
            _ => unreachable!(),
        }
        self.dirty |= DirtyFlags::HINT | DirtyFlags::WORKSPACE | DirtyFlags::FOOTER;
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
            self.dirty |= DirtyFlags::OVERLAY;
            return;
        }
        if self.is_inspector_zoom() {
            self.scroll_zoom_overlay(up, 3, None);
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
            self.handle_overlay_wheel_at(up, column, row);
            self.dirty |= DirtyFlags::OVERLAY;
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

        match self.frame.hit_map().hit_wheel(column, row) {
            Some(WheelTarget::Overlay) => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.handle_overlay_wheel_at(up, column, row);
                self.dirty |= DirtyFlags::OVERLAY;
            }
            Some(WheelTarget::Mention) if self.composer.mention.is_some() => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.move_mention(up);
                self.dirty |= DirtyFlags::COMPLETION;
            }
            Some(WheelTarget::InlineInspector(block_id)) => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                if let Some(meta) = self
                    .frame
                    .blocks
                    .iter()
                    .find_map(|pb| (pb.block_id == block_id).then_some(pb.inspector).flatten())
                {
                    let max_scroll = meta.total_lines.saturating_sub(meta.body_rows.max(1));
                    self.tool_blocks.scroll_block(block_id, up, 3, max_scroll);
                    self.dirty |= DirtyFlags::WORKSPACE;
                }
            }
            Some(WheelTarget::ZoomTree) => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.zoom_tree_follow_selection = false;
                if up {
                    self.zoom_tree_scroll = self.zoom_tree_scroll.saturating_sub(3);
                } else {
                    self.zoom_tree_scroll = self.zoom_tree_scroll.saturating_add(3);
                }
                self.dirty |= DirtyFlags::WORKSPACE;
            }
            Some(WheelTarget::Pane(pane)) => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.handle_workspace_pane_wheel(pane, up, width, height);
            }
            _ => self.scroll_wheel(up, width, height),
        }
    }

    fn transcript_bounds(&self) -> (u16, u16, usize) {
        if let Some(rect) = self.frame.layout().and_then(|l| l.pane(PaneId::Transcript)) {
            (rect.y, rect.bottom(), usize::from(rect.h).max(1))
        } else {
            let fallback_start = u16::from(self.layout.show_top_bar);
            let len = self.frame.all_transcript.len().max(1);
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
        let (origin_x, max_w) = self
            .frame
            .layout()
            .and_then(|l| l.pane(PaneId::Transcript))
            .map_or((0, self.frame.size.0), |r| (r.x, r.w));
        let max_col = max_w.max(1);
        let Some(selection_len) = self.frame.selection.as_ref().map(|s| s.lines.len()) else {
            return;
        };
        let (view_start, view_end) = self.selection_view_range(selection_len, viewport);
        let rel_col = column.saturating_sub(origin_x);
        let (sel_col, sel_row) = if row < transcript_start {
            (0, view_start)
        } else if row >= transcript_end {
            (usize::from(max_col), view_end.saturating_sub(1))
        } else {
            let abs_row = view_start + usize::from(row - transcript_start);
            if abs_row >= selection_len {
                (usize::from(max_col), selection_len.saturating_sub(1))
            } else {
                (usize::from(rel_col.min(max_col.saturating_sub(1))), abs_row)
            }
        };
        if let Some(selection) = self.frame.selection.as_mut() {
            selection.extend(sel_col, sel_row);
            self.frame.bump_selection_rev();
            self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::HINT;
        }
    }

    fn active_inspector_meta(&self) -> Option<InspectorPaneMeta> {
        if let Some(target_id) = self.frame.inline_inspector_target {
            if let Some(meta) = self
                .frame
                .blocks
                .iter()
                .find_map(|p| (p.block_id == target_id).then_some(p.inspector).flatten())
            {
                return Some(meta);
            }
        }
        self.frame.inspector
    }

    fn extend_inspector_selection(&mut self, column: u16, row: u16) {
        let Some(meta) = self.active_inspector_meta() else {
            return;
        };
        let Some(selection) = self.frame.selection.as_mut() else {
            return;
        };
        if selection.lines.is_empty() || meta.body_rows == 0 {
            return;
        }
        let body_top = meta.rect.y.saturating_add(meta.header_rows);
        let body_bottom = body_top.saturating_add(meta.body_rows as u16);
        let text_col_start = meta.rect.x.saturating_add(1);
        let max_rel_col = usize::from(meta.rect.w.saturating_sub(2));
        let (sel_col, sel_row) = if row < body_top {
            (0, meta.body_start.min(selection.lines.len() - 1))
        } else if row >= body_bottom {
            let last_vis = (meta.body_start + meta.body_rows.saturating_sub(1))
                .min(selection.lines.len().saturating_sub(1));
            (max_rel_col, last_vis)
        } else {
            let rel_row = usize::from(row - body_top);
            let abs_row = (meta.body_start + rel_row).min(selection.lines.len().saturating_sub(1));
            let rel_col = usize::from(column.saturating_sub(text_col_start)).min(max_rel_col);
            (rel_col, abs_row)
        };
        selection.extend(sel_col, sel_row);
        self.frame.bump_selection_rev();
        self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::HINT;
    }

    fn target_band(&self, target: SelectionTarget) -> Option<(Rect, usize)> {
        if target == SelectionTarget::Overlay {
            let rect = self.frame.overlay_selection_rect?;
            return (!rect.is_empty()).then_some((rect, 0));
        }
        let layout = self.frame.layout()?;
        let (pane, col_offset) = match target {
            SelectionTarget::Transcript | SelectionTarget::Inspector | SelectionTarget::Overlay => {
                return None
            }
            SelectionTarget::Hint => (PaneId::Hint, 0),
            SelectionTarget::Composer => (PaneId::Composer, 2),
            SelectionTarget::Subagents => (PaneId::Subagents, 0),
            SelectionTarget::Footer => (PaneId::Footer, 0),
        };
        let rect = layout.pane(pane)?;
        (!rect.is_empty()).then_some((rect, col_offset))
    }

    fn extend_band_selection(&mut self, column: u16, row: u16) {
        let Some((rect, col_offset)) = self.target_band(self.frame.selection_target) else {
            return;
        };
        let Some(selection) = self.frame.selection.as_mut() else {
            return;
        };
        let band_start = rect.y;
        let band_end = rect.bottom();
        let (sel_col, sel_row) = if row < band_start {
            (0, 0)
        } else if row >= band_end || usize::from(row - band_start) >= selection.lines.len() {
            (usize::from(rect.w), selection.lines.len().saturating_sub(1))
        } else {
            (
                usize::from(column.saturating_sub(rect.x).min(rect.w.saturating_sub(1)))
                    .saturating_sub(col_offset),
                usize::from(row - band_start),
            )
        };
        selection.extend(sel_col, sel_row);
        self.frame.bump_selection_rev();
        let dirty_pane = match self.frame.selection_target {
            SelectionTarget::Hint => DirtyFlags::HINT,
            SelectionTarget::Composer => DirtyFlags::COMPOSER,
            SelectionTarget::Subagents => DirtyFlags::SUBAGENTS,
            SelectionTarget::Footer => DirtyFlags::FOOTER,
            SelectionTarget::Overlay => DirtyFlags::OVERLAY,
            _ => DirtyFlags::NONE,
        };
        self.dirty |= dirty_pane | DirtyFlags::HINT;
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
        meta: InspectorPaneMeta,
        inline_target: Option<BlockId>,
    ) {
        let body_top = meta.rect.y.saturating_add(meta.header_rows);
        let body_bottom = body_top.saturating_add(meta.body_rows as u16);
        if meta.body_rows == 0 || mouse.row < body_top || mouse.row >= body_bottom {
            self.clear_selection();
            self.frame.last_click = None;
            return;
        }
        // On-demand selection snapshot (generated once on mouse-down, zero per-frame cloning).
        let lines = self.inspector_selection_snapshot(meta);
        let is_double = self.is_double_click(mouse);
        let rel_row = usize::from(mouse.row - body_top);
        let abs_row = meta.body_start + rel_row;
        let text_col_start = meta.rect.x.saturating_add(1);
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
            self.frame.bump_selection_rev();
            self.dirty |= DirtyFlags::WORKSPACE | DirtyFlags::HINT;
        } else {
            self.frame.last_click = None;
            self.frame.inline_inspector_target = None;
        }
    }

    fn start_band_selection(
        &mut self,
        mouse: event::MouseEvent,
        target: SelectionTarget,
        pane_rect: Rect,
        col_offset: usize,
        lines: Vec<markdown::Line>,
        abs_row: usize,
    ) {
        if mouse.column < pane_rect.x || mouse.column >= pane_rect.right() {
            self.frame.last_click = None;
            self.clear_selection();
            return;
        }
        let is_double = self.is_double_click(mouse);
        let viewport_row = usize::from(mouse.row.saturating_sub(pane_rect.y));
        let column = usize::from(mouse.column - pane_rect.x).saturating_sub(col_offset);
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
            self.frame.bump_selection_rev();
            let dirty_band = match target {
                SelectionTarget::Transcript => DirtyFlags::WORKSPACE,
                SelectionTarget::Hint => DirtyFlags::HINT,
                SelectionTarget::Composer => DirtyFlags::COMPOSER,
                SelectionTarget::Subagents => DirtyFlags::SUBAGENTS,
                SelectionTarget::Footer => DirtyFlags::FOOTER,
                SelectionTarget::Inspector => DirtyFlags::WORKSPACE,
                SelectionTarget::Overlay => DirtyFlags::OVERLAY,
            };
            self.dirty |= dirty_band | DirtyFlags::HINT;
        } else {
            self.frame.last_click = None;
            self.frame.selection_drag = None;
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

    fn overlay_selection_region(&self, column: u16, row: u16) -> Option<Rect> {
        let overlay_rect = self.frame.renderer.last_overlay_rect()?;
        match self.overlay.as_ref()? {
            crate::tui::ui::overlay::Overlay::Shortcuts { .. } => {
                if overlay_rect.h < 2
                    || !overlay_rect.contains(column, row)
                    || row == overlay_rect.y
                {
                    return None;
                }
                Some(Rect::new(
                    overlay_rect.x,
                    overlay_rect.y + 1,
                    overlay_rect.w,
                    overlay_rect.h - 1,
                ))
            }
            crate::tui::ui::overlay::Overlay::Alerts(panel) => {
                panel.selection_region(self.alerts.len(), overlay_rect, column, row)
            }
            _ => None,
        }
    }

    fn overlay_selection_mouse(&mut self, mouse: event::MouseEvent) -> Option<String> {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.frame.clipboard_notice = None;
                let Some(sel_rect) = self.overlay_selection_region(mouse.column, mouse.row) else {
                    self.frame.last_click = None;
                    self.clear_selection();
                    return None;
                };
                let lines = self.frame.renderer.rect_selection_snapshot(sel_rect);
                let viewport_row = usize::from(mouse.row.saturating_sub(sel_rect.y));
                self.frame.overlay_selection_rect = Some(sel_rect);
                self.start_band_selection(
                    mouse,
                    SelectionTarget::Overlay,
                    sel_rect,
                    0,
                    lines,
                    viewport_row,
                );
                if self.frame.selection.is_none() {
                    self.frame.overlay_selection_rect = None;
                }
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if self.frame.selection_target == SelectionTarget::Overlay {
                    self.on_mouse_drag(mouse);
                }
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let had_overlay_down = self.frame.selection_target == SelectionTarget::Overlay
                    && self.frame.overlay_selection_rect.is_some();
                let down_click = self.frame.last_click;
                let copied = if had_overlay_down {
                    self.on_mouse_up(mouse)
                } else {
                    None
                };
                if had_overlay_down && copied.is_none() {
                    if let (Some(click), Some(overlay_rect)) =
                        (down_click, self.frame.renderer.last_overlay_rect())
                    {
                        let alerts_len = self.alerts.len();
                        if let Some(crate::tui::ui::overlay::Overlay::Alerts(panel)) =
                            self.overlay.as_mut()
                        {
                            let down_idx = panel.list_index_at(
                                alerts_len,
                                overlay_rect,
                                click.column,
                                click.row,
                            );
                            let up_idx = panel.list_index_at(
                                alerts_len,
                                overlay_rect,
                                mouse.column,
                                mouse.row,
                            );
                            if let (Some(d), Some(u)) = (down_idx, up_idx) {
                                if d == u && panel.select_index(u, alerts_len) {
                                    self.dirty |= DirtyFlags::OVERLAY;
                                }
                            }
                        }
                    }
                }
                copied
            }
            _ => None,
        }
    }

    pub(in crate::tui) fn transcript_mouse(
        &mut self,
        mouse: event::MouseEvent,
        sink: &mut dyn EffectSink,
    ) -> Option<String> {
        if self
            .overlay
            .as_ref()
            .is_some_and(crate::tui::ui::overlay::Overlay::blocks_background_mouse)
        {
            if matches!(
                self.overlay,
                Some(
                    crate::tui::ui::overlay::Overlay::Shortcuts { .. }
                        | crate::tui::ui::overlay::Overlay::Alerts(_)
                )
            ) {
                return self.overlay_selection_mouse(mouse);
            }
            self.clear_selection();
            self.frame.active_drag = None;
            self.frame.last_click = None;
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.on_mouse_down(mouse, sink);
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

    fn on_mouse_down(&mut self, mouse: event::MouseEvent, sink: &mut dyn EffectSink) {
        self.frame.clipboard_notice = None;
        let hit = self.frame.hit_map().hit_click(mouse.column, mouse.row);
        match hit {
            Some(HitAction::OpenAlerts) => {
                self.open_alerts();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::DismissToasts) => {
                self.dismiss_toasts();
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::ScrollToBottom) => {
                self.focus_composer();
                self.reset_scroll();
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::SelectTab(tab_group_id, idx)) => {
                let tab_group_panes = self
                    .frame
                    .layout()
                    .and_then(|l| l.tab_bar(tab_group_id))
                    .map(|tb| tb.tabs.clone());
                if self.layout.select_tab(tab_group_id, idx) {
                    let selected_pane = tab_group_panes
                        .as_ref()
                        .filter(|tabs| !tabs.is_empty())
                        .map(|tabs| tabs[idx.min(tabs.len() - 1)]);
                    if let (FocusTarget::Pane(focused), Some(tabs)) = (self.focus, tab_group_panes)
                    {
                        if tabs.contains(&focused) && !tabs.is_empty() {
                            let next_pane = tabs[idx.min(tabs.len() - 1)];
                            if matches!(next_pane, PaneId::Drawer | PaneId::SideTab(_)) {
                                self.focus = FocusTarget::Pane(next_pane);
                            } else {
                                self.focus_composer();
                            }
                        }
                    }
                    if selected_pane == Some(PaneId::Inspector) {
                        self.maybe_hydrate_selected_tool(sink);
                    }
                    self.clear_selection();
                    self.frame.last_click = None;
                    self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::WORKSPACE;
                }
                return;
            }
            Some(HitAction::ResizeSplitDivider(div_id)) => {
                if let Some(hitbox) = self.frame.layout().and_then(|l| l.divider(div_id)) {
                    self.frame.active_drag = Some(ActiveDividerDrag::Split(hitbox));
                    self.clear_selection();
                    self.frame.last_click = None;
                }
                return;
            }
            Some(HitAction::ResizeInlineInspector) => {
                let parent_rect = self
                    .frame
                    .layout()
                    .and_then(|l| l.pane(PaneId::Transcript))
                    .unwrap_or_else(|| Rect::new(0, 0, self.frame.size.0, self.frame.size.1));
                self.frame.active_drag = Some(ActiveDividerDrag::InlineInspector { parent_rect });
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::InspectorBadge(block_id, action)) => {
                self.focus_composer();
                match action {
                    InspectorBadgeAction::ToggleFollow => {
                        self.toggle_inspector_follow(sink);
                    }
                    InspectorBadgeAction::JumpToBottom => {
                        if self.is_inspector_zoom() {
                            self.set_inspector_zoom_scroll(0);
                        } else {
                            self.tool_blocks.jump_to_live(block_id);
                        }
                        self.dirty |= DirtyFlags::WORKSPACE;
                    }
                }
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::ToggleBlockCollapse(block_id)) => {
                self.focus_composer();
                self.tool_blocks.toggle_collapse(block_id);
                self.maybe_hydrate_selected_tool(sink);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            Some(HitAction::ToggleSubagentExpand(block_id, idx)) => {
                if !self.is_inspector_zoom() {
                    self.focus_composer();
                } else {
                    self.zoom_focus = super::ZoomFocus::Tree;
                    self.zoom_tree_follow_selection = true;
                }
                self.tool_blocks.toggle_subagent_expand(block_id, idx);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            Some(HitAction::ExpandSubagentChildren(block_id, idx)) => {
                if !self.is_inspector_zoom() {
                    self.focus_composer();
                } else {
                    self.zoom_focus = super::ZoomFocus::Tree;
                    self.zoom_tree_follow_selection = true;
                }
                self.tool_blocks.expand_subagent_children(block_id, idx);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            Some(HitAction::FocusZoomTree) => {
                if self.is_inspector_zoom() {
                    self.zoom_focus = super::ZoomFocus::Tree;
                    self.dirty |= DirtyFlags::WORKSPACE;
                }
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::SelectToolItem(block_id, idx)) => {
                if !self.is_inspector_zoom() {
                    self.focus_composer();
                } else {
                    self.zoom_focus = super::ZoomFocus::Tree;
                    self.zoom_tree_follow_selection = true;
                    self.set_inspector_zoom_scroll(0);
                }
                self.tool_blocks.select_item(block_id, idx);
                self.maybe_hydrate_selected_tool(sink);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            Some(HitAction::SelectToolChild(block_id, idx, cidx)) => {
                if !self.is_inspector_zoom() {
                    self.focus_composer();
                } else {
                    self.zoom_focus = super::ZoomFocus::Tree;
                    self.zoom_tree_follow_selection = true;
                    self.set_inspector_zoom_scroll(0);
                }
                self.tool_blocks.select_child(block_id, idx, cidx);
                self.maybe_hydrate_selected_tool(sink);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            Some(HitAction::FocusSubagent(idx)) => {
                let jumped = self
                    .turn
                    .subagents
                    .get(idx)
                    .map(|s| (s.parent_call_id.clone(), s.id.clone()))
                    .is_some_and(|(parent_cid, sub_id)| {
                        self.tool_blocks
                            .focus_subagent(&parent_cid, &sub_id)
                            .is_some()
                    });
                if jumped {
                    if self.layout.inspector.mode == crate::tui::layout::InspectorMode::Off
                        && !self.is_inspector_zoom()
                    {
                        self.close_shortcuts();
                        self.close_alerts();
                        self.layout.zoomed_pane = Some(PaneId::Inspector);
                        self.layout.bump_rev();
                        self.focus = FocusTarget::Pane(PaneId::Inspector);
                        self.inspector_zoom_scroll = 0;
                        self.zoom_focus = super::ZoomFocus::Tree;
                        self.zoom_tree_scroll = 0;
                        self.zoom_tree_follow_selection = true;
                        self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::HINT;
                    }
                    self.maybe_hydrate_selected_tool(sink);
                    self.dirty |= DirtyFlags::WORKSPACE;
                    self.clear_selection();
                    self.frame.last_click = None;
                    return;
                }
                self.focus_composer();
                if let Some(rect) = self.frame.layout().and_then(|l| l.pane(PaneId::Subagents)) {
                    if let Some(lines) = self.chrome_selection_snapshot(PaneId::Subagents) {
                        let abs_row = usize::from(mouse.row.saturating_sub(rect.y));
                        self.start_band_selection(
                            mouse,
                            SelectionTarget::Subagents,
                            rect,
                            0,
                            lines,
                            abs_row,
                        );
                        return;
                    }
                }
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::FocusPane(PaneId::Inspector)) => {
                if self.is_inspector_zoom() {
                    self.zoom_focus = super::ZoomFocus::Detail;
                    self.dirty |= DirtyFlags::WORKSPACE;
                } else {
                    self.focus_composer();
                }
                if let Some(meta) = self.frame.inspector {
                    if !self.is_inspector_zoom() {
                        self.tool_blocks.set_focused(meta.block_id);
                    }
                    self.maybe_hydrate_selected_tool(sink);
                    self.start_inspector_selection(mouse, meta, None);
                } else {
                    self.clear_selection();
                    self.frame.last_click = None;
                }
                return;
            }
            Some(HitAction::FocusPane(PaneId::Transcript)) => {
                self.focus_composer();
                // Inline ToolBlock right Inspector region lives inside `PaneId::Transcript`.
                if let Some((block_id, meta)) = self.frame.blocks.iter().find_map(|pb| {
                    pb.inspector
                        .filter(|m| m.rect.contains(mouse.column, mouse.row))
                        .map(|m| (pb.block_id, m))
                }) {
                    self.tool_blocks.set_focused(block_id);
                    self.maybe_hydrate_selected_tool(sink);
                    self.start_inspector_selection(mouse, meta, Some(block_id));
                    return;
                }
                let Some(rect) = self.frame.layout().and_then(|l| l.pane(PaneId::Transcript))
                else {
                    self.clear_selection();
                    self.frame.last_click = None;
                    return;
                };
                if !self.frame.all_transcript.is_empty() {
                    let viewport = usize::from(rect.h).max(1);
                    let max_scroll = self.frame.all_transcript.len().saturating_sub(viewport);
                    let next = self.scroll.offset.min(max_scroll);
                    if next == 0 {
                        self.set_scroll_relative(0);
                    } else {
                        self.scroll.offset = next;
                    }
                    let lines = self.transcript_selection_snapshot();
                    let viewport_row = usize::from(mouse.row.saturating_sub(rect.y));
                    let abs_row = self.frame.transcript_start + viewport_row;
                    self.start_band_selection(
                        mouse,
                        SelectionTarget::Transcript,
                        rect,
                        0,
                        lines,
                        abs_row,
                    );
                } else {
                    self.clear_selection();
                    self.frame.last_click = None;
                }
                return;
            }
            Some(HitAction::FocusPane(
                pane @ (PaneId::Hint | PaneId::Composer | PaneId::Subagents | PaneId::Footer),
            )) => {
                self.focus_composer();
                if pane == PaneId::Composer && self.composer.editor.text.is_empty() {
                    self.frame.last_click = None;
                    self.clear_selection();
                    return;
                }
                let Some(rect) = self.frame.layout().and_then(|l| l.pane(pane)) else {
                    self.frame.last_click = None;
                    self.clear_selection();
                    return;
                };
                let Some(lines) = self.chrome_selection_snapshot(pane) else {
                    self.frame.last_click = None;
                    self.clear_selection();
                    return;
                };
                let (target, col_offset) = match pane {
                    PaneId::Hint => (SelectionTarget::Hint, 0),
                    PaneId::Composer => (SelectionTarget::Composer, 2),
                    PaneId::Subagents => (SelectionTarget::Subagents, 0),
                    PaneId::Footer => (SelectionTarget::Footer, 0),
                    _ => unreachable!(),
                };
                let viewport_row = usize::from(mouse.row.saturating_sub(rect.y));
                self.start_band_selection(mouse, target, rect, col_offset, lines, viewport_row);
                return;
            }
            Some(HitAction::FocusPane(pane @ (PaneId::Drawer | PaneId::SideTab(_)))) => {
                self.focus = FocusTarget::Pane(pane);
                self.clear_selection();
                self.frame.last_click = None;
                self.dirty |= DirtyFlags::WORKSPACE;
                return;
            }
            _ => {}
        }

        self.frame.last_click = None;
        self.clear_selection();
    }

    fn on_mouse_drag(&mut self, mouse: event::MouseEvent) {
        if let Some(drag) = self.frame.active_drag {
            match drag {
                ActiveDividerDrag::Split(hitbox) => {
                    let new_size = preset::compute_drag_split_size(hitbox, mouse.column, mouse.row);
                    if self.layout.update_divider(hitbox.id, new_size) {
                        self.tool_blocks.bump_layout_rev();
                        self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::WORKSPACE;
                    }
                }
                ActiveDividerDrag::InlineInspector { parent_rect } => {
                    let hb = DividerHitbox {
                        id: DividerId(0),
                        axis: Axis::Horizontal,
                        rect: Rect::new(mouse.column, parent_rect.y, 1, parent_rect.h),
                        parent_rect,
                        size: SplitSize::Ratio {
                            permille: preset::inspector_width_pct_to_permille(
                                self.layout.inspector.width_pct,
                            ),
                            min: preset::INSPECTOR_MIN_LEFT_PERMILLE,
                            max: preset::INSPECTOR_MAX_LEFT_PERMILLE,
                        },
                    };
                    if let SplitSize::Ratio { permille, .. } =
                        preset::compute_drag_split_size(hb, mouse.column, mouse.row)
                    {
                        let pct = preset::permille_to_inspector_width_pct(permille);
                        if self.layout.inspector.width_pct != pct {
                            self.layout.inspector.width_pct = pct;
                            self.layout.bump_rev();
                            self.tool_blocks.bump_layout_rev();
                            self.dirty |= DirtyFlags::WORKSPACE;
                        }
                    }
                }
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
        if let Some(drag) = self.frame.active_drag.take() {
            let persist_inspector = match drag {
                ActiveDividerDrag::InlineInspector { .. } => true,
                ActiveDividerDrag::Split(hb) => hb.id == preset::DIVIDER_SIDE_INSPECTOR,
            };
            if persist_inspector {
                let cfg = self.layout.inspector.normalized();
                self.layout.inspector = cfg;
                if let Some(prefs) = &self.session.preferences {
                    let _ = prefs.set_inspector_config(&cfg);
                }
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
        self.frame.overlay_selection_rect = None;
        self.frame.bump_selection_rev();
        self.dirty |=
            dirty_flags_for_selection_target(self.frame.selection_target) | DirtyFlags::HINT;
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
