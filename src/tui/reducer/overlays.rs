use super::{EffectSink, FocusTarget, State};
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        alerts::AlertsOverlay,
        dirty::DirtyFlags,
        layout::{preset, InspectorMode, PaneId, Rect},
        ui::overlay::Overlay,
        worker::{Command, RpcMode, RpcTag},
    },
};

impl State {
    pub(in crate::tui) fn toggle_inspector_mode(&mut self, sink: &mut dyn EffectSink) {
        let mut cfg = self.layout.inspector;
        if cfg.mode == InspectorMode::Off {
            cfg.mode = if self.inspector_last_active_mode == InspectorMode::Off {
                InspectorMode::Inline
            } else {
                self.inspector_last_active_mode
            };
        } else {
            self.inspector_last_active_mode = cfg.mode;
            cfg.mode = InspectorMode::Off;
        }
        self.apply_inspector_config(cfg, false);
        if cfg.mode != InspectorMode::Off {
            self.maybe_hydrate_selected_tool(sink);
        }
    }

    pub(in crate::tui) fn maybe_hydrate_selected_tool(&mut self, sink: &mut dyn EffectSink) {
        let Some(session_id) = self
            .turn
            .active
            .as_deref()
            .or(self.session.conversation_id.as_deref())
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return;
        };
        let allow_collapsed =
            self.is_inspector_zoom() || self.layout.inspector.mode == InspectorMode::Side;
        let Some((block_id, item_idx, item_id, previous_state)) = self
            .tool_blocks
            .begin_hydration_for_focused(allow_collapsed)
        else {
            return;
        };
        self.dirty |= DirtyFlags::WORKSPACE;
        self.send(
            sink,
            Command::Rpc {
                tag: RpcTag::TimelineItemDetail {
                    session_id: session_id.clone(),
                    block_id,
                    item_idx,
                    item_id: item_id.clone(),
                    previous_state,
                },
                req: Box::new(RpcRequest::GetTimelineItem(pb::TimelineItemRef {
                    session_id,
                    item_id,
                })),
                mode: RpcMode::Concurrent,
            },
        );
    }

    pub(in crate::tui) fn toggle_inspector_zoom(&mut self, sink: &mut dyn EffectSink) {
        if self.layout.zoomed_pane.is_some() {
            self.close_shortcuts();
            self.close_alerts();
            self.exit_zoom();
            self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::WORKSPACE | DirtyFlags::HINT;
        } else if let FocusTarget::Pane(pane) = self.focus {
            if pane.is_workspace() {
                self.close_shortcuts();
                self.close_alerts();
                self.layout.zoomed_pane = Some(pane);
                self.layout.bump_rev();
                self.clear_selection();
                self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::WORKSPACE | DirtyFlags::HINT;
                if pane == PaneId::Inspector {
                    self.maybe_hydrate_selected_tool(sink);
                }
            }
        } else if self.tool_blocks.focused_block().is_some() {
            self.close_shortcuts();
            self.close_alerts();
            self.layout.zoomed_pane = Some(PaneId::Inspector);
            self.layout.bump_rev();
            self.focus = FocusTarget::Pane(PaneId::Inspector);
            self.inspector_zoom_scroll = 0;
            self.clear_selection();
            self.dirty |= DirtyFlags::LAYOUT | DirtyFlags::WORKSPACE | DirtyFlags::HINT;
            self.maybe_hydrate_selected_tool(sink);
        } else {
            self.close_shortcuts();
            self.close_alerts();
        }
    }

    pub(in crate::tui) fn toggle_thoughts_display_global(&mut self) {
        use crate::domain::ThoughtsDisplayMode;
        let next = match self.thoughts_config.display {
            ThoughtsDisplayMode::Expanded => ThoughtsDisplayMode::Minimal,
            _ => ThoughtsDisplayMode::Expanded,
        };
        self.thoughts_config.display = next;
        if let Some(prefs) = self.session.preferences.as_ref() {
            let _ = prefs.set_thoughts_config(&self.thoughts_config);
        }
        self.tool_blocks.clear_standalone_thought_overrides();
        self.tool_blocks.bump_layout_rev();
        self.dirty |= DirtyFlags::WORKSPACE;
        let detail = match next {
            ThoughtsDisplayMode::Expanded => "always expanded for current & future turns",
            _ => "compact 1-line summary for current & future turns",
        };
        self.log(&format!(
            "Thoughts display: {} ({detail}; Alt+Shift+T to toggle).",
            next.as_str()
        ));
    }

    pub(in crate::tui) fn can_open_shortcuts(&self) -> bool {
        self.composer.editor.text.is_empty()
            && !self.has_overlay()
            && !self.is_inspector_zoom()
            && self.turn.tool_approvals.is_empty()
            && self.composer.completion.is_none()
            && self.composer.mention.is_none()
    }

    pub(in crate::tui) fn show_footer_shortcut_hint(&self) -> bool {
        !self.busy() && self.can_open_shortcuts()
    }

    pub(in crate::tui) fn open_shortcuts(&mut self) {
        self.overlay = Some(Overlay::Shortcuts { scroll: 0 });
        self.clear_selection();
        self.dirty |= DirtyFlags::OVERLAY | DirtyFlags::FOOTER;
    }

    pub(in crate::tui) fn close_shortcuts(&mut self) {
        if self.is_shortcuts_open() {
            self.overlay = None;
            self.dirty |= DirtyFlags::OVERLAY | DirtyFlags::FOOTER;
        }
    }

    pub(in crate::tui) fn can_open_alerts(&self) -> bool {
        self.composer.editor.text.is_empty()
            && !self.has_overlay()
            && !self.is_inspector_zoom()
            && self.composer.completion.is_none()
            && self.composer.mention.is_none()
    }

    pub(in crate::tui) fn open_alerts(&mut self) {
        self.alerts.mark_all_read();
        self.overlay = Some(Overlay::Alerts(AlertsOverlay::new()));
        self.clear_selection();
        self.dirty |= DirtyFlags::OVERLAY | DirtyFlags::POPUP | DirtyFlags::FOOTER;
    }

    pub(in crate::tui) fn close_alerts(&mut self) {
        if self.is_alerts_open() {
            self.alerts.mark_all_read();
            self.overlay = None;
            self.dirty |= DirtyFlags::OVERLAY | DirtyFlags::POPUP | DirtyFlags::FOOTER;
        }
    }

    pub(in crate::tui) fn alerts_overlay_rect(&self) -> Rect {
        if let Some(rect) = self.frame.renderer.last_overlay_rect() {
            return rect;
        }
        if let Some(layout) = self.frame.layout() {
            if let Some(Overlay::Alerts(panel)) = self.overlay.as_ref() {
                return crate::tui::layout::place(
                    layout.screen,
                    layout.workspace,
                    panel.placement(layout.workspace),
                );
            }
        }
        let w = self.frame.size.0.max(80);
        let h = self.frame.size.1.max(24);
        Rect::new(
            0,
            0,
            w,
            ((h as usize * 3) / 4).max(12).min(h as usize) as u16,
        )
    }

    pub(in crate::tui) fn scroll_alerts_detail(&mut self, up: bool, lines: usize) {
        let rect = self.alerts_overlay_rect();
        if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
            let max_scroll = panel.detail_max_scroll(&self.alerts, rect);
            let prev = panel.detail_scroll;
            panel.scroll_detail(up, lines, max_scroll);
            if panel.detail_scroll != prev {
                self.dirty |= DirtyFlags::OVERLAY;
            }
        }
    }

    pub(in crate::tui) fn dismiss_toasts(&mut self) {
        if self.alerts.dismiss_toasts() {
            self.dirty |= DirtyFlags::POPUP;
        }
    }

    pub(in crate::tui) fn clear_alerts(&mut self) {
        if self.alerts.clear() {
            if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                panel.selected = 0;
                panel.detail_scroll = 0;
            }
            self.dirty |= DirtyFlags::OVERLAY | DirtyFlags::POPUP | DirtyFlags::FOOTER;
        }
    }

    pub(in crate::tui) fn copy_selected_alert(&mut self, sink: &mut dyn EffectSink) {
        let Some(selected) = self.overlay.as_ref().and_then(|o| match o {
            Overlay::Alerts(panel) => Some(panel.selected),
            _ => None,
        }) else {
            return;
        };
        let Some(entry) = self.alerts.get(selected) else {
            return;
        };
        let payload = format!("[{}] {}", entry.source, entry.message);
        self.copy_text(&payload, true, sink);
    }

    pub(in crate::tui) fn scroll_shortcuts(
        &mut self,
        up: bool,
        lines: usize,
        to_edge: Option<bool>,
    ) {
        let Some(Overlay::Shortcuts { scroll: current }) = self.overlay else {
            return;
        };
        let width = self
            .frame
            .layout()
            .map(|l| usize::from(l.workspace.w))
            .unwrap_or_else(|| usize::from(self.frame.size.0.max(80)));
        let avail_rows = self
            .frame
            .layout()
            .map(|l| usize::from(l.workspace.h))
            .unwrap_or(16);
        let (total_rows, visible_rows) = self.shortcuts_panel_metrics(width, avail_rows);
        let max_scroll = total_rows.saturating_sub(visible_rows);
        let next = match to_edge {
            Some(true) => 0,
            Some(false) => max_scroll,
            None => {
                let current = current.min(max_scroll);
                if up {
                    current.saturating_sub(lines)
                } else {
                    current.saturating_add(lines).min(max_scroll)
                }
            }
        };
        if let Some(Overlay::Shortcuts { scroll }) = self.overlay.as_mut() {
            *scroll = next;
            self.dirty |= DirtyFlags::OVERLAY;
        }
    }

    pub(in crate::tui) fn select_prev_next_tool(
        &mut self,
        next: bool,
        sink: &mut dyn EffectSink,
    ) -> bool {
        let changed = self.tool_blocks.select_prev_next_with_cfg(
            next,
            self.thoughts_config,
            self.is_inspector_zoom(),
        );
        if changed {
            self.set_inspector_zoom_scroll(0);
            self.dirty |= DirtyFlags::WORKSPACE;
        }
        // Always attempt hydration even at boundaries / 1-tool blocks so a user pressing
        // ←/→ after a failed RPC rollback can retry reloading the focused tool.
        self.maybe_hydrate_selected_tool(sink);
        changed
    }

    pub(in crate::tui) fn toggle_inspector_follow(&mut self, sink: &mut dyn EffectSink) -> bool {
        let changed = self.tool_blocks.toggle_follow();
        if changed {
            self.set_inspector_zoom_scroll(0);
            self.zoom_tree_follow_selection = true;
            self.dirty |= DirtyFlags::WORKSPACE;
            self.maybe_hydrate_selected_tool(sink);
        }
        changed
    }

    pub(in crate::tui) fn scroll_focused_inspector(&mut self, up: bool, lines: usize) {
        let Some(block_id) = self.tool_blocks.focused_id() else {
            return;
        };
        let (total, body_rows) =
            if let Some(pane) = self.frame.inspector.filter(|p| p.block_id == block_id) {
                (pane.total_lines, pane.body_rows)
            } else if let Some(meta) = self
                .frame
                .blocks
                .iter()
                .find_map(|p| (p.block_id == block_id).then_some(p.inspector).flatten())
            {
                (meta.total_lines, meta.body_rows)
            } else {
                let width = self.frame.size.0.max(80);
                let split =
                    preset::inline_split_rects(Rect::new(0, 0, width, 24), &self.layout.inspector);
                let right_w = split.map_or(usize::from(width), |(_, _, r)| usize::from(r.w));
                let detail = self.tool_blocks.detail_lines(
                    block_id,
                    right_w.saturating_sub(1).max(1),
                    &self.highlights,
                );
                let rows = self
                    .frame
                    .layout()
                    .map_or(10, |l| usize::from(l.workspace.h).saturating_sub(2).max(1));
                (detail.len(), rows)
            };
        let max_scroll = total.saturating_sub(body_rows.max(1));
        self.tool_blocks
            .scroll_block(block_id, up, lines, max_scroll);
        self.dirty |= DirtyFlags::WORKSPACE;
    }

    pub(in crate::tui) fn scroll_zoom_overlay(
        &mut self,
        up: bool,
        lines: usize,
        to_edge: Option<bool>,
    ) {
        let Some(block_id) = self.tool_blocks.focused_id() else {
            return;
        };
        let (total, body_rows) = if let Some(pane) = self.frame.inspector {
            (pane.total_lines, pane.body_rows)
        } else {
            let width = self.frame.size.0.max(80);
            let detail = self.tool_blocks.detail_lines_with_zoom(
                block_id,
                usize::from(width).saturating_sub(2).max(1),
                &self.highlights,
                true,
            );
            let rows = self
                .frame
                .layout()
                .map_or(16, |l| usize::from(l.workspace.h).saturating_sub(2).max(1));
            (detail.len(), rows)
        };
        let max_scroll = total.saturating_sub(body_rows.max(1));
        let current = self.inspector_zoom_scroll();
        let next = match to_edge {
            Some(true) => max_scroll,
            Some(false) => 0,
            None => {
                let current = current.min(max_scroll);
                if up {
                    current.saturating_add(lines).min(max_scroll)
                } else {
                    current.saturating_sub(lines)
                }
            }
        };
        self.set_inspector_zoom_scroll(next);
        self.dirty |= DirtyFlags::WORKSPACE;
    }
}
