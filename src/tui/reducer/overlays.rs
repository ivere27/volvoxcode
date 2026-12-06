use super::State;
use crate::tui::{
    layout::{HorizontalSplit, InspectorMode},
    ui::overlay::Overlay,
};

impl State {
    pub(in crate::tui) fn toggle_inspector_mode(&mut self) {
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
    }

    pub(in crate::tui) fn toggle_inspector_zoom(&mut self) {
        if self.is_inspector_zoom() {
            self.overlay = None;
        } else if self.tool_blocks.focused_block().is_some() {
            self.overlay = Some(Overlay::InspectorZoom { scroll: 0 });
            self.clear_selection();
        } else if self.is_shortcuts_open() {
            self.overlay = None;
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
    }

    pub(in crate::tui) fn close_shortcuts(&mut self) {
        if self.is_shortcuts_open() {
            self.overlay = None;
        }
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
            .layout
            .map(|l| usize::from(l.width))
            .unwrap_or_else(|| usize::from(self.frame.size.0.max(80)));
        let avail_rows = self
            .frame
            .layout
            .map(|l| usize::from(l.transcript.len))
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
        }
    }

    pub(in crate::tui) fn select_prev_next_tool(&mut self, next: bool) -> bool {
        let changed = self.tool_blocks.select_prev_next(next);
        if changed {
            self.set_inspector_zoom_scroll(0);
        }
        changed
    }

    pub(in crate::tui) fn toggle_inspector_follow(&mut self) -> bool {
        let changed = self.tool_blocks.toggle_follow();
        if changed {
            self.set_inspector_zoom_scroll(0);
        }
        changed
    }

    pub(in crate::tui) fn scroll_focused_inspector(&mut self, up: bool, lines: usize) {
        let Some(block_id) = self.tool_blocks.focused_id() else {
            return;
        };
        let (total, body_rows) = if let Some(pane) = self
            .frame
            .inspector
            .as_ref()
            .filter(|p| p.block_id == block_id)
        {
            (pane.detail_lines.len(), pane.body_rows)
        } else if let Some(pb) = self
            .frame
            .blocks
            .iter()
            .find(|p| p.block_id == block_id && p.inspector_detail_lines.is_some())
        {
            (
                pb.inspector_detail_lines.as_ref().map_or(0, |d| d.len()),
                pb.inspector_body_rows,
            )
        } else {
            let width = self.frame.size.0.max(80);
            let split = HorizontalSplit::compute(width, &self.layout.inspector);
            let right_w = split.map_or(usize::from(width), |s| usize::from(s.right.len));
            let detail = self.tool_blocks.detail_lines(
                block_id,
                right_w.saturating_sub(1).max(1),
                &self.highlights,
            );
            let rows = self.frame.layout.map_or(10, |l| {
                usize::from(l.transcript.len).saturating_sub(2).max(1)
            });
            (detail.len(), rows)
        };
        let max_scroll = total.saturating_sub(body_rows.max(1));
        self.tool_blocks
            .scroll_block(block_id, up, lines, max_scroll);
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
        let (total, body_rows) = if let Some(pane) = self.frame.inspector.as_ref() {
            (pane.detail_lines.len(), pane.body_rows)
        } else {
            let width = self.frame.size.0.max(80);
            let detail = self.tool_blocks.detail_lines(
                block_id,
                usize::from(width).saturating_sub(2).max(1),
                &self.highlights,
            );
            let rows = self.frame.layout.map_or(16, |l| {
                usize::from(l.transcript.len).saturating_sub(2).max(1)
            });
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
    }
}
