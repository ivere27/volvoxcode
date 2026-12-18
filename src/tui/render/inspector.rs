//! Side-docked, Zoomed, and Inline Tool Inspector pane painting on `Canvas`.
use super::chrome::safe_row_width;
use crate::tui::{
    canvas::Canvas,
    hit_map::{HitAction, HitMap, HitOwner, WheelTarget, LAYER_BASE},
    inspector::{self, BlockId, InspectorBadgeAction, InspectorPaneMeta},
    layout::{PaneId, Rect},
    markdown::{self, Face, Span},
    reducer::{viewport_line_range, InspectorSelectionKind, ScrollAnchor, SelectionTarget, State},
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
        self.zoom_focus.hash(&mut h);
        self.zoom_tree_scroll.hash(&mut h);
        self.frame.selection_rev.hash(&mut h);
        self.frame
            .active_selection
            .as_ref()
            .map(|a| (a.target, a.selection.lines.len(), a.scroll_offset))
            .hash(&mut h);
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
        expected_target: InspectorSelectionKind,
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
        let header_rows: u16 = 1;
        let (body_rows, has_footer) = if vis_len >= 3 {
            (vis_len - 2, true)
        } else if vis_len == 2 {
            (1, false)
        } else {
            (0, false)
        };
        let matched_selection = self
            .frame
            .active_selection
            .as_ref()
            .filter(|a| a.target == SelectionTarget::Inspector(expected_target));
        let live_detail;
        let (lines, raw_scroll): (&[markdown::Line], usize) =
            if let Some(active) = matched_selection {
                (
                    &active.selection.lines,
                    active
                        .scroll_offset
                        .unwrap_or_else(|| scroll_override.unwrap_or(block.scroll_from_bottom)),
                )
            } else {
                live_detail = self.tool_blocks.detail_lines_with_zoom(
                    block_id,
                    inner_w,
                    &self.highlights,
                    zoom_mode,
                );
                (
                    live_detail.as_slice(),
                    scroll_override.unwrap_or(block.scroll_from_bottom),
                )
            };
        let (body_start, body_end, eff_scroll) =
            viewport_line_range(lines.len(), body_rows, raw_scroll, ScrollAnchor::Bottom);
        let max_scroll = lines.len().saturating_sub(body_rows.max(1));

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
            if let Some(src_line) = lines.get(abs_idx) {
                let mut row_c = canvas.sub(Rect::new(0, local_y, row_w as u16, 1));
                row_c.draw_line_padded(1, 0, src_line, &self.theme, false, row_w as u16);
            }
            if let Some(active) = matched_selection {
                if let Some((col_off, selected)) = active.selection.fragment_spans(abs_idx) {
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
                    ((body_end * 100) / lines.len().max(1)).clamp(1, 100)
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
                    if self.is_zoom_master_detail() {
                        " ↑↓ select · Enter/←→ fold · Tab pane · f follow · Ctrl+O/Esc close"
                    } else {
                        " ←/→ tool · ↑↓/PgUp/PgDn scroll · f follow · Ctrl+O/Esc close"
                    },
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
                    lines.len(),
                    body_rows,
                    eff_scroll,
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
            total_lines: lines.len(),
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
        let expected_target = if zoom_mode {
            InspectorSelectionKind::Zoomed(focused_id)
        } else {
            InspectorSelectionKind::Side(focused_id)
        };

        if zoom_mode && rect.w >= 100 {
            let tree_w = ((usize::from(rect.w) * 30) / 100).clamp(28, 44) as u16;
            let tree_rect = Rect::new(rect.x, rect.y, tree_w, rect.h);
            let div_local_x = tree_w;
            let detail_local_x = tree_w.saturating_add(1);
            let detail_w = rect.w.saturating_sub(detail_local_x);
            let detail_rect = Rect::new(rect.x + detail_local_x, rect.y, detail_w, rect.h);

            hit_map.push_wheel(tree_rect, WheelTarget::ZoomTree);
            hit_map.push_click(tree_rect, HitAction::FocusZoomTree);
            hit_map.push_wheel(detail_rect, WheelTarget::Pane(PaneId::Inspector));
            hit_map.push_click(detail_rect, HitAction::FocusPane(PaneId::Inspector));

            // Paint left Activity Tree
            {
                let mut tree_canvas = canvas.sub(Rect::new(0, 0, tree_w, rect.h));
                tree_canvas.clear(self.theme.text.into(), self.theme.background.into());
                if let Some(block) = self.tool_blocks.get(focused_id) {
                    let tw = usize::from(tree_w);
                    let header_face = if self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree {
                        Face::ACCENT_BOLD
                    } else {
                        Face::MUTED
                    };
                    let header = vec![Span {
                        text: clip(&format!(" Activity Tree ({})", block.items.len()), tw),
                        face: header_face,
                    }];
                    tree_canvas.draw_line_padded(0, 0, &header, &self.theme, false, tree_w);

                    let vis_h = usize::from(rect.h);
                    let (body_rows, has_footer) = if vis_h >= 3 {
                        (vis_h - 2, true)
                    } else if vis_h == 2 {
                        (1, false)
                    } else {
                        (0, false)
                    };

                    // Build full unlimited tree rows for the focused block.
                    let paths = block.visible_paths(self.thoughts_config, true);
                    let selected_row_idx =
                        paths.iter().position(|&p| p == block.selected).unwrap_or(0);
                    let max_tree_scroll = paths.len().saturating_sub(body_rows.max(1));
                    let mut tree_scroll = self.zoom_tree_scroll.min(max_tree_scroll);
                    if self.zoom_tree_follow_selection && body_rows > 0 {
                        if selected_row_idx < tree_scroll {
                            tree_scroll = selected_row_idx;
                        } else if selected_row_idx >= tree_scroll + body_rows {
                            tree_scroll = selected_row_idx + 1 - body_rows;
                        }
                    }
                    self.zoom_tree_scroll = tree_scroll;

                    for row_i in 0..body_rows {
                        let abs_idx = tree_scroll + row_i;
                        let Some(&path) = paths.get(abs_idx) else {
                            break;
                        };
                        let local_y = 1 + row_i as u16;
                        let abs_y = rect.y + local_y;
                        let is_sel = path == block.selected;
                        let row_line = match path.child {
                            None => block.items.get(path.item).map(|entry| {
                                inspector::render_tool_item_row(entry, is_sel, tw, spinner)
                            }),
                            Some(cidx) => block
                                .items
                                .get(path.item)
                                .and_then(|e| e.as_tool())
                                .and_then(|parent| {
                                    let child = parent.children.get(cidx)?;
                                    let (vis, _) =
                                        parent.visible_child_indices(self.thoughts_config, true);
                                    let is_last = vis.last().copied() == Some(cidx);
                                    Some(inspector::render_child_item_row(
                                        child, is_sel, is_last, tw, spinner,
                                    ))
                                }),
                        };
                        if let Some(line) = row_line {
                            tree_canvas.draw_line_padded(
                                0,
                                local_y,
                                &line,
                                &self.theme,
                                false,
                                tree_w,
                            );
                        }
                        let row_hit = Rect::new(tree_rect.x, abs_y, tree_w, 1);
                        match path.child {
                            None => {
                                hit_map.push_click(
                                    row_hit,
                                    HitAction::SelectToolItem(focused_id, path.item),
                                );
                                if block
                                    .items
                                    .get(path.item)
                                    .and_then(|e| e.as_tool())
                                    .is_some_and(|t| t.is_subagent())
                                {
                                    let caret_w = 3u16.min(tree_w);
                                    hit_map.push_click(
                                        Rect::new(tree_rect.x, abs_y, caret_w, 1),
                                        HitAction::ToggleSubagentExpand(focused_id, path.item),
                                    );
                                }
                            }
                            Some(cidx) => {
                                hit_map.push_click(
                                    row_hit,
                                    HitAction::SelectToolChild(focused_id, path.item, cidx),
                                );
                            }
                        }
                    }

                    if has_footer {
                        let footer_y = rect.h.saturating_sub(1);
                        let hint = vec![Span {
                            text: clip(" Tab pane · Enter fold", tw),
                            face: Face::MUTED,
                        }];
                        tree_canvas.draw_line_padded(
                            0,
                            footer_y,
                            &hint,
                            &self.theme,
                            false,
                            tree_w,
                        );
                    }
                }
            }

            // Paint 1-col vertical divider
            for local_y in 0..rect.h {
                canvas.draw_str(
                    div_local_x,
                    local_y,
                    "│",
                    self.theme.subtle.into(),
                    self.theme.background.into(),
                    crate::tui::canvas::StyleBits::NONE,
                );
            }

            // Paint right Detail pane
            if detail_w > 0 {
                let mut detail_canvas = canvas.sub(Rect::new(detail_local_x, 0, detail_w, rect.h));
                self.frame.inspector = self.paint_inspector_block(
                    &mut detail_canvas,
                    detail_rect,
                    screen,
                    focused_id,
                    scroll_override,
                    zoom_mode,
                    spinner,
                    expected_target,
                    hit_map,
                );
            }
        } else {
            self.frame.inspector = self.paint_inspector_block(
                canvas,
                rect,
                screen,
                focused_id,
                scroll_override,
                zoom_mode,
                spinner,
                expected_target,
                hit_map,
            );
        }
        hit_map.end_owner();
        None
    }

    /// On-demand selection snapshot for an Inspector pane (hits `ToolBlockStore::detail_cache`).
    pub(in crate::tui) fn inspector_selection_snapshot(
        &self,
        meta: InspectorPaneMeta,
        zoom_mode: bool,
    ) -> Vec<markdown::Line> {
        let inner_w = usize::from(meta.rect.w).saturating_sub(1).max(1);
        let detail = self.tool_blocks.detail_lines_with_zoom(
            meta.block_id,
            inner_w,
            &self.highlights,
            zoom_mode,
        );
        (*detail).clone()
    }
}
