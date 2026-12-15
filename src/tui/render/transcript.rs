//! `Transcript` workspace pane painter with `InspectorMode::Inline` dynamic
//! `Canvas::sub()` tool-block splitting and dynamic `HitMap` registration.
use super::chrome::safe_row_width;
use crate::tui::{
    canvas::Canvas,
    hit_map::{HitAction, HitMap, HitOwner, WheelTarget, LAYER_BASE},
    inspector::{self, BlockId, BlockRowKind, InlineBlockMeta},
    layout::{preset, Axis, InspectorMode, PaneId, Rect},
    markdown,
    reducer::{SelectionTarget, State},
    transcript::BlockSpan,
};
use std::hash::{Hash, Hasher};

impl State {
    pub(super) fn transcript_paint_key(&self, rect: Rect, side_split: bool) -> u64 {
        let mut h = super::FnvHasher::new();
        rect.x.hash(&mut h);
        rect.y.hash(&mut h);
        rect.w.hash(&mut h);
        rect.h.hash(&mut h);
        side_split.hash(&mut h);
        self.transcript.revision().hash(&mut h);
        self.tool_blocks.layout_rev().hash(&mut h);
        self.tool_blocks.content_rev().hash(&mut h);
        self.highlights.rev().hash(&mut h);
        self.turn.stream_step.hash(&mut h);
        self.turn.stream.len().hash(&mut h);
        self.turn.stream.as_bytes().last().copied().hash(&mut h);
        self.scroll.offset.hash(&mut h);
        self.scroll.anchor_deficit.hash(&mut h);
        self.turn.tool_approvals.len().hash(&mut h);
        if let Some(front) = self.turn.tool_approvals.front() {
            front.id.hash(&mut h);
            front.call_count.hash(&mut h);
            front.shell_allow_prefixes.len().hash(&mut h);
        }
        (self.layout.inspector.mode as u8).hash(&mut h);
        self.layout.inspector.width_pct.hash(&mut h);
        (self.layout.inspector.after_turn as u8).hash(&mut h);
        self.layout.inspector.follow.hash(&mut h);
        self.layout.inspector.min_split_width.hash(&mut h);
        (self.thoughts_config.display as u8).hash(&mut h);
        self.frame.selection_rev.hash(&mut h);
        self.frame.selection.is_some().hash(&mut h);
        self.frame
            .selection
            .as_ref()
            .map(|s| s.lines.len())
            .hash(&mut h);
        (self.frame.selection_target as u8).hash(&mut h);
        self.frame.inline_inspector_target.hash(&mut h);
        if self.tool_blocks.has_running_tools() {
            self.spinner_tick().hash(&mut h);
        }
        h.finish()
    }

    /// Paint `PaneId::Transcript` (including dynamic `InspectorMode::Inline` sub-views)
    /// into `canvas` (already clipped to `rect`).
    pub(super) fn paint_transcript_pane(
        &mut self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        screen: Rect,
        side_split: bool,
        hit_map: &mut HitMap,
    ) -> Option<(u16, u16)> {
        hit_map.begin_owner(HitOwner::Pane(PaneId::Transcript), LAYER_BASE);
        self.frame.blocks.clear();
        if rect.is_empty() {
            self.frame.all_transcript.clear();
            hit_map.end_owner();
            return None;
        }
        hit_map.push_click(rect, HitAction::FocusPane(PaneId::Transcript));
        hit_map.push_wheel(rect, WheelTarget::Pane(PaneId::Transcript));

        canvas.clear(self.theme.text.into(), self.theme.background.into());
        let w = usize::from(rect.w);
        let viewport = usize::from(rect.h);
        let spinner = self.spinner();
        let inline_rects = if !side_split && self.layout.inspector.mode == InspectorMode::Inline {
            preset::inline_split_rects(rect, &self.layout.inspector)
        } else {
            None
        };
        let inline_dims = inline_rects.map(|(l, _, r)| (l.w, r.w));

        let transcript_selection = self
            .frame
            .selection
            .as_ref()
            .filter(|_| self.frame.selection_target == SelectionTarget::Transcript);

        let (start, effective_scroll, painted, all_snapshot, block_spans) = if let Some(selection) =
            transcript_selection
        {
            let (start, end) = self.selection_view_range(selection.lines.len(), viewport);
            let eff = selection.lines.len().saturating_sub(end);
            let spans: Vec<BlockSpan> = self.frame.all_transcript.block_spans().cloned().collect();
            (
                start,
                eff,
                selection.lines[start..end].to_vec(),
                None,
                spans,
            )
        } else {
            // Release the previous snapshot first so the wrap cache appends in place.
            self.frame.all_transcript.clear();
            let (all, _, _) = self.transcript_lines_for_rect(rect, side_split, spinner);
            self.sync_scroll_anchor(all.len(), all.evicted_lines(), w, all.visible_stream_len());
            let (start, end) = self.selection_view_range(all.len(), viewport);
            let eff = all.len().saturating_sub(end);
            let painted = all.slice(start, end);
            let spans: Vec<BlockSpan> = all.block_spans().cloned().collect();
            (start, eff, painted, Some(all), spans)
        };

        let end = start + painted.len();

        // Build per-row lookup for visible tool blocks & register block row hitboxes.
        let mut row_owner: Vec<Option<(BlockId, BlockRowKind, bool)>> = vec![None; painted.len()];
        let mut pending_inline: Vec<(usize, BlockId, Rect, Rect)> = Vec::new();
        for span in &block_spans {
            if span.end_line <= start || span.start_line >= end {
                continue;
            }
            let content_end = if span.has_bottom_border {
                span.end_line.saturating_sub(1)
            } else {
                span.end_line
            };
            let vis_vstart = span.start_line.max(start);
            let vis_vend = content_end.min(end);
            if vis_vstart >= vis_vend {
                continue;
            }
            let Some(block) = self.tool_blocks.get(span.block_id) else {
                continue;
            };
            let is_inline_split =
                inline_rects.is_some() && !block.is_collapsed() && block.has_tools();
            let vis_row_start = rect.y + (vis_vstart - start) as u16;
            let vis_row_end = rect.y + (vis_vend - start) as u16;
            let vis_h = vis_row_end.saturating_sub(vis_row_start);

            let (left_w_u16, divider_x) =
                if let (true, Some((l, d, r))) = (is_inline_split, inline_rects) {
                    let div_rect = Rect::new(d.x, vis_row_start, 1, vis_h);
                    let insp_rect = Rect::new(r.x, vis_row_start, r.w, vis_h);
                    let meta_idx = self.frame.blocks.len();
                    pending_inline.push((meta_idx, span.block_id, div_rect, insp_rect));
                    (l.w, Some(d.x))
                } else {
                    (rect.w, None)
                };

            for vrow in vis_vstart..vis_vend {
                let rel_in_span = vrow - span.start_line;
                let rel_in_view = vrow - start;
                let abs_y = rect.y + rel_in_view as u16;
                let kind = span
                    .row_kinds
                    .get(rel_in_span)
                    .copied()
                    .unwrap_or(BlockRowKind::Padding);
                row_owner[rel_in_view] = Some((span.block_id, kind, is_inline_split));
                let row_hit_rect = Rect::new(rect.x, abs_y, left_w_u16, 1);
                match kind {
                    BlockRowKind::CollapsedHeader | BlockRowKind::Header => {
                        hit_map.push_click(
                            row_hit_rect,
                            HitAction::ToggleBlockCollapse(span.block_id),
                        );
                    }
                    BlockRowKind::ToolItem(idx) => {
                        hit_map.push_click(
                            row_hit_rect,
                            HitAction::SelectToolItem(span.block_id, idx),
                        );
                        if block
                            .items
                            .get(idx)
                            .and_then(|e| e.as_tool())
                            .is_some_and(|t| t.is_subagent())
                        {
                            let caret_w = 3u16.min(left_w_u16);
                            hit_map.push_click(
                                Rect::new(rect.x, abs_y, caret_w, 1),
                                HitAction::ToggleSubagentExpand(span.block_id, idx),
                            );
                        }
                    }
                    BlockRowKind::ChildItem(idx, cidx) => {
                        hit_map.push_click(
                            row_hit_rect,
                            HitAction::SelectToolChild(span.block_id, idx, cidx),
                        );
                    }
                    BlockRowKind::ChildOverflow(idx) => {
                        hit_map.push_click(
                            row_hit_rect,
                            HitAction::ExpandSubagentChildren(span.block_id, idx),
                        );
                    }
                    _ => {}
                }
            }

            self.frame.blocks.push(InlineBlockMeta {
                block_id: span.block_id,
                vis_row_start,
                vis_row_end,
                left_col_start: rect.x,
                left_col_end: rect.x + left_w_u16,
                divider_x,
                inspector: None,
            });
        }

        // Paint transcript rows (left column when inline split owns the row).
        let transcript_sel_active = self.frame.selection.is_some()
            && self.frame.selection_target == SelectionTarget::Transcript;
        for (row, cached_line) in painted.iter().enumerate() {
            let local_y = row as u16;
            let abs_y = rect.y + local_y;
            let row_safe_w = safe_row_width(abs_y, screen.w, screen.h)
                .saturating_sub(usize::from(rect.x))
                .min(w);
            let owner = row_owner[row];
            let col_limit = if let Some((_, _, true)) = owner {
                inline_dims
                    .map_or(row_safe_w, |(lw, _)| usize::from(lw))
                    .min(row_safe_w)
            } else {
                row_safe_w
            };

            // For visible ToolItem / ChildItem rows, paint live selection marker `›` directly
            // during viewport compositing so moving selection incurs 0 LineCache invalidations.
            let live_item_line: Option<markdown::Line> = if !transcript_sel_active {
                match owner {
                    Some((bid, BlockRowKind::ToolItem(idx), _)) => {
                        self.tool_blocks.get(bid).and_then(|block| {
                            let item = block.items.get(idx)?;
                            let selected = block.selected == inspector::SelectionPath::item(idx);
                            Some(inspector::render_tool_item_row(
                                item, selected, col_limit, spinner,
                            ))
                        })
                    }
                    Some((bid, BlockRowKind::ChildItem(idx, cidx), _)) => {
                        self.tool_blocks.get(bid).and_then(|block| {
                            let parent = block.items.get(idx)?.as_tool()?;
                            let child = parent.children.get(cidx)?;
                            let (vis, _) =
                                parent.visible_child_indices(self.thoughts_config, false);
                            let is_last = vis.last().copied() == Some(cidx);
                            let selected =
                                block.selected == inspector::SelectionPath::child(idx, cidx);
                            Some(inspector::render_child_item_row(
                                child, selected, is_last, col_limit, spinner,
                            ))
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            let line = live_item_line.as_ref().unwrap_or(cached_line);

            let mut row_canvas = canvas.sub(Rect::new(0, local_y, col_limit as u16, 1));
            row_canvas.draw_line_padded(0, 0, line, &self.theme, false, col_limit as u16);

            if transcript_sel_active {
                if let Some((column, selected)) = self
                    .frame
                    .selection
                    .as_ref()
                    .and_then(|selection| selection.fragment_spans(start + row))
                {
                    if !selected.is_empty() && column < col_limit {
                        let clipped_sel = inspector::clip_rendered_line(
                            &selected,
                            col_limit.saturating_sub(column),
                        );
                        if !clipped_sel.is_empty() {
                            row_canvas.draw_line(column as u16, 0, &clipped_sel, &self.theme, true);
                        }
                    }
                }
            }
        }

        // Paint inline sticky split dividers & right Inspector sub-views via Canvas::sub_abs().
        let active_inline_sel = self.frame.inline_inspector_target;
        for (meta_idx, block_id, div_rect, insp_rect) in pending_inline {
            let local_div_x = div_rect.x.saturating_sub(rect.x);
            let local_div_y = div_rect.y.saturating_sub(rect.y);
            canvas.draw_vline(
                local_div_x,
                local_div_y,
                div_rect.h,
                '│',
                self.theme.subtle.into(),
                self.theme.background.into(),
            );
            hit_map.push_divider(div_rect, Axis::Horizontal, HitAction::ResizeInlineInspector);
            hit_map.push_wheel(insp_rect, WheelTarget::InlineInspector(block_id));

            let sel_matches = active_inline_sel == Some(block_id);
            let mut insp_canvas = canvas.sub_abs(insp_rect);
            if let Some(meta) = self.paint_inspector_block(
                &mut insp_canvas,
                insp_rect,
                screen,
                block_id,
                None,
                false,
                spinner,
                sel_matches,
                hit_map,
            ) {
                if let Some(pb) = self.frame.blocks.get_mut(meta_idx) {
                    pb.inspector = Some(meta);
                }
            }
        }

        if let Some(all) = all_snapshot {
            self.frame.all_transcript = all;
        }
        self.scroll.offset = effective_scroll;
        self.frame.effective_scroll = effective_scroll;
        if effective_scroll == 0 && self.scroll.anchor_deficit.is_none() {
            self.scroll.has_unread_below = false;
        }
        self.scroll.relative = false;
        self.frame.transcript_start = start;
        hit_map.end_owner();
        None
    }

    /// On-demand transcript selection snapshot (copies `all_transcript` once on mouse-down).
    pub(in crate::tui) fn transcript_selection_snapshot(&self) -> Vec<markdown::Line> {
        self.frame.all_transcript.to_vec()
    }
}
