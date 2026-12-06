//! Side-docked, Zoomed, and Inline Tool Inspector pane painting on `Canvas`.
use super::chrome::safe_row_width;
use crate::tui::{
    canvas::Canvas,
    hit_map::{HitAction, HitMap, HitOwner, WheelTarget, LAYER_BASE},
    inspector::{self, BlockId, InspectorBadgeAction, InspectorPaneMeta},
    layout::{PaneId, Rect},
    markdown::{self, Face, Span},
    reducer::{SelectionTarget, State},
    transcript::clip,
};
use std::hash::{Hash, Hasher};
use unicode_width::UnicodeWidthStr;

impl State {
    pub(super) fn inspector_paint_key(&self, rect: Rect) -> u64 {
        let mut h = super::FnvHasher::new();
        rect.x.hash(&mut h);
        rect.y.hash(&mut h);
        rect.w.hash(&mut h);
        rect.h.hash(&mut h);
        self.tool_blocks.layout_rev().hash(&mut h);
        self.tool_blocks.content_rev().hash(&mut h);
        self.tool_blocks.focused_id().hash(&mut h);
        self.highlights.rev().hash(&mut h);
        self.is_inspector_zoom().hash(&mut h);
        self.inspector_zoom_scroll().hash(&mut h);
        self.frame.selection_rev.hash(&mut h);
        (self.frame.selection_target == SelectionTarget::Inspector).hash(&mut h);
        self.frame.inline_inspector_target.hash(&mut h);
        if self.tool_blocks.has_running_tools() {
            self.spinner_tick().hash(&mut h);
        }
        h.finish()
    }

    /// Paint a Tool Inspector pane (Side, Zoomed, or Inline sub-view) into `canvas`
    /// (already clipped to `rect`) and register badge click hitboxes in `hit_map`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_inspector_block(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        block_id: BlockId,
        scroll_override: Option<usize>,
        zoom_mode: bool,
        spinner: &str,
        selection_matches: bool,
        hit_map: &mut HitMap,
    ) -> Option<InspectorPaneMeta> {
        let vis_len = usize::from(rect.h);
        let col_len = usize::from(rect.w);
        if vis_len == 0 || col_len == 0 {
            return None;
        }
        let block = self.tool_blocks.get(block_id)?;
        canvas.clear(self.theme.text.into(), self.theme.background.into());

        let inner_w = col_len.saturating_sub(1).max(1);
        let detail = self
            .tool_blocks
            .detail_lines(block_id, inner_w, &self.highlights);
        let header_rows: u16 = 1;
        let (body_rows, has_footer) = if vis_len >= 3 {
            (vis_len - 2, true)
        } else if vis_len == 2 {
            (1, false)
        } else {
            (0, false)
        };
        let max_scroll = detail.len().saturating_sub(body_rows.max(1));
        let eff_scroll = scroll_override
            .unwrap_or(block.scroll_from_bottom)
            .min(max_scroll);
        let body_end = detail.len().saturating_sub(eff_scroll);
        let body_start = body_end.saturating_sub(body_rows);

        // Row 0: Sticky header
        let row0_w = safe_row_width(rect.y, screen.w, screen.h)
            .saturating_sub(usize::from(rect.x))
            .min(col_len);
        let header_line = if zoom_mode {
            let mut h = inspector::inspector_header_line(block, row0_w, spinner);
            if let Some(first) = h.first_mut() {
                if let Some(rest) = first.text.strip_prefix(" Inspector") {
                    first.text = format!(" Inspector [Zoom]{rest}");
                }
            }
            inspector::clip_rendered_line(&h, row0_w)
        } else {
            inspector::inspector_header_line(block, row0_w, spinner)
        };
        canvas.draw_line_padded(0, 0, &header_line, &self.theme, false, row0_w as u16);

        // Body rows (1..1+body_rows) with 1-cell left margin.
        for i in 0..body_rows {
            let local_y = header_rows + i as u16;
            let abs_y = rect.y + local_y;
            let row_w = safe_row_width(abs_y, screen.w, screen.h)
                .saturating_sub(usize::from(rect.x))
                .min(col_len);
            let abs_idx = body_start + i;
            if let Some(src_line) = detail.get(abs_idx) {
                let mut row_c = canvas.sub(Rect::new(0, local_y, row_w as u16, 1));
                row_c.draw_line_padded(1, 0, src_line, &self.theme, false, row_w as u16);
            }
            if selection_matches {
                if let Some((col_off, selected)) = self
                    .frame
                    .selection
                    .as_ref()
                    .filter(|_| self.frame.selection_target == SelectionTarget::Inspector)
                    .and_then(|sel| sel.fragment_spans(abs_idx))
                {
                    let draw_col = col_off.saturating_add(1);
                    if !selected.is_empty() && draw_col < row_w {
                        let clipped_sel = inspector::clip_rendered_line(
                            &selected,
                            row_w.saturating_sub(draw_col),
                        );
                        canvas.draw_line(draw_col as u16, local_y, &clipped_sel, &self.theme, true);
                    }
                }
            }
        }

        // Bottom status/scroll footer row + clickable badge hitbox
        let has_active_block = self.tool_blocks.active_block().is_some();
        if has_footer {
            let local_yf = rect.h.saturating_sub(1);
            let abs_yf = rect.y + local_yf;
            let row_w = safe_row_width(abs_yf, screen.w, screen.h)
                .saturating_sub(usize::from(rect.x))
                .min(col_len);
            let (footer_line, badge_cols) = if zoom_mode {
                let pct = if max_scroll == 0 {
                    100
                } else {
                    ((body_end * 100) / detail.len().max(1)).clamp(1, 100)
                };
                let (right, bface, action) = if block.active {
                    if !block.follow_tool {
                        let label = if eff_scroll > 0 {
                            format!("[▶ Follow {pct}%]")
                        } else {
                            "[▶ Follow]".to_owned()
                        };
                        (
                            label,
                            Face::ACCENT_BOLD,
                            Some(InspectorBadgeAction::ToggleFollow),
                        )
                    } else if eff_scroll > 0 {
                        (
                            format!("[↓ Live {pct}%]"),
                            Face::ACCENT_BOLD,
                            Some(InspectorBadgeAction::JumpToBottom),
                        )
                    } else {
                        (
                            "[● Follow]".to_owned(),
                            Face::HIGHLIGHT,
                            Some(InspectorBadgeAction::ToggleFollow),
                        )
                    }
                } else if has_active_block {
                    (
                        "[▶ Follow]".to_owned(),
                        Face::ACCENT_BOLD,
                        Some(InspectorBadgeAction::ToggleFollow),
                    )
                } else if eff_scroll > 0 {
                    (
                        format!("[↓ Bottom {pct}%]"),
                        Face::ACCENT_BOLD,
                        Some(InspectorBadgeAction::JumpToBottom),
                    )
                } else {
                    (format!("[{pct}%]"), Face::MUTED, None)
                };
                let right_clean = clip(&right, row_w);
                let right_w = right_clean.width();
                let left_hint = clip(
                    " ←/→ tool · ↑↓/PgUp/PgDn scroll · f follow · Ctrl+O/Esc close",
                    row_w.saturating_sub(right_w + 1),
                );
                let left_w = left_hint.width();
                let pad = row_w.saturating_sub(left_w + right_w);
                let mut line = Vec::new();
                if !left_hint.is_empty() {
                    line.push(Span {
                        text: left_hint,
                        face: Face::MUTED,
                    });
                }
                if pad > 0 {
                    line.push(Span {
                        text: " ".repeat(pad),
                        face: Face::MUTED,
                    });
                }
                let bstart = left_w + pad;
                if !right_clean.is_empty() {
                    line.push(Span {
                        text: right_clean,
                        face: bface,
                    });
                }
                let hit = action.map(|act| (bstart, bstart + right_w, act));
                (line, hit)
            } else {
                inspector::inspector_footer_line(
                    block,
                    has_active_block,
                    detail.len(),
                    body_rows,
                    row_w,
                )
            };
            canvas.draw_line_padded(0, local_yf, &footer_line, &self.theme, false, row_w as u16);
            if let Some((s, e, act)) = badge_cols {
                if e > s {
                    hit_map.push_click(
                        Rect::new(rect.x + s as u16, abs_yf, (e - s) as u16, 1),
                        HitAction::InspectorBadge(block_id, act),
                    );
                }
            }
        }

        Some(InspectorPaneMeta {
            block_id,
            rect,
            header_rows,
            body_rows,
            body_start,
            total_lines: detail.len(),
        })
    }

    /// Paint top-level `PaneId::Inspector` (Side-docked or Zoomed workspace pane).
    pub(super) fn paint_inspector_pane(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        hit_map: &mut HitMap,
    ) -> Option<(u16, u16)> {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Inspector), LAYER_BASE);
        self.frame.inspector = None;
        if rect.is_empty() {
            hit_map.end_owner();
            return None;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Inspector));
        hit_map.push_wheel(rect, WheelTarget::Pane(PaneId::Inspector));

        let zoom_mode = self.is_inspector_zoom();
        let Some(focused_id) = self.tool_blocks.focused_id() else {
            canvas.clear(self.theme.text.into(), self.theme.background.into());
            if zoom_mode {
                self.exit_zoom();
            }
            hit_map.end_owner();
            return None;
        };
        let spinner = self.spinner();
        let scroll_override = zoom_mode.then(|| self.inspector_zoom_scroll());
        let sel_matches = zoom_mode || self.frame.inline_inspector_target.is_none();
        self.frame.inspector = self.paint_inspector_block(
            canvas,
            rect,
            screen,
            focused_id,
            scroll_override,
            zoom_mode,
            spinner,
            sel_matches,
            hit_map,
        );
        hit_map.end_owner();
        None
    }

    /// On-demand selection snapshot for an Inspector pane (hits `ToolBlockStore::detail_cache`).
    pub(in crate::tui) fn inspector_selection_snapshot(
        &self,
        meta: InspectorPaneMeta,
    ) -> Vec<markdown::Line> {
        let inner_w = usize::from(meta.rect.w).saturating_sub(1).max(1);
        let detail = self
            .tool_blocks
            .detail_lines(meta.block_id, inner_w, &self.highlights);
        (*detail).clone()
    }
}
