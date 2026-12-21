//! Frame renderer orchestrator: double-buffered `Grid` + shared `GraphemePool`,
//! Z-order Layer Damage Propagation (Layer 0 -> 1 -> 2), per-pane `PaintKey(u64)`
//! skipping, unified workspace pane dispatch, and cursor priority resolution
//! (`Overlay > FocusTarget::Pane > Composer`).
mod chrome;
mod inspector;
mod overlay;
mod transcript;

#[cfg(test)]
pub(in crate::tui) use chrome::{clip_path_left, safe_row_width, SPINNER_FRAMES};

use crate::{
    domain::{Result, ServiceError},
    tui::{
        canvas::{
            flush_diff_dirty, Canvas, Cell, GraphemePool, Grid, PackedColor, StyleBits, TermState,
        },
        dirty::DirtyFlags,
        hit_map::{
            HitAction, HitMap, HitOwner, WheelTarget, LAYER_BASE, LAYER_OVERLAY, LAYER_POPUP,
        },
        layout::{self, Axis, PaneId, Rect, SolvedLayout},
        markdown,
        reducer::{
            EffectSink, FocusTarget, InspectorSelectionKind, ScrollBottomBadge, SelectionTarget,
            State,
        },
        ui::overlay::Overlay,
        usage,
    },
};
use crossterm::event;
use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    io::Write,
    time::Instant,
};

/// Fast deterministic 64-bit FNV-1a hasher (zero external dependencies).
#[derive(Clone, Copy, Debug)]
pub(super) struct FnvHasher(u64);

impl FnvHasher {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001B3;

    #[inline]
    pub(super) const fn new() -> Self {
        Self(Self::OFFSET_BASIS)
    }
}

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(Self::PRIME);
        }
        self.0 = h;
    }
}

/// Scalar O(1) fingerprints of each band's inputs from the previous rendered frame.
/// Ensures direct `State` field mutations (e.g. in unit tests) are always detected
/// while preserving zero-overhead Composer hot-path isolation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct RenderFingerprint {
    size: (u16, u16),
    theme: u64,
    layout: u64,
    top_bar: u64,
    hint: u64,
    composer: u64,
    completion: u64,
    subagents: u64,
    footer: u64,
    workspace: u64,
    popup: u64,
    overlay: u64,
}

/// Persistent double-buffered renderer owned by `FrameState`.
#[derive(Default)]
pub(in crate::tui) struct FrameRenderer {
    prev: Grid,
    curr: Grid,
    pool: GraphemePool,
    term_state: TermState,
    last_layout: Option<SolvedLayout>,
    hit_map: HitMap,
    pane_paint_keys: HashMap<PaneId, u64>,
    pane_cursors: HashMap<PaneId, Option<(u16, u16)>>,
    composer_cursor: Option<(u16, u16)>,
    overlay_cursor: Option<(u16, u16)>,
    last_popup_rect: Option<Rect>,
    last_overlay_rect: Option<Rect>,
    last_editor_rows: u16,
    last_fingerprint: Option<RenderFingerprint>,
    damage_rows: Vec<bool>,
    diff_buf: Vec<u8>,
    #[cfg(test)]
    pub(in crate::tui) workspace_paint_count: u64,
    #[cfg(test)]
    pub(in crate::tui) last_cursor: Option<(u16, u16)>,
}

impl FrameRenderer {
    #[inline]
    pub(in crate::tui) fn layout(&self) -> Option<&SolvedLayout> {
        self.last_layout.as_ref()
    }

    #[inline]
    pub(in crate::tui) fn hit_map(&self) -> &HitMap {
        &self.hit_map
    }

    pub(in crate::tui) fn reset(&mut self) {
        self.last_layout = None;
        self.hit_map.clear();
        self.pane_paint_keys.clear();
        self.pane_cursors.clear();
        self.composer_cursor = None;
        self.overlay_cursor = None;
        self.last_popup_rect = None;
        self.last_overlay_rect = None;
        self.last_fingerprint = None;
        self.term_state.invalidate();
    }

    #[cfg(test)]
    pub(in crate::tui) fn last_popup_rect(&self) -> Option<Rect> {
        self.last_popup_rect
    }

    pub(in crate::tui) fn last_overlay_rect(&self) -> Option<Rect> {
        self.last_overlay_rect
    }

    pub(in crate::tui) fn rect_selection_snapshot(&self, rect: Rect) -> Vec<markdown::Line> {
        let mut lines = Vec::with_capacity(usize::from(rect.h));
        for row in rect.y..rect.bottom() {
            let text = self.curr.rect_row_text(row, rect.x, rect.w, &self.pool);
            lines.push(vec![markdown::Span {
                text,
                face: markdown::Face::TEXT,
            }]);
        }
        lines
    }

    #[cfg(test)]
    pub(in crate::tui) fn grid(&self) -> &Grid {
        &self.curr
    }

    #[cfg(test)]
    pub(in crate::tui) fn grid_row_text(&self, y: u16) -> String {
        self.curr.row_text(y, &self.pool)
    }

    #[cfg(test)]
    pub(in crate::tui) fn grid_text(&self) -> String {
        let mut out = String::new();
        for y in 0..self.curr.height {
            if y > 0 {
                out.push('\n');
            }
            out.push_str(self.curr.row_text(y, &self.pool).trim_end());
        }
        out
    }
}

#[inline]
fn mark_rows(damage_rows: &mut [bool], rect: Rect) {
    let start = usize::from(rect.y).min(damage_rows.len());
    let end = usize::from(rect.bottom()).min(damage_rows.len());
    for slot in &mut damage_rows[start..end] {
        *slot = true;
    }
}

#[inline]
fn rect_contains_rect(outer: Rect, inner: Rect) -> bool {
    !outer.is_empty()
        && inner.x >= outer.x
        && inner.y >= outer.y
        && inner.right() <= outer.right()
        && inner.bottom() <= outer.bottom()
}

fn hash_color(color: crossterm::style::Color, h: &mut FnvHasher) {
    PackedColor::from_color(color).0.hash(h);
}

impl State {
    fn compute_theme_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.theme.id.hash(&mut h);
        self.theme.name.hash(&mut h);
        hash_color(self.theme.background, &mut h);
        hash_color(self.theme.text, &mut h);
        hash_color(self.theme.accent, &mut h);
        hash_color(self.theme.muted, &mut h);
        hash_color(self.theme.subtle, &mut h);
        hash_color(self.theme.highlight, &mut h);
        hash_color(self.theme.danger, &mut h);
        hash_color(self.theme.selected_text, &mut h);
        hash_color(self.theme.selected_background, &mut h);
        hash_color(self.theme.code, &mut h);
        hash_color(self.theme.syntax.keyword, &mut h);
        h.finish()
    }

    fn compute_layout_key(&self, width: u16, height: u16, editor_rows: u16) -> u64 {
        let mut h = FnvHasher::new();
        width.hash(&mut h);
        height.hash(&mut h);
        self.layout.show_top_bar.hash(&mut h);
        self.layout.show_hint.hash(&mut h);
        self.layout.show_footer.hash(&mut h);
        self.layout.min_workspace_rows.hash(&mut h);
        self.layout.max_composer_rows.hash(&mut h);
        self.layout.max_completion_rows.hash(&mut h);
        self.layout.max_subagent_rows.hash(&mut h);
        (self.layout.inspector.mode as u8).hash(&mut h);
        self.layout.inspector.width_pct.hash(&mut h);
        self.layout.inspector.min_split_width.hash(&mut h);
        self.layout.zoomed_pane.hash(&mut h);
        self.layout.layout_rev.hash(&mut h);
        self.layout.custom_workspace.is_some().hash(&mut h);
        self.tool_blocks.has_any_tools().hash(&mut h);
        editor_rows.hash(&mut h);
        self.mention_panel_rows().hash(&mut h);
        self.turn.subagents.len().hash(&mut h);
        h.finish()
    }

    fn compute_top_bar_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.session.options.workspace.hash(&mut h);
        self.session.options.no_shell.hash(&mut h);
        h.finish()
    }

    fn compute_hint_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.frame.selection_rev.hash(&mut h);
        self.frame.selection_target().hash(&mut h);
        self.frame.clipboard_notice.hash(&mut h);
        self.layout.zoomed_pane.hash(&mut h);
        (self.frame.effective_scroll > 0).hash(&mut h);
        let badge = self.scroll_bottom_badge();
        (badge as u8).hash(&mut h);
        if self.frame.effective_scroll > 0 && matches!(badge, ScrollBottomBadge::Streaming) {
            self.spinner_tick().hash(&mut h);
        }
        self.blocking_overlay().hash(&mut h);
        self.allows_tool_approval().hash(&mut h);
        self.turn.tool_approvals.len().hash(&mut h);
        if let Some(front) = self.turn.tool_approvals.front() {
            front.id.hash(&mut h);
            front.step.hash(&mut h);
            front.call_count.hash(&mut h);
            front.source.hash(&mut h);
            front
                .always_allow
                .as_ref()
                .map(|h| (h.kind, &h.label, &h.targets))
                .hash(&mut h);
        }
        self.overlay
            .as_ref()
            .and_then(Overlay::hint_line)
            .hash(&mut h);
        self.turn.resume_notice.hash(&mut h);
        let in_history = self.composer.history_index < self.composer.history.len();
        in_history.hash(&mut h);
        if in_history {
            self.composer.history_index.hash(&mut h);
            self.composer.history.len().hash(&mut h);
        }
        self.composer.files.len().hash(&mut h);
        if let Some(last) = self.composer.files.last() {
            last.hash(&mut h);
        }
        if let Some(cycle) = &self.composer.completion_cycle {
            let active = self.composer.editor.text == cycle.expected_text
                && self.composer.editor.cursor == cycle.expected_cursor;
            active.hash(&mut h);
            if active {
                cycle.index.hash(&mut h);
                cycle.values.len().hash(&mut h);
            }
        }
        if let Some(comp) = &self.composer.completion {
            comp.values.len().hash(&mut h);
            if let Some(first) = comp.values.first() {
                first.hash(&mut h);
            }
        }
        let busy = self.busy();
        busy.hash(&mut h);
        if busy {
            self.spinner_tick().hash(&mut h);
            self.turn.active.is_some().hash(&mut h);
            self.turn.pending.is_some().hash(&mut h);
            self.turn.stream.is_empty().hash(&mut h);
            self.turn.thinking_preview.hash(&mut h);
            self.activity.hint_label().hash(&mut h);
            self.active_refresh.is_some().hash(&mut h);
            self.active_usage_seq.is_some().hash(&mut h);
            if self.turn.active.is_some() && self.turn.stream.is_empty() {
                self.tool_blocks.latest_active_thought_hint().hash(&mut h);
            }
        }
        h.finish()
    }

    fn compute_composer_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.composer.editor.rev.hash(&mut h);
        self.composer.editor.cursor.hash(&mut h);
        self.composer.editor.text.len().hash(&mut h);
        self.composer.editor.text.as_bytes().first().hash(&mut h);
        self.composer.editor.text.as_bytes().last().hash(&mut h);
        if self.frame.is_selecting(SelectionTarget::Composer) {
            self.frame.selection_rev.hash(&mut h);
            true.hash(&mut h);
        }
        h.finish()
    }

    fn compute_completion_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        if let Some(m) = &self.composer.mention {
            1u8.hash(&mut h);
            m.request_id.hash(&mut h);
            m.loading.hash(&mut h);
            m.selected.hash(&mut h);
            m.scroll.hash(&mut h);
            m.matches.len().hash(&mut h);
            m.total.hash(&mut h);
            m.query.hash(&mut h);
            if m.loading {
                ((m.started_at.elapsed().as_millis() / 120 % 10) as u64).hash(&mut h);
            }
        } else if let Some(q) = &self.composer.hash.popup {
            2u8.hash(&mut h);
            q.start.hash(&mut h);
            q.end.hash(&mut h);
            q.query.hash(&mut h);
            self.composer.hash.selected.hash(&mut h);
            self.composer.hash.pending_delete.hash(&mut h);
            if let Some(cat) = &self.composer.hash.catalog {
                cat.generation.hash(&mut h);
            }
            self.composer.hash.recent.hash(&mut h);
        } else {
            0u8.hash(&mut h);
        }
        h.finish()
    }

    fn compute_subagents_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.turn.subagents.len().hash(&mut h);
        for sub in &self.turn.subagents {
            sub.id.hash(&mut h);
            sub.label.hash(&mut h);
            sub.phase.hash(&mut h);
            sub.detail.hash(&mut h);
            ((sub.started.elapsed().as_millis() / 100) as u64).hash(&mut h);
        }
        if self.frame.is_selecting(SelectionTarget::Subagents) {
            self.frame.selection_rev.hash(&mut h);
            true.hash(&mut h);
        }
        h.finish()
    }

    fn compute_footer_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.daemon.status_disconnected.hash(&mut h);
        self.daemon_label().hash(&mut h);
        self.daemon_remote_addr().hash(&mut h);
        self.model_label().hash(&mut h);
        self.thinking_label().hash(&mut h);
        self.session.options.agent.hash(&mut h);
        self.session.options.yolo.hash(&mut h);
        self.session.options.temporary.hash(&mut h);
        self.session.options.workspace.hash(&mut h);
        self.session.options.account.hash(&mut h);
        self.session.options.policy.summary().hash(&mut h);
        self.debug.level.hash(&mut h);
        self.turn.in_chars.hash(&mut h);
        self.turn.out_chars.hash(&mut h);
        self.turn.in_tokens.hash(&mut h);
        self.turn.out_tokens.hash(&mut h);
        self.has_provider().hash(&mut h);
        self.provider_id().hash(&mut h);
        if let Some(acct) = self.account() {
            acct.id.hash(&mut h);
            acct.state.hash(&mut h);
            acct.label.hash(&mut h);
        }
        self.accounts().len().hash(&mut h);
        self.show_footer_shortcut_hint().hash(&mut h);
        let busy = self.busy();
        busy.hash(&mut h);
        if busy {
            self.turn.started.elapsed().as_secs().hash(&mut h);
        }
        if let Some(status) = &self.daemon.status {
            if let Some(u) = &status.usage {
                u.queued.hash(&mut h);
                u.input_tokens.hash(&mut h);
                u.output_tokens.hash(&mut h);
            }
            if let Some(c) = &status.chat_cleanup {
                c.pending.hash(&mut h);
                c.running.hash(&mut h);
                c.failed.hash(&mut h);
            }
        }
        if let Some(wu) = &self.daemon.web_usage {
            wu.account_id.hash(&mut h);
            wu.server_id.hash(&mut h);
            self.daemon.web_usage_stale.hash(&mut h);
            usage::footer(wu).hash(&mut h);
        }
        if let Some(au) = &self.daemon.api_usage {
            au.account_id.hash(&mut h);
            self.daemon.api_usage_stale.hash(&mut h);
            usage::api_footer(au).hash(&mut h);
        }
        (self.active_usage_seq.is_some() && !self.active_usage_full).hash(&mut h);
        self.alerts.unread_badge_count().hash(&mut h);
        self.alerts.highest_unread_level().hash(&mut h);
        if let Some(wh) = &self.daemon.web_history_status {
            wh.state.hash(&mut h);
            wh.deleted.hash(&mut h);
        }
        self.daemon.peer_alerts.len().hash(&mut h);
        for alert in &self.daemon.peer_alerts {
            alert.workspace.hash(&mut h);
            (alert.kind as u8).hash(&mut h);
        }
        if self.frame.is_selecting(SelectionTarget::Footer) {
            self.frame.selection_rev.hash(&mut h);
            true.hash(&mut h);
        }
        h.finish()
    }

    fn compute_workspace_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        self.transcript.revision().hash(&mut h);
        self.tool_blocks.layout_rev().hash(&mut h);
        self.tool_blocks.content_rev().hash(&mut h);
        self.tool_blocks.focused_id().hash(&mut h);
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
            front.always_allow.is_some().hash(&mut h);
        }
        self.layout.zoomed_pane.hash(&mut h);
        self.inspector_zoom_scroll.hash(&mut h);
        (self.layout.inspector.mode as u8).hash(&mut h);
        self.layout.inspector.width_pct.hash(&mut h);
        (self.layout.inspector.after_turn as u8).hash(&mut h);
        self.layout.inspector.follow.hash(&mut h);
        self.layout.inspector.min_split_width.hash(&mut h);
        (self.thoughts_config.display as u8).hash(&mut h);
        self.focus.hash(&mut h);
        if let Some(active) = self.frame.active_selection.as_ref().filter(|a| {
            matches!(
                a.target,
                SelectionTarget::Transcript | SelectionTarget::Inspector(_)
            )
        }) {
            self.frame.selection_rev.hash(&mut h);
            active.target.hash(&mut h);
            active.selection.lines.len().hash(&mut h);
            active.scroll_offset.hash(&mut h);
        }
        if self.tool_blocks.has_running_tools() {
            self.spinner_tick().hash(&mut h);
        }
        h.finish()
    }

    fn compute_overlay_key(&self) -> u64 {
        let mut h = FnvHasher::new();
        match self.overlay.as_ref() {
            None => 0u8.hash(&mut h),
            Some(Overlay::Picker(m)) => {
                1u8.hash(&mut h);
                m.title.hash(&mut h);
                m.selected.hash(&mut h);
                m.items.len().hash(&mut h);
            }
            Some(Overlay::Models(m)) => {
                2u8.hash(&mut h);
                m.selected.hash(&mut h);
                m.items.len().hash(&mut h);
                if let Some(item) = m.items.get(m.selected) {
                    item.choice.selected.hash(&mut h);
                    item.choice.is_current.hash(&mut h);
                }
            }
            Some(Overlay::Theme(t)) => {
                3u8.hash(&mut h);
                t.selected.hash(&mut h);
                t.themes.len().hash(&mut h);
            }
            Some(Overlay::Inspector(m)) => {
                4u8.hash(&mut h);
                m.selected.hash(&mut h);
                (m.config.mode as u8).hash(&mut h);
                m.config.width_pct.hash(&mut h);
                (m.config.after_turn as u8).hash(&mut h);
                m.config.follow.hash(&mut h);
            }
            Some(Overlay::Permissions(p)) => {
                5u8.hash(&mut h);
                p.selected.hash(&mut h);
                p.policy.summary().hash(&mut h);
            }
            Some(Overlay::SubagentConfig(s)) => {
                16u8.hash(&mut h);
                s.selected.hash(&mut h);
                s.loading_models.hash(&mut h);
                s.config.fallback_to_parent.hash(&mut h);
                s.config.defaults.idle_timeout_secs.hash(&mut h);
                s.config.defaults.grace_timeout_secs.hash(&mut h);
                s.config.defaults.stuck_repeat_limit.hash(&mut h);
                s.config.defaults.stuck_error_limit.hash(&mut h);
                s.config.defaults.retention_secs.hash(&mut h);
                for mode in crate::tools::SubagentMode::ALL {
                    mode.hash(&mut h);
                    let entry = s.config.mode_config(mode);
                    entry.is_some().hash(&mut h);
                    if let Some(e) = entry {
                        e.account_id.hash(&mut h);
                        e.model.hash(&mut h);
                        e.thinking.hash(&mut h);
                        e.max_steps.hash(&mut h);
                        e.idle_timeout_secs.hash(&mut h);
                        e.grace_timeout_secs.hash(&mut h);
                        e.stuck_repeat_limit.hash(&mut h);
                        e.stuck_error_limit.hash(&mut h);
                    }
                }
                match &s.step {
                    crate::tui::features::subagent::SubagentStep::Master => 0u8.hash(&mut h),
                    crate::tui::features::subagent::SubagentStep::PickAccount {
                        mode,
                        selected,
                    } => {
                        1u8.hash(&mut h);
                        mode.as_str().hash(&mut h);
                        selected.hash(&mut h);
                    }
                    crate::tui::features::subagent::SubagentStep::PickModel {
                        mode,
                        account_id,
                        picker,
                    } => {
                        2u8.hash(&mut h);
                        mode.as_str().hash(&mut h);
                        account_id.hash(&mut h);
                        picker.selected.hash(&mut h);
                        if let Some(item) = picker.items.get(picker.selected) {
                            item.choice.selected.hash(&mut h);
                        }
                    }
                    crate::tui::features::subagent::SubagentStep::EditLimits {
                        target,
                        selected,
                        editing,
                    } => {
                        3u8.hash(&mut h);
                        match target {
                            crate::tui::features::subagent::LimitsTarget::Mode(m) => {
                                m.as_str().hash(&mut h);
                            }
                            crate::tui::features::subagent::LimitsTarget::Defaults => {
                                "defaults".hash(&mut h);
                            }
                        }
                        selected.hash(&mut h);
                        editing.hash(&mut h);
                    }
                }
            }
            Some(Overlay::Providers(p)) => {
                6u8.hash(&mut h);
                p.selected.hash(&mut h);
                p.entries.len().hash(&mut h);
            }
            Some(Overlay::Accounts(a)) => {
                7u8.hash(&mut h);
                a.selected.hash(&mut h);
                a.entries.len().hash(&mut h);
                a.confirm_delete.hash(&mut h);
            }
            Some(Overlay::Resume(r)) => {
                8u8.hash(&mut h);
                r.selected.hash(&mut h);
                r.entries.len().hash(&mut h);
                r.confirm_delete.hash(&mut h);
            }
            Some(Overlay::AccountAdd(p)) => {
                9u8.hash(&mut h);
                p.field.hash(&mut h);
                p.id.as_str().hash(&mut h);
                p.id.cursor_width().hash(&mut h);
                p.label.as_str().hash(&mut h);
                p.label.cursor_width().hash(&mut h);
            }
            Some(Overlay::AccountRename(p)) => {
                10u8.hash(&mut h);
                p.account_id.hash(&mut h);
                p.label.as_str().hash(&mut h);
                p.label.cursor_width().hash(&mut h);
            }
            Some(Overlay::HistoryClear(hc)) => {
                11u8.hash(&mut h);
                hc.confirmation.account.hash(&mut h);
                hc.confirmation.typed.hash(&mut h);
            }
            Some(Overlay::SnippetEditor(e)) => {
                16u8.hash(&mut h);
                e.is_new.hash(&mut h);
                e.name.hash(&mut h);
                e.tags.hash(&mut h);
                (e.scope as u8).hash(&mut h);
                e.cursor_char.hash(&mut h);
                e.body.hash(&mut h);
                e.body_cursor_line.hash(&mut h);
                e.body_cursor_col.hash(&mut h);
                e.body_scroll.hash(&mut h);
                (e.focused as u8).hash(&mut h);
                e.error.hash(&mut h);
            }
            Some(Overlay::ProviderForm(f)) => {
                12u8.hash(&mut h);
                (f.focused as u8).hash(&mut h);
                f.profile_idx.hash(&mut h);
                (f.auth_mode as u8).hash(&mut h);
                f.customize_open.hash(&mut h);
                f.reveal_secret.hash(&mut h);
                f.cursor_char.hash(&mut h);
                f.saving.hash(&mut h);
                f.validation_error.hash(&mut h);
                f.auto_v1_notice.hash(&mut h);
                f.discovered_models.len().hash(&mut h);
                f.base_url.hash(&mut h);
                f.id.hash(&mut h);
                f.api_key.hash(&mut h);
                f.env_var.hash(&mut h);
                f.model.hash(&mut h);
                f.account_identity.hash(&mut h);
                f.display_name.hash(&mut h);
                f.header.hash(&mut h);
                f.context_window.hash(&mut h);
                f.max_tokens.hash(&mut h);
                f.extra_body.hash(&mut h);
                std::mem::discriminant(&f.probe).hash(&mut h);
            }
            Some(Overlay::Thoughts(v)) => {
                13u8.hash(&mut h);
                (v.mode as u8).hash(&mut h);
                v.selected.hash(&mut h);
                v.detail_scroll.hash(&mut h);
                v.stats_scroll.hash(&mut h);
                v.stats_selected_outlier.hash(&mut h);
                v.narrow_show_detail.hash(&mut h);
                v.show_raw_redacted.hash(&mut h);
                v.items.len().hash(&mut h);
                v.detail
                    .as_ref()
                    .map(|d| d.summary.id.as_str())
                    .hash(&mut h);
                v.stats.is_some().hash(&mut h);
                v.search_input.hash(&mut h);
            }
            Some(Overlay::Shortcuts { scroll }) => {
                14u8.hash(&mut h);
                scroll.hash(&mut h);
                ((self.turn.started.elapsed().as_millis() / 120) as u64).hash(&mut h);
                self.daemon.status_disconnected.hash(&mut h);
                self.daemon_label().hash(&mut h);
                if let Some(target @ SelectionTarget::Overlay(_)) = self.frame.selection_target() {
                    self.frame.selection_rev.hash(&mut h);
                    target.hash(&mut h);
                }
            }
            Some(Overlay::Alerts(panel)) => {
                15u8.hash(&mut h);
                panel.selected.hash(&mut h);
                panel.detail_scroll.hash(&mut h);
                self.alerts.rev().hash(&mut h);
                if let Some(target @ SelectionTarget::Overlay(_)) = self.frame.selection_target() {
                    self.frame.selection_rev.hash(&mut h);
                    target.hash(&mut h);
                }
            }
        }
        h.finish()
    }

    fn compute_popup_key(&self, now: Instant) -> u64 {
        let mut h = FnvHasher::new();
        self.has_overlay().hash(&mut h);
        self.alerts.rev().hash(&mut h);
        let active = self.alerts.active_toasts(now);
        active.len().hash(&mut h);
        for entry in active {
            entry.id.hash(&mut h);
        }
        h.finish()
    }

    // -----------------------------------------------------------------------
    // Unified Workspace Pane Interface (5 entry points: paint_key, paint,
    // handle_key, handle_wheel, selection_snapshot)
    // -----------------------------------------------------------------------

    fn workspace_pane_paint_key(&self, pane: PaneId, rect: Rect, side_split: bool) -> u64 {
        match pane {
            PaneId::Transcript => self.transcript_paint_key(rect, side_split),
            PaneId::Inspector => self.inspector_paint_key(rect),
            PaneId::Drawer | PaneId::SideTab(_) => {
                let mut h = FnvHasher::new();
                pane.hash(&mut h);
                rect.x.hash(&mut h);
                rect.y.hash(&mut h);
                rect.w.hash(&mut h);
                rect.h.hash(&mut h);
                (self.focus == FocusTarget::Pane(pane)).hash(&mut h);
                (self.layout.zoomed_pane == Some(pane)).hash(&mut h);
                h.finish()
            }
            _ => 0,
        }
    }

    fn paint_workspace_pane(
        &mut self,
        pane: PaneId,
        rect: Rect,
        screen: Rect,
        side_split: bool,
        canvas: &mut Canvas<'_>,
        hit_map: &mut HitMap,
    ) -> Option<(u16, u16)> {
        match pane {
            PaneId::Transcript => {
                self.paint_transcript_pane(canvas, rect, screen, side_split, hit_map)
            }
            PaneId::Inspector => self.paint_inspector_pane(canvas, rect, screen, hit_map),
            PaneId::Drawer | PaneId::SideTab(_) => {
                hit_map.begin_owner(HitOwner::Pane(pane), LAYER_BASE);
                hit_map.push_click(rect, HitAction::FocusPane(pane));
                hit_map.push_wheel(rect, WheelTarget::Pane(pane));
                hit_map.end_owner();
                canvas.clear(self.theme.text.into(), self.theme.background.into());
                let zoomed_tag = if self.layout.zoomed_pane == Some(pane) {
                    " [Zoom]"
                } else {
                    ""
                };
                let title = format!(" {}{zoomed_tag}", pane.tab_label());
                canvas.draw_str(
                    0,
                    0,
                    &title,
                    self.theme.accent.into(),
                    self.theme.background.into(),
                    StyleBits::BOLD,
                );
                None
            }
            _ => None,
        }
    }

    /// Route keyboard input to a focused workspace pane (`FocusTarget::Pane(pane)`).
    /// Returns `true` if the pane consumed the key.
    pub(in crate::tui) fn handle_workspace_pane_key(
        &mut self,
        pane: PaneId,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) -> bool {
        let ctrl = key.modifiers.contains(event::KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(event::KeyModifiers::ALT);
        match pane {
            PaneId::Inspector if self.is_inspector_zoom() => {
                self.handle_inspector_zoom_key(key, ctrl, alt, sink);
                true
            }
            PaneId::Drawer | PaneId::SideTab(_) => match key.code {
                event::KeyCode::Esc => {
                    if self.layout.zoomed_pane == Some(pane) {
                        self.exit_zoom();
                    }
                    self.focus = FocusTarget::Composer;
                    self.dirty |= DirtyFlags::WORKSPACE;
                    true
                }
                event::KeyCode::Char('o' | 'O') if ctrl && !alt => {
                    self.toggle_inspector_zoom(sink);
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    /// Route mouse wheel scrolling to a workspace pane (`WheelTarget::Pane(pane)`).
    pub(in crate::tui) fn handle_workspace_pane_wheel(
        &mut self,
        pane: PaneId,
        up: bool,
        width: usize,
        height: usize,
    ) {
        match pane {
            PaneId::Transcript => self.scroll_transcript(up, 3, width, height),
            PaneId::Inspector => {
                if self.is_inspector_zoom() {
                    self.scroll_zoom_overlay(up, 3, None);
                } else if let Some(meta) = self.frame.inspector {
                    self.scroll_inspector_target(
                        InspectorSelectionKind::Side(meta.block_id),
                        up,
                        3,
                    );
                }
            }
            PaneId::Drawer | PaneId::SideTab(_) => {}
            _ => {}
        }
    }

    /// Solve the current screen geometry using `layout::solve`.
    pub(in crate::tui) fn solve_layout_with_editor(
        &self,
        width: u16,
        height: u16,
    ) -> Option<(SolvedLayout, Vec<markdown::Line>, (usize, usize))> {
        let (rows, cursor) = self
            .composer
            .editor
            .styled_layout(layout::editor_width(usize::from(width)));
        let dock = self.layout.dock_spec(
            rows.len().min(usize::from(u16::MAX)) as u16,
            self.mention_panel_rows().min(usize::from(u16::MAX)) as u16,
            self.turn.subagents.len().min(usize::from(u16::MAX)) as u16,
        );
        let tree = self.layout.workspace_tree(self.tool_blocks.has_any_tools());
        let solved = layout::solve(width, height, dock, &tree, self.layout.zoomed_pane)?;
        Some((solved, rows, cursor))
    }

    /// Render the current frame through the 3-layer Z-order pipeline:
    /// 1. Reconcile explicit `DirtyFlags` + O(1) fingerprints.
    /// 2. Solve `SolvedLayout` only when `LAYOUT` is dirty.
    /// 3. Paint Layer 0 (Workspace via per-pane `PaintKey`, Dividers/TabBars, Chrome).
    /// 4. Propagate damage upward to Layer 1/2 (`Overlay`) and restore uncovered lower layers.
    /// 5. Unidirectional `curr -> prev` cell diff flush (`flush_diff_dirty`) into `out`.
    pub(in crate::tui) fn render_frame(
        &mut self,
        out: &mut impl Write,
        width: u16,
        height: u16,
    ) -> Result<()> {
        if width < 12 || height < 6 {
            self.clear_painted_regions();
            self.clear_selection();
            self.dirty = DirtyFlags::ALL;
            return Ok(());
        }

        let now = Instant::now();
        if self.alerts.expire_toasts(now) {
            self.dirty |= DirtyFlags::POPUP;
        }
        let prev_fp = self.frame.renderer.last_fingerprint;
        let theme_key = self.compute_theme_key();
        let composer_key = self.compute_composer_key();
        let composer_or_size_changed = prev_fp.is_none_or(|fp| {
            fp.size != (width, height) || fp.theme != theme_key || fp.composer != composer_key
        }) || self
            .dirty
            .intersects(DirtyFlags::COMPOSER | DirtyFlags::LAYOUT | DirtyFlags::FULL_CLEAR);

        let cached_editor = if composer_or_size_changed {
            Some(
                self.composer
                    .editor
                    .styled_layout(layout::editor_width(usize::from(width))),
            )
        } else {
            None
        };
        let editor_rows_u16 = cached_editor
            .as_ref()
            .map_or(self.frame.renderer.last_editor_rows.max(1), |(rows, _)| {
                rows.len().min(usize::from(u16::MAX)).max(1) as u16
            });

        let curr_fp = RenderFingerprint {
            size: (width, height),
            theme: theme_key,
            layout: self.compute_layout_key(width, height, editor_rows_u16),
            top_bar: self.compute_top_bar_key(),
            hint: self.compute_hint_key(),
            composer: composer_key,
            completion: self.compute_completion_key(),
            subagents: self.compute_subagents_key(),
            footer: self.compute_footer_key(),
            workspace: self.compute_workspace_key(),
            popup: self.compute_popup_key(now),
            overlay: self.compute_overlay_key(),
        };

        let mut dirty = self.dirty;
        match prev_fp {
            None => dirty |= DirtyFlags::ALL,
            Some(prev) => {
                if prev.size != curr_fp.size || prev.theme != curr_fp.theme {
                    dirty |= DirtyFlags::ALL;
                } else {
                    if prev.layout != curr_fp.layout {
                        dirty |= DirtyFlags::LAYOUT;
                    }
                    if prev.top_bar != curr_fp.top_bar {
                        dirty |= DirtyFlags::TOP_BAR;
                    }
                    if prev.hint != curr_fp.hint {
                        dirty |= DirtyFlags::HINT;
                    }
                    if prev.composer != curr_fp.composer {
                        dirty |= DirtyFlags::COMPOSER;
                    }
                    if prev.completion != curr_fp.completion {
                        dirty |= DirtyFlags::COMPLETION;
                    }
                    if prev.subagents != curr_fp.subagents {
                        dirty |= DirtyFlags::SUBAGENTS;
                    }
                    if prev.footer != curr_fp.footer {
                        dirty |= DirtyFlags::FOOTER;
                    }
                    if prev.workspace != curr_fp.workspace {
                        dirty |= DirtyFlags::WORKSPACE;
                    }
                    if prev.popup != curr_fp.popup {
                        dirty |= DirtyFlags::POPUP;
                    }
                    if prev.overlay != curr_fp.overlay {
                        dirty |= DirtyFlags::OVERLAY;
                    }
                }
            }
        }
        if self.frame.renderer.last_layout.is_none() {
            dirty |= DirtyFlags::ALL;
        }
        if dirty.is_empty() {
            return Ok(());
        }

        let theme_bg = PackedColor::from_color(self.theme.background);
        let theme_fg = PackedColor::from_color(self.theme.text);
        let full_clear = dirty.contains(DirtyFlags::FULL_CLEAR)
            || self.frame.renderer.curr.width != width
            || self.frame.renderer.curr.height != height;

        if self.frame.renderer.curr.width != width || self.frame.renderer.curr.height != height {
            self.frame
                .renderer
                .curr
                .resize(width, height, Cell::blank(theme_fg, theme_bg));
            self.frame.renderer.prev.resize(width, height, Cell::UNINIT);
            self.frame.renderer.pane_paint_keys.clear();
        } else if full_clear {
            self.frame
                .renderer
                .curr
                .fill(Cell::blank(theme_fg, theme_bg));
            self.frame.renderer.pane_paint_keys.clear();
        }
        self.frame
            .renderer
            .damage_rows
            .resize(usize::from(height), false);
        self.frame.renderer.damage_rows.fill(full_clear);

        // Step 1: Solve layout if LAYOUT dirty or uninitialized.
        let prev_layout = self.frame.renderer.last_layout.clone();
        let layout_changed = if dirty.contains(DirtyFlags::LAYOUT) || prev_layout.is_none() {
            let dock = self.layout.dock_spec(
                editor_rows_u16,
                self.mention_panel_rows().min(usize::from(u16::MAX)) as u16,
                self.turn.subagents.len().min(usize::from(u16::MAX)) as u16,
            );
            let tree = self.layout.workspace_tree(self.tool_blocks.has_any_tools());
            let Some(solved) = layout::solve(width, height, dock, &tree, self.layout.zoomed_pane)
            else {
                self.clear_painted_regions();
                self.clear_selection();
                return Ok(());
            };
            let changed = prev_layout.as_ref() != Some(&solved);
            if changed {
                for &(pane_id, rect) in &solved.panes {
                    let prev_rect = prev_layout.as_ref().and_then(|pl| pl.pane(pane_id));
                    if prev_rect != Some(rect) {
                        dirty |= DirtyFlags::for_pane(pane_id);
                        if pane_id.is_workspace() {
                            self.frame.renderer.pane_paint_keys.remove(&pane_id);
                        }
                    }
                }
                if prev_layout.as_ref().map(|pl| &pl.dividers) != Some(&solved.dividers)
                    || prev_layout.as_ref().map(|pl| &pl.tab_bars) != Some(&solved.tab_bars)
                {
                    dirty |= DirtyFlags::WORKSPACE;
                }
                self.frame.renderer.hit_map.clear_dividers_and_tabs();
                self.frame
                    .renderer
                    .hit_map
                    .retain_panes(|id| solved.pane(id).is_some());
                self.frame
                    .renderer
                    .pane_paint_keys
                    .retain(|id, _| solved.pane(*id).is_some());
                self.frame
                    .renderer
                    .pane_cursors
                    .retain(|id, _| solved.pane(*id).is_some());
                if solved.pane(PaneId::Inspector).is_none() {
                    self.frame.inspector = None;
                }
                if solved.pane(PaneId::Transcript).is_none() {
                    self.frame.blocks.clear();
                    self.frame.all_transcript.clear();
                    dirty |= DirtyFlags::HINT;
                }
            }
            self.frame.renderer.last_layout = Some(solved);
            changed
        } else {
            false
        };

        let solved = self
            .frame
            .renderer
            .last_layout
            .clone()
            .expect("solved layout");

        // Step 2: Determine Layer 2 Overlay placement & handle close/shrink lower-layer restoration.
        let prev_overlay_rect = self.frame.renderer.last_overlay_rect;
        let curr_overlay_rect = self.resolve_overlay_rect(solved.screen, solved.workspace);
        let mut dividers_need_paint = full_clear || layout_changed;
        if let Some(prev_or) = prev_overlay_rect {
            let needs_restore = match curr_overlay_rect {
                None => true,
                Some(curr_or) => !rect_contains_rect(curr_or, prev_or),
            };
            if needs_restore {
                mark_rows(&mut self.frame.renderer.damage_rows, prev_or);
                for &(pane_id, rect) in &solved.panes {
                    if rect.intersects(prev_or) {
                        dirty |= DirtyFlags::for_pane(pane_id);
                        if pane_id.is_workspace() {
                            self.frame.renderer.pane_paint_keys.remove(&pane_id);
                        }
                    }
                }
                if solved.dividers.iter().any(|d| d.rect.intersects(prev_or))
                    || solved.tab_bars.iter().any(|t| t.rect.intersects(prev_or))
                {
                    dividers_need_paint = true;
                }
            }
        }
        if curr_overlay_rect.is_none() {
            self.frame.renderer.hit_map.clear_owner(HitOwner::Overlay);
            self.frame.renderer.overlay_cursor = None;
        }

        // Layer 1 Popup (floating corner toasts) placement & close/shrink restoration.
        let prev_popup_rect = self.frame.renderer.last_popup_rect;
        let curr_popup_rect = self.resolve_popup_rect(solved.screen, solved.workspace, now);
        if let Some(prev_pr) = prev_popup_rect {
            let needs_restore = match curr_popup_rect {
                None => true,
                Some(curr_pr) => !rect_contains_rect(curr_pr, prev_pr),
            };
            if needs_restore {
                mark_rows(&mut self.frame.renderer.damage_rows, prev_pr);
                for &(pane_id, rect) in &solved.panes {
                    if rect.intersects(prev_pr) {
                        dirty |= DirtyFlags::for_pane(pane_id);
                        if pane_id.is_workspace() {
                            self.frame.renderer.pane_paint_keys.remove(&pane_id);
                        }
                    }
                }
                if solved.dividers.iter().any(|d| d.rect.intersects(prev_pr))
                    || solved.tab_bars.iter().any(|t| t.rect.intersects(prev_pr))
                {
                    dividers_need_paint = true;
                }
            }
        }
        if curr_popup_rect.is_none() {
            self.frame.renderer.hit_map.clear_owner(HitOwner::Popup);
        }

        // Pull `curr`, `pool`, and `hit_map` out temporarily via `std::mem::take` so
        // `&mut self` methods (like `paint_transcript_pane` / `paint_composer`) can
        // borrow `self` cleanly alongside `Canvas` and `HitMap` with zero allocations.
        let mut curr = std::mem::take(&mut self.frame.renderer.curr);
        let mut pool = std::mem::take(&mut self.frame.renderer.pool);
        let mut hit_map = std::mem::take(&mut self.frame.renderer.hit_map);
        let mut damage_rows = std::mem::take(&mut self.frame.renderer.damage_rows);
        let mut layer0_damage: Vec<Rect> = Vec::with_capacity(8);

        // Step 3: Layer 0 — Workspace panes FIRST (so `Transcript` updates `effective_scroll`
        // and `has_unread_below` before `Hint` paints in the same frame!).
        let side_split = solved.pane(PaneId::Inspector).is_some() && solved.zoomed.is_none();
        if dirty.contains(DirtyFlags::WORKSPACE) || full_clear {
            let prev_eff_scroll = self.frame.effective_scroll;
            let prev_unread = self.scroll.has_unread_below;
            for &(pane_id, rect) in &solved.panes {
                if !pane_id.is_workspace() {
                    continue;
                }
                let key = self.workspace_pane_paint_key(pane_id, rect, side_split);
                if !full_clear && self.frame.renderer.pane_paint_keys.get(&pane_id) == Some(&key) {
                    continue;
                }
                let pane_cursor = {
                    let mut root = curr.canvas(&mut pool);
                    let mut sub = root.sub_abs(rect);
                    self.paint_workspace_pane(
                        pane_id,
                        rect,
                        solved.screen,
                        side_split,
                        &mut sub,
                        &mut hit_map,
                    )
                };
                self.frame.renderer.pane_paint_keys.insert(pane_id, key);
                self.frame
                    .renderer
                    .pane_cursors
                    .insert(pane_id, pane_cursor);
                #[cfg(test)]
                {
                    self.frame.renderer.workspace_paint_count += 1;
                }
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
            if (prev_eff_scroll > 0) != (self.frame.effective_scroll > 0)
                || prev_unread != self.scroll.has_unread_below
            {
                dirty |= DirtyFlags::HINT;
            }
        }

        // Layer 0 — Dividers & TabBars.
        if dividers_need_paint {
            hit_map.clear_dividers_and_tabs();
            for div in &solved.dividers {
                hit_map.begin_owner(HitOwner::Divider(div.id), LAYER_BASE);
                hit_map.push_divider(div.rect, div.axis, HitAction::ResizeSplitDivider(div.id));
                hit_map.end_owner();
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(div.rect);
                match div.axis {
                    Axis::Horizontal => sub.draw_vline(
                        0,
                        0,
                        div.rect.h,
                        '│',
                        self.theme.subtle.into(),
                        self.theme.background.into(),
                    ),
                    Axis::Vertical => sub.draw_hline(
                        0,
                        0,
                        div.rect.w,
                        '─',
                        self.theme.subtle.into(),
                        self.theme.background.into(),
                    ),
                }
                layer0_damage.push(div.rect);
                mark_rows(&mut damage_rows, div.rect);
            }
            for tb in &solved.tab_bars {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(tb.rect);
                self.paint_tab_bar(&mut sub, tb, &mut hit_map);
                layer0_damage.push(tb.rect);
                mark_rows(&mut damage_rows, tb.rect);
            }
        }

        // Layer 0 — Shell Chrome & BottomDock bands.
        let has_transcript = solved
            .pane(PaneId::Transcript)
            .is_some_and(|r| !r.is_empty());
        if let Some(rect) = solved.pane(PaneId::TopBar) {
            if dirty.contains(DirtyFlags::TOP_BAR) || full_clear {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(rect);
                self.paint_top_bar(&mut sub, rect, &mut hit_map);
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        }
        if let Some(rect) = solved.pane(PaneId::Hint) {
            if dirty.contains(DirtyFlags::HINT) || full_clear {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(rect);
                self.paint_hint(&mut sub, rect, solved.screen, has_transcript, &mut hit_map);
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        }
        if let Some(rect) = solved.pane(PaneId::Composer) {
            if dirty.contains(DirtyFlags::COMPOSER) || full_clear {
                let (styled_rows, editor_cursor) = cached_editor.unwrap_or_else(|| {
                    self.composer
                        .editor
                        .styled_layout(layout::editor_width(usize::from(width)))
                });
                let cursor_pos = {
                    let mut root = curr.canvas(&mut pool);
                    let mut sub = root.sub_abs(rect);
                    self.paint_composer(&mut sub, rect, &styled_rows, editor_cursor, &mut hit_map)
                };
                self.frame.renderer.composer_cursor = cursor_pos;
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        } else {
            self.frame.renderer.composer_cursor = None;
        }
        if let Some(rect) = solved.pane(PaneId::Completion) {
            if dirty.contains(DirtyFlags::COMPLETION) || full_clear {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(rect);
                self.paint_completion(&mut sub, rect, solved.screen, &mut hit_map);
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        }
        if let Some(rect) = solved.pane(PaneId::Subagents) {
            if dirty.contains(DirtyFlags::SUBAGENTS) || full_clear {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(rect);
                self.paint_subagents(&mut sub, rect, &mut hit_map);
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        }
        if let Some(rect) = solved.pane(PaneId::Footer) {
            if dirty.contains(DirtyFlags::FOOTER) || full_clear {
                let mut root = curr.canvas(&mut pool);
                let mut sub = root.sub_abs(rect);
                self.paint_footer(&mut sub, rect, solved.screen, &mut hit_map);
                layer0_damage.push(rect);
                mark_rows(&mut damage_rows, rect);
            }
        }

        // Step 4: Z-Order Layer Damage Propagation (Layer 0 -> Layer 1 Popup -> Layer 2 Overlay).
        let mut layer1_damage: Option<Rect> = None;
        if let Some(popup_rect) = curr_popup_rect {
            let lower_damaged_popup = layer0_damage.iter().any(|r| r.intersects(popup_rect));
            let need_popup_paint = full_clear
                || dirty.contains(DirtyFlags::POPUP)
                || lower_damaged_popup
                || prev_popup_rect != curr_popup_rect;
            if need_popup_paint {
                hit_map.begin_owner(HitOwner::Popup, LAYER_POPUP);
                {
                    let mut root = curr.canvas(&mut pool);
                    let mut sub = root.sub_abs(popup_rect);
                    self.paint_active_popup(now, &mut sub, popup_rect, &mut hit_map);
                }
                hit_map.end_owner();
                layer1_damage = Some(popup_rect);
                mark_rows(&mut damage_rows, popup_rect);
            }
        }
        if let Some(overlay_rect) = curr_overlay_rect {
            let lower_damaged_overlay = layer0_damage.iter().any(|r| r.intersects(overlay_rect))
                || layer1_damage.is_some_and(|r| r.intersects(overlay_rect));
            let need_overlay_paint = full_clear
                || dirty.contains(DirtyFlags::OVERLAY)
                || lower_damaged_overlay
                || prev_overlay_rect != curr_overlay_rect;
            if need_overlay_paint {
                hit_map.begin_owner(HitOwner::Overlay, LAYER_OVERLAY);
                hit_map.push_wheel(solved.screen, WheelTarget::Overlay);
                let overlay_cursor = {
                    let mut root = curr.canvas(&mut pool);
                    let mut sub = root.sub_abs(overlay_rect);
                    self.paint_active_overlay(&mut sub, overlay_rect, &mut hit_map)
                };
                hit_map.end_owner();
                self.frame.renderer.overlay_cursor = overlay_cursor;
                mark_rows(&mut damage_rows, overlay_rect);
            }
        }

        // Restore extracted fields onto `FrameRenderer`.
        self.frame.renderer.curr = curr;
        self.frame.renderer.pool = pool;
        self.frame.renderer.hit_map = hit_map;
        self.frame.renderer.damage_rows = damage_rows;
        self.frame.renderer.last_popup_rect = curr_popup_rect;
        self.frame.renderer.last_overlay_rect = curr_overlay_rect;
        self.frame.renderer.last_editor_rows = editor_rows_u16;
        self.frame.size = (width, height);

        // Step 5: Final cursor placement priority (`Overlay > FocusTarget::Pane > Composer`).
        let cursor_pos = self
            .frame
            .renderer
            .overlay_cursor
            .or_else(|| match self.focus {
                FocusTarget::Pane(id) => {
                    self.frame.renderer.pane_cursors.get(&id).copied().flatten()
                }
                FocusTarget::Composer => None,
            })
            .or(self.frame.renderer.composer_cursor);

        #[cfg(test)]
        {
            self.frame.renderer.last_cursor = cursor_pos;
        }

        // Step 6: Unidirectional diff & copy (`curr -> prev`) for damaged rows only.
        self.frame.renderer.diff_buf.clear();
        let r = &mut self.frame.renderer;
        flush_diff_dirty(
            &mut r.prev,
            &r.curr,
            &r.pool,
            &r.damage_rows,
            full_clear,
            theme_bg,
            cursor_pos,
            &mut r.term_state,
            &mut r.diff_buf,
        );
        if !r.diff_buf.is_empty() {
            out.write_all(&r.diff_buf).map_err(ServiceError::storage)?;
        }
        if full_clear || r.pool.should_gc() {
            r.pool.gc(&[&r.prev, &r.curr]);
        }

        // Recompute post-render `hint` & `workspace` keys in case `Transcript` adjusted
        // `effective_scroll` or `has_unread_below` during this frame.
        let mut final_fp = curr_fp;
        final_fp.hint = self.compute_hint_key();
        final_fp.workspace = self.compute_workspace_key();
        self.frame.renderer.last_fingerprint = Some(final_fp);
        self.dirty.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::PromptOptions,
        rpc::pb,
        tui::{
            layout::{preset, InspectorMode},
            ui::simple_menu::{PickerAction, SimpleMenu, SimpleMenuItem},
            worker::{Command, Update},
        },
    };
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use serde_json::json;

    struct NoopSink;
    impl EffectSink for NoopSink {
        fn send_command(&mut self, _command: Command) -> std::result::Result<(), String> {
            Ok(())
        }
        fn write_terminal(&mut self, _sequence: &str) -> std::result::Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn composer_single_char_typing_skips_workspace_and_emits_under_40_bytes() {
        let mut state = State::new(PromptOptions::default());
        for i in 1..=40 {
            state.log(&format!("transcript-history-line-{i:02}"));
        }
        state.composer.editor.set("hello".into());

        let mut initial = Vec::new();
        state.render_frame(&mut initial, 120, 40).unwrap();
        let ws_paints_before = state.frame.renderer.workspace_paint_count;
        let composer = state
            .frame
            .layout()
            .unwrap()
            .pane(PaneId::Composer)
            .unwrap();
        assert_eq!(state.frame.renderer.last_cursor, Some((7, composer.y)));

        // Typing a single ASCII character on the same composer row must skip all
        // workspace panes and emit a tiny cell diff (< 40 bytes).
        state.composer.editor.insert("!");
        state.dirty |= DirtyFlags::COMPOSER;
        let mut diff = Vec::new();
        state.render_frame(&mut diff, 120, 40).unwrap();

        assert_eq!(
            state.frame.renderer.workspace_paint_count, ws_paints_before,
            "typing in composer must skip workspace panes completely"
        );
        assert!(
            diff.len() < 40,
            "single-char composer diff should be < 40 bytes, got {} bytes: {:?}",
            diff.len(),
            String::from_utf8_lossy(&diff)
        );
        assert!(state
            .frame
            .renderer
            .grid_row_text(composer.y)
            .starts_with("> hello!"));
        assert_eq!(state.frame.renderer.last_cursor, Some((8, composer.y)));
    }

    #[test]
    fn overlay_open_shrink_close_restores_lower_layers_and_propagates_background_streaming() {
        let mut state = State::new(PromptOptions::default());
        for i in 1..=30 {
            state.log(&format!("background-transcript-row-{i:02}"));
        }
        let mut out = Vec::new();
        state.render_frame(&mut out, 100, 26).unwrap();

        // Open a 6-item Picker overlay on Layer 2.
        let make_picker = |n: usize, title: &str| {
            let items = (0..n)
                .map(|i| SimpleMenuItem {
                    label: format!("Overlay Option #{i:02}"),
                    value: PickerAction::Temporary(i % 2 == 0),
                })
                .collect();
            Overlay::Picker(SimpleMenu::new(title, items, 0))
        };
        state.overlay = Some(make_picker(6, "Large Modal Title"));
        out.clear();
        state.render_frame(&mut out, 100, 26).unwrap();
        let large_rect = state
            .frame
            .renderer
            .last_overlay_rect
            .expect("large overlay rect");
        assert!(state
            .frame
            .renderer
            .grid_text()
            .contains("Large Modal Title"));
        assert!(state
            .frame
            .renderer
            .grid_text()
            .contains("Overlay Option #05"));

        // Stream 12 new background transcript rows while overlay is open:
        // Layer 0 damage MUST propagate to Layer 2 so the overlay stays 100% intact,
        // while earlier streamed lines scroll into the uncovered area above the modal.
        for i in 1..=12 {
            state.log(&format!("live-stream-while-modal-{i:02}"));
        }
        out.clear();
        state.render_frame(&mut out, 100, 26).unwrap();
        let after_bg = state.frame.renderer.grid_text();
        assert!(
            after_bg.contains("Large Modal Title") && after_bg.contains("Overlay Option #05"),
            "background transcript updates must not overwrite open modal overlay"
        );
        assert!(
            after_bg.contains("live-stream-while-modal-01"),
            "uncovered transcript area above modal should reflect live updates"
        );

        // Shrink the overlay to 2 items -> newly uncovered rows must restore lower-layer transcript
        // with zero ghost cells from the larger modal.
        state.overlay = Some(make_picker(2, "Small Modal"));
        out.clear();
        state.render_frame(&mut out, 100, 26).unwrap();
        let small_rect = state
            .frame
            .renderer
            .last_overlay_rect
            .expect("small overlay rect");
        assert!(small_rect.h < large_rect.h);
        let after_shrink = state.frame.renderer.grid_text();
        assert!(after_shrink.contains("Small Modal"));
        assert!(!after_shrink.contains("Large Modal Title"));
        assert!(
            !after_shrink.contains("Overlay Option #05"),
            "shrinking overlay must leave zero ghost cells from removed rows"
        );

        // Close overlay completely -> lower layer restores 100% and Overlay hitboxes vanish.
        state.overlay = None;
        out.clear();
        state.render_frame(&mut out, 100, 26).unwrap();
        let after_close = state.frame.renderer.grid_text();
        assert!(!after_close.contains("Small Modal"));
        assert!(!after_close.contains("Overlay Option #00"));
        assert!(after_close.contains("live-stream-while-modal-12"));
        assert_ne!(
            state
                .frame
                .hit_map()
                .hit_wheel(large_rect.x + 1, large_rect.y + 1),
            Some(WheelTarget::Overlay)
        );
    }

    #[test]
    fn tab_switching_and_zoomed_pane_toggle_keep_hitmap_focus_and_cells_consistent() {
        let mut state = State::new(PromptOptions::default());
        let mut sink = NoopSink;
        state.update(
            Update::Started {
                id: "run-tab".into(),
                conversation_id: "conv-tab".into(),
            },
            &mut sink,
        );
        state.update(
            Update::SessionEvent(pb::SessionEvent {
                session_id: String::new(),
                seq: 1,
                at_ms: 1,
                ephemeral: false,
                payload: Some(pb::session_event::Payload::ToolStarted(pb::ToolStarted {
                    run_id: "run-tab".into(),
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "read_file".into(),
                    args_json: json!({"path": "src/lib.rs"}).to_string(),
                    parent_call_id: None,
                })),
            }),
            &mut sink,
        );

        let cfg = state.layout.inspector.normalized();
        state.layout.custom_workspace = Some(preset::tabbed_side(
            vec![PaneId::Inspector, PaneId::SideTab(0)],
            0,
            &cfg,
        ));
        state.layout.bump_rev();

        let mut out = Vec::new();
        state.render_frame(&mut out, 120, 26).unwrap();
        let solved = state.frame.layout().unwrap().clone();
        let tab_bar = solved
            .tab_bar(preset::TAB_GROUP_SIDE)
            .expect("tab bar layout for 2-tab side pane");
        assert_eq!(tab_bar.active, 0);
        assert!(solved.pane(PaneId::Inspector).is_some());
        assert!(solved.pane(PaneId::SideTab(0)).is_none());

        // Click second tab via HitMap -> switches active tab to SideTab(0).
        let tab1_rect = state
            .frame
            .hit_map()
            .rect_for_action(HitAction::SelectTab(preset::TAB_GROUP_SIDE, 1))
            .expect("second tab hitbox");
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab1_rect.x + 1,
                row: tab1_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        out.clear();
        state.render_frame(&mut out, 120, 26).unwrap();
        let solved2 = state.frame.layout().unwrap().clone();
        assert!(solved2.pane(PaneId::SideTab(0)).is_some());
        assert!(solved2.pane(PaneId::Inspector).is_none());
        let side_rect = solved2.pane(PaneId::SideTab(0)).unwrap();
        assert!(state
            .frame
            .renderer
            .grid_row_text(side_rect.y)
            .contains(PaneId::SideTab(0).tab_label()));
        // Zero ghost Inspector content inside the switched side pane rect.
        for y in side_rect.y..side_rect.bottom() {
            let row_slice: String = state
                .frame
                .renderer
                .grid_row_text(y)
                .chars()
                .skip(usize::from(side_rect.x))
                .collect();
            assert!(
                !row_slice.contains("Inspector ·"),
                "ghost inspector cell on row {y}"
            );
        }

        // Zoom SideTab(0) -> occupies entire workspace; Esc via workspace pane key unzooms cleanly.
        state.layout.zoomed_pane = Some(PaneId::SideTab(0));
        state.focus = FocusTarget::Pane(PaneId::SideTab(0));
        out.clear();
        state.render_frame(&mut out, 120, 26).unwrap();
        let zoomed_layout = state.frame.layout().unwrap().clone();
        assert_eq!(
            zoomed_layout.pane(PaneId::SideTab(0)),
            Some(zoomed_layout.workspace)
        );
        assert!(zoomed_layout.pane(PaneId::Transcript).is_none());
        assert!(state
            .frame
            .renderer
            .grid_row_text(zoomed_layout.workspace.y)
            .contains("[Zoom]"));

        assert!(state.handle_workspace_pane_key(
            PaneId::SideTab(0),
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &mut sink,
        ));
        assert_eq!(state.layout.zoomed_pane, None);
        assert_eq!(state.focus, FocusTarget::Composer);
        out.clear();
        state.render_frame(&mut out, 120, 26).unwrap();
        let restored = state.frame.layout().unwrap();
        assert!(restored.pane(PaneId::Transcript).is_some());
        assert!(restored.pane(PaneId::SideTab(0)).is_some());
    }

    #[test]
    fn fixed_drawer_and_side_split_dividers_support_plus_minus_one_cell_drag() {
        let mut state = State::new(PromptOptions::default());
        state.layout.inspector.mode = InspectorMode::Side;
        let cfg = state.layout.inspector.normalized();
        let base = preset::side_inspector(&cfg, true);
        state.layout.custom_workspace = Some(preset::with_fixed_drawer(base, 8, 4, 14));
        state.layout.bump_rev();

        let mut out = Vec::new();
        state.render_frame(&mut out, 120, 30).unwrap();
        let solved = state.frame.layout().unwrap().clone();
        let side_div = solved
            .divider(preset::DIVIDER_SIDE_INSPECTOR)
            .expect("horizontal side divider");
        let drawer_div = solved
            .divider(preset::DIVIDER_DRAWER)
            .expect("vertical drawer divider");
        assert_eq!(solved.pane(PaneId::Drawer).unwrap().h, 8);

        // Horizontal divider supports ±1 column grab tolerance.
        for dx in [-1i16, 0, 1] {
            let col = (side_div.rect.x as i16 + dx) as u16;
            assert_eq!(
                state.frame.hit_map().hit_click(col, side_div.rect.y + 1),
                Some(HitAction::ResizeSplitDivider(
                    preset::DIVIDER_SIDE_INSPECTOR
                ))
            );
        }

        // Vertical divider supports ±1 row grab tolerance and resizes FixedSecond drawer.
        for dy in [-1i16, 0, 1] {
            let row = (drawer_div.rect.y as i16 + dy) as u16;
            assert_eq!(
                state.frame.hit_map().hit_click(10, row),
                Some(HitAction::ResizeSplitDivider(preset::DIVIDER_DRAWER))
            );
        }

        // Grab vertical divider at `y - 1` (tolerance hit) and drag up by 4 rows -> drawer grows to 12.
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 10,
                row: drawer_div.rect.y - 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert!(state.frame.active_drag.is_some());
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 10,
                row: drawer_div.rect.y.saturating_sub(4),
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 10,
                row: drawer_div.rect.y.saturating_sub(4),
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert!(state.frame.active_drag.is_none());

        out.clear();
        state.render_frame(&mut out, 120, 30).unwrap();
        let new_drawer_h = state
            .frame
            .layout()
            .unwrap()
            .pane(PaneId::Drawer)
            .unwrap()
            .h;
        assert_eq!(new_drawer_h, 12);
    }

    #[test]
    fn mouse_click_returns_focus_to_composer_and_selection_clear_marks_target_band_dirty() {
        let mut state = State::new(PromptOptions::default());
        state.log("transcript row");
        let cfg = state.layout.inspector.normalized();
        state.layout.custom_workspace = Some(preset::tabbed_side(
            vec![PaneId::SideTab(0), PaneId::Inspector],
            0,
            &cfg,
        ));
        state.layout.bump_rev();

        let mut out = Vec::new();
        state.render_frame(&mut out, 120, 26).unwrap();
        let solved = state.frame.layout().unwrap().clone();
        let side_rect = solved.pane(PaneId::SideTab(0)).unwrap();
        let composer_rect = solved.pane(PaneId::Composer).unwrap();
        let transcript_rect = solved.pane(PaneId::Transcript).unwrap();
        let footer_rect = solved.pane(PaneId::Footer).unwrap();

        // 1. Click SideTab(0) -> FocusTarget::Pane(SideTab(0)).
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: side_rect.x + 1,
                row: side_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::SideTab(0)));

        // 2. Click empty Composer -> must return FocusTarget::Composer even when draft is empty.
        assert!(state.composer.editor.text.is_empty());
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: composer_rect.x + 2,
                row: composer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Composer);

        // 3. Click SideTab(0), then click Transcript -> returns FocusTarget::Composer.
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: side_rect.x + 1,
                row: side_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::SideTab(0)));
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: transcript_rect.x + 1,
                row: transcript_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Composer);
        state.clear_selection();

        // 4. Selecting & releasing on Composer / Footer must mark COMPOSER / FOOTER dirty.
        state.composer.editor.set("selectable draft".into());
        state.render_frame(&mut out, 120, 26).unwrap();
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: composer_rect.x + 2,
                row: composer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: composer_rect.x + 10,
                row: composer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        state.render_frame(&mut out, 120, 26).unwrap();
        assert!(state.dirty.is_empty());
        let copied = state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: composer_rect.x + 10,
                row: composer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert!(copied.is_some());
        assert!(state
            .dirty
            .contains(DirtyFlags::COMPOSER | DirtyFlags::HINT));

        // 5. clear_selection() on Footer must mark FOOTER dirty explicitly.
        state.render_frame(&mut out, 120, 26).unwrap();
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: footer_rect.x,
                row: footer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: footer_rect.x + 8,
                row: footer_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        state.render_frame(&mut out, 120, 26).unwrap();
        assert!(state.dirty.is_empty());
        state.clear_selection();
        assert!(state.dirty.contains(DirtyFlags::FOOTER | DirtyFlags::HINT));
    }

    #[test]
    fn select_tab_and_non_zoom_inspector_clicks_sync_focus_target() {
        let mut state = State::new(PromptOptions::default());
        let mut sink = NoopSink;
        state.update(
            Update::Started {
                id: "run-focus".into(),
                conversation_id: "conv-focus".into(),
            },
            &mut sink,
        );
        state.update(
            Update::SessionEvent(pb::SessionEvent {
                session_id: String::new(),
                seq: 1,
                at_ms: 1,
                ephemeral: false,
                payload: Some(pb::session_event::Payload::ToolStarted(pb::ToolStarted {
                    run_id: "run-focus".into(),
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "read_file".into(),
                    args_json: json!({"path": "src/lib.rs"}).to_string(),
                    parent_call_id: None,
                })),
            }),
            &mut sink,
        );
        let block_id = state.tool_blocks.focused_id().unwrap();

        // Tab group with SideTab(0), SideTab(1), Inspector + bottom Drawer.
        let cfg = state.layout.inspector.normalized();
        let base = preset::tabbed_side(
            vec![PaneId::SideTab(0), PaneId::SideTab(1), PaneId::Inspector],
            0,
            &cfg,
        );
        state.layout.custom_workspace = Some(preset::with_fixed_drawer(base, 6, 4, 10));
        state.layout.bump_rev();

        let mut out = Vec::new();
        state.render_frame(&mut out, 120, 30).unwrap();
        let solved = state.frame.layout().unwrap().clone();
        let side0_rect = solved.pane(PaneId::SideTab(0)).unwrap();

        // 1. Focus SideTab(0), then click SideTab(1) tab -> focus moves to SideTab(1).
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: side0_rect.x + 1,
                row: side0_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::SideTab(0)));

        let tab1_rect = state
            .frame
            .hit_map()
            .rect_for_action(HitAction::SelectTab(preset::TAB_GROUP_SIDE, 1))
            .expect("SideTab(1) tab hitbox");
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab1_rect.x + 1,
                row: tab1_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::SideTab(1)));

        // 2. While focused on SideTab(1), click Inspector tab -> focus resets to Composer.
        state.render_frame(&mut out, 120, 30).unwrap();
        let tab2_rect = state
            .frame
            .hit_map()
            .rect_for_action(HitAction::SelectTab(preset::TAB_GROUP_SIDE, 2))
            .expect("Inspector tab hitbox");
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: tab2_rect.x + 1,
                row: tab2_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Composer);

        // 3. Focus Drawer, then click non-zoom Side Inspector pane -> returns to Composer.
        state.render_frame(&mut out, 120, 30).unwrap();
        let solved2 = state.frame.layout().unwrap().clone();
        let drawer_rect = solved2.pane(PaneId::Drawer).unwrap();
        let insp_rect = solved2.pane(PaneId::Inspector).unwrap();

        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: drawer_rect.x + 1,
                row: drawer_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::Drawer));

        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: insp_rect.x + 1,
                row: insp_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Composer);

        // 4. Focus Drawer, then click InspectorBadge -> returns to Composer.
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: drawer_rect.x + 1,
                row: drawer_rect.y + 1,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Pane(PaneId::Drawer));

        let badge_rect = state
            .frame
            .hit_map()
            .rect_for_action(HitAction::InspectorBadge(
                block_id,
                crate::tui::inspector::InspectorBadgeAction::ToggleFollow,
            ))
            .expect("Inspector follow badge hitbox");
        state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: badge_rect.x,
                row: badge_rect.y,
                modifiers: KeyModifiers::NONE,
            },
            &mut NoopSink,
        );
        assert_eq!(state.focus, FocusTarget::Composer);
    }

    #[test]
    fn early_return_mention_enter_marks_composer_dirty() {
        use crate::tui::{
            input_loop::handle_input,
            mentions::{MentionKind, MentionMatch, MentionPopup},
        };
        use crossterm::event::Event;
        use std::time::Instant;

        let mut state = State::new(PromptOptions::default());
        let mut sink = NoopSink;
        state.composer.editor.set("@src".into());
        state.composer.mention = Some(MentionPopup {
            start: 0,
            end: 4,
            query: "src".into(),
            bracketed: false,
            request_id: 1,
            loading: false,
            matches: vec![MentionMatch {
                display: "src/lib.rs".into(),
                kind: MentionKind::File,
                detail: "src/lib.rs".into(),
                score: 100,
                recent: false,
            }],
            total: 1,
            selected: 0,
            scroll: 0,
            started_at: Instant::now(),
        });

        let mut out = Vec::new();
        state.render_frame(&mut out, 100, 24).unwrap();
        assert!(state.dirty.is_empty());

        let exited = handle_input(
            &mut state,
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &mut sink,
        )
        .unwrap();
        assert!(!exited);
        assert_eq!(state.composer.editor.text, "@[src/lib.rs] ");
        assert!(state.dirty.contains(DirtyFlags::COMPOSER));
    }
}
