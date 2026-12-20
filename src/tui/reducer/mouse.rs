//! Unified `HitMap`-driven mouse click, divider drag (`Ratio`/`Fixed`/Inline),
//! tab switching, wheel routing, and on-demand `Selection` management.
use super::{
    step_scroll_offset, viewport_line_range, ActiveDividerDrag, ActiveSelection, EffectSink,
    FocusTarget, InspectorSelectionKind, LastClick, ScrollAnchor, SelectionDrag, SelectionTarget,
    State,
};
use crate::tui::{
    dirty::DirtyFlags,
    hit_map::{HitAction, WheelTarget},
    inspector::{InspectorBadgeAction, InspectorPaneMeta},
    layout::{preset, Axis, DividerHitbox, DividerId, PaneId, Rect, SplitSize},
    markdown, selection,
};
use crossterm::event::{self, MouseButton, MouseEventKind};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollTarget {
    Transcript,
    Inspector(InspectorSelectionKind),
}

#[derive(Clone, Copy, Debug)]
struct SelectionViewport {
    body_rect: Rect,
    col_offset: usize,
    anchor: ScrollAnchor,
    scroll_target: Option<ScrollTarget>,
    dirty: DirtyFlags,
}

fn dirty_flags_for_selection_target(target: SelectionTarget) -> DirtyFlags {
    match target {
        SelectionTarget::Transcript | SelectionTarget::Inspector(_) => DirtyFlags::WORKSPACE,
        SelectionTarget::Hint => DirtyFlags::HINT,
        SelectionTarget::Composer => DirtyFlags::COMPOSER,
        SelectionTarget::Subagents => DirtyFlags::SUBAGENTS,
        SelectionTarget::Footer => DirtyFlags::FOOTER,
        SelectionTarget::Overlay(_) => DirtyFlags::OVERLAY,
    }
}

impl State {
    pub(in crate::tui) fn clear_selection(&mut self) {
        if let Some(target) = self.frame.clear_selection() {
            self.dirty |= dirty_flags_for_selection_target(target) | DirtyFlags::HINT;
        }
    }

    /// Cancel an active selection via user `Esc`, preserving any scrolled Inspector
    /// viewport offset even if `follow_tool` reset `block.scroll_from_bottom` mid-drag.
    pub(in crate::tui) fn cancel_selection(&mut self) {
        if let Some(active) = self.frame.active_selection.take() {
            if let (SelectionTarget::Inspector(kind), Some(scroll_offset)) =
                (active.target, active.scroll_offset)
            {
                self.set_inspector_scroll_offset(kind, scroll_offset);
            }
            self.frame.bump_selection_rev();
            self.dirty |= dirty_flags_for_selection_target(active.target) | DirtyFlags::HINT;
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
        if let Some(target) = self.frame.selection_target() {
            if let Some(vp) = self.selection_viewport(target) {
                if vp.scroll_target.is_some() {
                    self.frame.last_click = None;
                    self.scroll_selection(up, 3, usize::from(vp.body_rect.h).max(1));
                    self.extend_active_selection(column, row);
                    if let Some(drag) = self.frame.selection_drag_mut() {
                        drag.moved = true;
                        drag.column = column;
                        drag.row = row;
                    }
                    return;
                }
            }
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
            Some(WheelTarget::Mention) if self.hash_popup_active() => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.move_hash_selection(up);
                self.dirty |= DirtyFlags::COMPLETION;
            }
            Some(WheelTarget::InlineInspector(block_id)) => {
                self.clear_selection();
                self.frame.last_click = None;
                self.frame.clipboard_notice = None;
                self.scroll_inspector_target(InspectorSelectionKind::Inline(block_id), up, 3);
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

    fn inspector_meta_for(&self, kind: InspectorSelectionKind) -> Option<InspectorPaneMeta> {
        match kind {
            InspectorSelectionKind::Zoomed(id) => self
                .is_inspector_zoom()
                .then_some(self.frame.inspector)
                .flatten()
                .filter(|m| m.block_id == id),
            InspectorSelectionKind::Side(id) => (!self.is_inspector_zoom())
                .then_some(self.frame.inspector)
                .flatten()
                .filter(|m| m.block_id == id),
            InspectorSelectionKind::Inline(id) => self
                .frame
                .blocks
                .iter()
                .find_map(|p| (p.block_id == id).then_some(p.inspector).flatten()),
        }
    }

    fn inspector_body_rect(meta: InspectorPaneMeta) -> Option<Rect> {
        if meta.body_rows == 0 || meta.rect.w == 0 {
            return None;
        }
        let body_top = meta.rect.y.saturating_add(meta.header_rows);
        let max_h = meta.rect.bottom().saturating_sub(body_top);
        let body_h = (meta.body_rows.min(usize::from(u16::MAX)) as u16).min(max_h);
        let rect = Rect::new(meta.rect.x, body_top, meta.rect.w, body_h);
        (!rect.is_empty()).then_some(rect)
    }

    pub(in crate::tui) fn inspector_scroll_offset(&self, kind: InspectorSelectionKind) -> usize {
        match kind {
            InspectorSelectionKind::Zoomed(id) => {
                if self.tool_blocks.focused_id() == Some(id) {
                    self.inspector_zoom_scroll()
                } else {
                    0
                }
            }
            InspectorSelectionKind::Side(id) | InspectorSelectionKind::Inline(id) => {
                self.tool_blocks.get(id).map_or(0, |b| b.scroll_from_bottom)
            }
        }
    }

    pub(in crate::tui) fn set_inspector_scroll_offset(
        &mut self,
        kind: InspectorSelectionKind,
        next: usize,
    ) -> bool {
        match kind {
            InspectorSelectionKind::Zoomed(id) => {
                if self.tool_blocks.focused_id() != Some(id) {
                    return false;
                }
                let changed = self.inspector_zoom_scroll() != next;
                self.set_inspector_zoom_scroll(next);
                if changed {
                    self.dirty |= DirtyFlags::WORKSPACE;
                }
                changed
            }
            InspectorSelectionKind::Side(id) | InspectorSelectionKind::Inline(id) => {
                let changed = self.tool_blocks.set_block_scroll(id, next);
                if changed {
                    self.dirty |= DirtyFlags::WORKSPACE;
                }
                changed
            }
        }
    }

    pub(in crate::tui) fn scroll_inspector_target(
        &mut self,
        kind: InspectorSelectionKind,
        up: bool,
        lines: usize,
    ) -> bool {
        let Some(meta) = self.inspector_meta_for(kind) else {
            return false;
        };
        let max_scroll = meta.total_lines.saturating_sub(meta.body_rows.max(1));
        let current = self.inspector_scroll_offset(kind);
        let next = step_scroll_offset(current, up, lines, max_scroll, ScrollAnchor::Bottom);
        self.set_inspector_scroll_offset(kind, next)
    }

    fn selection_viewport(&self, target: SelectionTarget) -> Option<SelectionViewport> {
        match target {
            SelectionTarget::Transcript => {
                let body_rect = self
                    .frame
                    .layout()
                    .and_then(|l| l.pane(PaneId::Transcript))
                    .unwrap_or_else(|| {
                        let fallback_start = u16::from(self.layout.show_top_bar);
                        let len = self.frame.all_transcript.len().max(1);
                        let h = len.min(usize::from(u16::MAX)) as u16;
                        Rect::new(0, fallback_start, self.frame.size.0.max(1), h)
                    });
                (!body_rect.is_empty()).then_some(SelectionViewport {
                    body_rect,
                    col_offset: 0,
                    anchor: ScrollAnchor::Bottom,
                    scroll_target: Some(ScrollTarget::Transcript),
                    dirty: DirtyFlags::WORKSPACE,
                })
            }
            SelectionTarget::Inspector(kind) => {
                let meta = self.inspector_meta_for(kind)?;
                let body_rect = Self::inspector_body_rect(meta)?;
                Some(SelectionViewport {
                    body_rect,
                    col_offset: 1,
                    anchor: ScrollAnchor::Bottom,
                    scroll_target: Some(ScrollTarget::Inspector(kind)),
                    dirty: DirtyFlags::WORKSPACE,
                })
            }
            SelectionTarget::Hint => {
                let body_rect = self.frame.layout()?.pane(PaneId::Hint)?;
                (!body_rect.is_empty()).then_some(SelectionViewport {
                    body_rect,
                    col_offset: 0,
                    anchor: ScrollAnchor::Top,
                    scroll_target: None,
                    dirty: DirtyFlags::HINT,
                })
            }
            SelectionTarget::Composer => {
                let body_rect = self.frame.layout()?.pane(PaneId::Composer)?;
                (!body_rect.is_empty()).then_some(SelectionViewport {
                    body_rect,
                    col_offset: 2,
                    anchor: ScrollAnchor::Top,
                    scroll_target: None,
                    dirty: DirtyFlags::COMPOSER,
                })
            }
            SelectionTarget::Subagents => {
                let body_rect = self.frame.layout()?.pane(PaneId::Subagents)?;
                (!body_rect.is_empty()).then_some(SelectionViewport {
                    body_rect,
                    col_offset: 0,
                    anchor: ScrollAnchor::Top,
                    scroll_target: None,
                    dirty: DirtyFlags::SUBAGENTS,
                })
            }
            SelectionTarget::Footer => {
                let body_rect = self.frame.layout()?.pane(PaneId::Footer)?;
                (!body_rect.is_empty()).then_some(SelectionViewport {
                    body_rect,
                    col_offset: 0,
                    anchor: ScrollAnchor::Top,
                    scroll_target: None,
                    dirty: DirtyFlags::FOOTER,
                })
            }
            SelectionTarget::Overlay(rect) => (!rect.is_empty()).then_some(SelectionViewport {
                body_rect: rect,
                col_offset: 0,
                anchor: ScrollAnchor::Top,
                scroll_target: None,
                dirty: DirtyFlags::OVERLAY,
            }),
        }
    }

    pub(in crate::tui) fn scroll_selection(
        &mut self,
        up: bool,
        lines: usize,
        viewport: usize,
    ) -> bool {
        let Some((target, lines_len, active_scroll_offset)) = self
            .frame
            .active_selection
            .as_ref()
            .map(|a| (a.target, a.selection.lines.len(), a.scroll_offset))
        else {
            return false;
        };
        let Some(vp) = self.selection_viewport(target) else {
            return false;
        };
        let Some(scroll_target) = vp.scroll_target else {
            return false;
        };
        let max_scroll = lines_len.saturating_sub(viewport.max(1));
        if max_scroll == 0 {
            return false;
        }
        let current = match scroll_target {
            ScrollTarget::Transcript => self.scroll.offset,
            ScrollTarget::Inspector(kind) => {
                active_scroll_offset.unwrap_or_else(|| self.inspector_scroll_offset(kind))
            }
        };
        let next = step_scroll_offset(current, up, lines, max_scroll, vp.anchor);
        let changed = next != current.min(max_scroll);
        match scroll_target {
            ScrollTarget::Transcript => {
                self.set_scroll_relative(next);
            }
            ScrollTarget::Inspector(kind) => {
                if let Some(active) = self.frame.active_selection.as_mut() {
                    active.scroll_offset = Some(next);
                }
                self.set_inspector_scroll_offset(kind, next);
                if changed {
                    self.dirty |= vp.dirty;
                }
            }
        }
        changed
    }

    fn extend_active_selection(&mut self, column: u16, row: u16) {
        let Some((target, lines_len, active_scroll_offset)) = self
            .frame
            .active_selection
            .as_ref()
            .map(|a| (a.target, a.selection.lines.len(), a.scroll_offset))
        else {
            return;
        };
        if lines_len == 0 {
            return;
        }
        let Some(vp) = self.selection_viewport(target) else {
            return;
        };
        let offset = match vp.scroll_target {
            Some(ScrollTarget::Transcript) => self.scroll.offset,
            Some(ScrollTarget::Inspector(kind)) => {
                active_scroll_offset.unwrap_or_else(|| self.inspector_scroll_offset(kind))
            }
            None => 0,
        };
        let (view_start, view_end, _) =
            viewport_line_range(lines_len, usize::from(vp.body_rect.h), offset, vp.anchor);
        let text_w = usize::from(vp.body_rect.w)
            .saturating_sub(vp.col_offset)
            .max(1);
        let (sel_col, sel_row) = if row < vp.body_rect.y {
            (0, view_start)
        } else if row >= vp.body_rect.bottom() {
            (text_w, view_end.saturating_sub(1))
        } else {
            let abs_row = view_start + usize::from(row - vp.body_rect.y);
            if abs_row >= lines_len {
                (text_w, lines_len.saturating_sub(1))
            } else {
                let rel_col = usize::from(
                    column
                        .saturating_sub(vp.body_rect.x)
                        .min(vp.body_rect.w.saturating_sub(1)),
                )
                .saturating_sub(vp.col_offset);
                (rel_col, abs_row)
            }
        };
        if let Some(selection) = self.frame.selection_mut() {
            selection.extend(sel_col, sel_row);
            self.frame.bump_selection_rev();
            self.dirty |= vp.dirty | DirtyFlags::HINT;
        }
    }

    fn step_drag_autoscroll(&mut self, column: u16, row: u16, from_tick: bool) -> bool {
        let Some((target, drag)) = self
            .frame
            .active_selection
            .as_ref()
            .and_then(|a| a.drag.map(|d| (a.target, d)))
        else {
            return false;
        };
        let Some(vp) = self.selection_viewport(target) else {
            return false;
        };
        if vp.scroll_target.is_none() {
            return false;
        }
        let top = vp.body_rect.y;
        let bottom = vp.body_rect.bottom();
        let viewport = usize::from(vp.body_rect.h).max(1);
        let now = Instant::now();
        if from_tick
            && now.saturating_duration_since(drag.last_autoscroll) < Duration::from_millis(50)
        {
            return false;
        }
        let scrolled = if row < top {
            let step = if row.saturating_add(2) <= top { 2 } else { 1 };
            self.scroll_selection(true, step, viewport)
        } else if row >= bottom {
            let step = if row >= bottom.saturating_add(2) {
                2
            } else {
                1
            };
            self.scroll_selection(false, step, viewport)
        } else if top == 0 && row == 0 {
            if from_tick {
                let dwell = if drag.anchor_viewport_row > 0 {
                    Duration::from_millis(180)
                } else {
                    Duration::from_millis(350)
                };
                if drag.moved
                    && drag
                        .entered_top_at
                        .is_some_and(|at| now.saturating_duration_since(at) >= dwell)
                {
                    self.scroll_selection(true, 1, viewport)
                } else {
                    false
                }
            } else {
                let same_top_cell = drag.moved && drag.column == column && drag.row == row;
                if same_top_cell {
                    self.scroll_selection(true, 1, viewport)
                } else {
                    false
                }
            }
        } else {
            false
        };
        if from_tick {
            if !scrolled {
                return false;
            }
            if let Some(d) = self.frame.selection_drag_mut() {
                d.last_autoscroll = now;
            }
            self.extend_active_selection(column, row);
            return true;
        }
        if let Some(d) = self.frame.selection_drag_mut() {
            let pos_changed = d.column != column || d.row != row;
            d.moved = true;
            d.column = column;
            d.row = row;
            if top == 0 && row == 0 {
                if d.entered_top_at.is_none() || pos_changed {
                    d.entered_top_at = Some(now);
                }
            } else {
                d.entered_top_at = None;
            }
            if scrolled {
                d.last_autoscroll = now;
            }
        }
        self.extend_active_selection(column, row);
        scrolled
    }

    pub(in crate::tui) fn tick_selection_autoscroll(&mut self) -> bool {
        let Some((column, row)) = self
            .frame
            .active_selection
            .as_ref()
            .and_then(|a| a.drag.map(|d| (d.column, d.row)))
        else {
            return false;
        };
        self.step_drag_autoscroll(column, row, true)
    }

    fn start_selection(
        &mut self,
        mouse: event::MouseEvent,
        target: SelectionTarget,
        lines: Vec<markdown::Line>,
    ) {
        let Some(vp) = self.selection_viewport(target) else {
            self.frame.last_click = None;
            self.clear_selection();
            return;
        };
        if !vp.body_rect.contains(mouse.column, mouse.row) || lines.is_empty() {
            self.frame.last_click = None;
            self.clear_selection();
            return;
        }
        let viewport = usize::from(vp.body_rect.h).max(1);
        let initial_scroll_offset = match vp.scroll_target {
            Some(ScrollTarget::Transcript) => {
                let max_scroll = lines.len().saturating_sub(viewport);
                let next = self.scroll.offset.min(max_scroll);
                if next == 0 {
                    self.set_scroll_relative(0);
                } else {
                    self.scroll.offset = next;
                }
                None
            }
            Some(ScrollTarget::Inspector(kind)) => {
                let raw = self.inspector_scroll_offset(kind);
                let max_scroll = lines.len().saturating_sub(viewport);
                Some(raw.min(max_scroll))
            }
            None => None,
        };
        let view_offset = match vp.scroll_target {
            Some(ScrollTarget::Transcript) => self.scroll.offset,
            Some(ScrollTarget::Inspector(_)) => initial_scroll_offset.unwrap_or(0),
            None => 0,
        };
        let (view_start, _, _) = viewport_line_range(lines.len(), viewport, view_offset, vp.anchor);
        let viewport_row = usize::from(mouse.row - vp.body_rect.y);
        let abs_row = view_start + viewport_row;
        let col = usize::from(mouse.column - vp.body_rect.x).saturating_sub(vp.col_offset);
        let is_double = self.is_double_click(mouse);
        let selection = if is_double {
            self.frame.last_click = None;
            selection::Selection::new_block(lines, col, abs_row)
        } else {
            self.frame.last_click = Some(LastClick {
                at: Instant::now(),
                column: mouse.column,
                row: mouse.row,
            });
            selection::Selection::new(lines, col, abs_row)
        };
        if let Some(selection) = selection {
            let drag = vp.scroll_target.map(|_| SelectionDrag {
                anchor_viewport_row: viewport_row,
                column: mouse.column,
                row: mouse.row,
                moved: false,
                entered_top_at: None,
                last_autoscroll: Instant::now(),
            });
            self.frame.active_selection = Some(ActiveSelection {
                selection,
                target,
                drag,
                scroll_offset: initial_scroll_offset,
            });
            self.frame.bump_selection_rev();
            self.dirty |= vp.dirty | DirtyFlags::HINT;
        } else {
            self.frame.last_click = None;
            self.clear_selection();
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
                self.start_selection(mouse, SelectionTarget::Overlay(sel_rect), lines);
                None
            }
            MouseEventKind::Drag(MouseButton::Left) => {
                if matches!(
                    self.frame.selection_target(),
                    Some(SelectionTarget::Overlay(_))
                ) {
                    self.on_mouse_drag(mouse);
                }
                None
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let had_overlay_down = matches!(
                    self.frame.selection_target(),
                    Some(SelectionTarget::Overlay(_))
                );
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
                if let Some(lines) = self.chrome_selection_snapshot(PaneId::Subagents) {
                    self.start_selection(mouse, SelectionTarget::Subagents, lines);
                    return;
                }
                self.clear_selection();
                self.frame.last_click = None;
                return;
            }
            Some(HitAction::FocusPane(PaneId::Inspector)) => {
                let zoom_mode = self.is_inspector_zoom();
                if zoom_mode {
                    self.zoom_focus = super::ZoomFocus::Detail;
                    self.dirty |= DirtyFlags::WORKSPACE;
                } else {
                    self.focus_composer();
                }
                if let Some(meta) = self.frame.inspector {
                    if !zoom_mode {
                        self.tool_blocks.set_focused(meta.block_id);
                    }
                    self.maybe_hydrate_selected_tool(sink);
                    let kind = if zoom_mode {
                        InspectorSelectionKind::Zoomed(meta.block_id)
                    } else {
                        InspectorSelectionKind::Side(meta.block_id)
                    };
                    if Self::inspector_body_rect(meta)
                        .is_some_and(|r| r.contains(mouse.column, mouse.row))
                    {
                        let lines = self.inspector_selection_snapshot(meta, zoom_mode);
                        self.start_selection(mouse, SelectionTarget::Inspector(kind), lines);
                    } else {
                        self.clear_selection();
                        self.frame.last_click = None;
                    }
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
                    if Self::inspector_body_rect(meta)
                        .is_some_and(|r| r.contains(mouse.column, mouse.row))
                    {
                        let lines = self.inspector_selection_snapshot(meta, false);
                        self.start_selection(
                            mouse,
                            SelectionTarget::Inspector(InspectorSelectionKind::Inline(block_id)),
                            lines,
                        );
                    } else {
                        self.clear_selection();
                        self.frame.last_click = None;
                    }
                    return;
                }
                if !self.frame.all_transcript.is_empty() {
                    let lines = self.transcript_selection_snapshot();
                    self.start_selection(mouse, SelectionTarget::Transcript, lines);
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
                let Some(lines) = self.chrome_selection_snapshot(pane) else {
                    self.frame.last_click = None;
                    self.clear_selection();
                    return;
                };
                let target = match pane {
                    PaneId::Hint => SelectionTarget::Hint,
                    PaneId::Composer => SelectionTarget::Composer,
                    PaneId::Subagents => SelectionTarget::Subagents,
                    PaneId::Footer => SelectionTarget::Footer,
                    _ => unreachable!(),
                };
                self.start_selection(mouse, target, lines);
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
        if !self.frame.has_selection() {
            return;
        }
        if self.frame.is_dragging() {
            self.step_drag_autoscroll(mouse.column, mouse.row, false);
        } else {
            self.extend_active_selection(mouse.column, mouse.row);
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
        if self.frame.has_selection() {
            self.extend_active_selection(mouse.column, mouse.row);
        }
        let mut copied = None;
        if let Some(active) = self.frame.active_selection.take() {
            if let (SelectionTarget::Inspector(kind), Some(scroll_offset)) =
                (active.target, active.scroll_offset)
            {
                self.set_inspector_scroll_offset(kind, scroll_offset);
            }
            copied = active.selection.text();
            self.frame.bump_selection_rev();
            self.dirty |= dirty_flags_for_selection_target(active.target) | DirtyFlags::HINT;
        }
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
