//! Core TUI state composition, effect sink, lifecycle helpers, and reducer submodules.
mod events;
mod input;
mod logging;
mod mouse;
mod overlays;
mod provider;
pub(in crate::tui) use provider::fallback_provider_display_name;
mod scroll;
mod status;
mod updates;

#[cfg(test)]
pub(in crate::tui) use super::state::WorkspaceAlert;
pub(in crate::tui) use super::state::{
    step_scroll_offset, viewport_line_range, ActiveDividerDrag, ActiveSelection, Activity,
    ComposerState, DaemonState, FocusTarget, FrameState, InspectorSelectionKind, LastClick,
    PendingToolApproval, ScrollAnchor, ScrollBottomBadge, ScrollState, SelectionDrag,
    SelectionTarget, SessionState, SubagentView, TurnState, WorkspaceAlertKind,
};
use super::{
    alerts::{AlertLevel, AlertStore},
    clipboard,
    debug_log::DebugLogger,
    dirty::DirtyFlags,
    editor::Editor,
    highlight::HighlightCache,
    inspector::ToolBlockStore,
    layout::{InspectorMode, LayoutState, PaneId},
    markdown::Face,
    theme,
    transcript::Transcript,
    ui::overlay::Overlay,
    worker::Command,
};
use crate::{cli::PromptOptions, domain::ThoughtsConfig};
use std::sync::mpsc;

pub(super) trait EffectSink {
    fn send_command(&mut self, command: Command) -> std::result::Result<(), String>;
    fn write_terminal(&mut self, sequence: &str) -> std::result::Result<(), String>;
}

impl EffectSink for mpsc::SyncSender<Command> {
    fn send_command(&mut self, command: Command) -> std::result::Result<(), String> {
        self.try_send(command).map_err(|e| {
            let cmd = match &e {
                mpsc::TrySendError::Full(c) | mpsc::TrySendError::Disconnected(c) => c,
            };
            crate::input::cleanup_temp_attachments(cmd.attachments());
            e.to_string()
        })
    }

    fn write_terminal(&mut self, _sequence: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::tui) enum ZoomFocus {
    #[default]
    Tree,
    Detail,
}

pub(in crate::tui) struct State {
    pub session: SessionState,
    pub turn: TurnState,
    pub daemon: DaemonState,
    pub composer: ComposerState,
    pub scroll: ScrollState,
    pub frame: FrameState,
    pub activity: Activity,
    pub overlay: Option<Overlay>,
    pub focus: FocusTarget,
    pub dirty: DirtyFlags,
    pub theme: theme::Theme,
    pub layout: LayoutState,
    pub inspector_zoom_scroll: usize,
    pub zoom_focus: ZoomFocus,
    pub zoom_tree_scroll: usize,
    pub zoom_tree_follow_selection: bool,
    pub inspector_last_active_mode: InspectorMode,
    pub thoughts_config: ThoughtsConfig,
    pub transcript: Transcript,
    pub tool_blocks: ToolBlockStore,
    pub highlights: HighlightCache,
    pub debug: DebugLogger,
    pub refresh_seq: u64,
    pub active_refresh: Option<(u64, super::worker::RefreshKind)>,
    pub active_usage_seq: Option<u64>,
    pub active_usage_full: bool,
    pub alerts: AlertStore,
}

impl State {
    pub(super) fn new(mut options: PromptOptions) -> Self {
        options.no_shell = !options
            .effective_policy()
            .has_pack(crate::core::model::PACK_SHELL);
        let yolo_toggle_armed = options.yolo;
        let files = std::mem::take(&mut options.files);
        let mut editor = Editor::default();
        editor.set(options.words.join(" "));
        Self {
            session: SessionState::new(options, yolo_toggle_armed),
            turn: TurnState::default(),
            daemon: DaemonState::default(),
            composer: ComposerState::new(editor, files),
            scroll: ScrollState::default(),
            frame: FrameState::default(),
            activity: Activity::Idle,
            overlay: None,
            focus: FocusTarget::Composer,
            dirty: DirtyFlags::ALL,
            theme: theme::default_theme(),
            layout: LayoutState::default(),
            inspector_zoom_scroll: 0,
            zoom_focus: ZoomFocus::Tree,
            zoom_tree_scroll: 0,
            zoom_tree_follow_selection: true,
            inspector_last_active_mode: InspectorMode::Inline,
            thoughts_config: ThoughtsConfig::default(),
            transcript: Transcript::default(),
            tool_blocks: ToolBlockStore::default(),
            highlights: HighlightCache::default(),
            debug: DebugLogger::default(),
            refresh_seq: 0,
            active_refresh: None,
            active_usage_seq: None,
            active_usage_full: false,
            alerts: AlertStore::default(),
        }
    }

    pub(in crate::tui) fn set_idle_if_inactive(&mut self) {
        if self.turn.active.is_none() {
            self.activity = Activity::Idle;
        }
    }

    pub(in crate::tui) fn finish_loading_if_idle(&mut self) {
        if self.turn.active.is_none()
            && self.turn.pending.is_none()
            && self.activity.is_loading()
            && self.active_refresh.is_none()
            && self.active_usage_seq.is_none()
        {
            self.activity = Activity::Idle;
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.turn.active.is_some()
            || self.turn.pending.is_some()
            || self.turn.deleting_conversation.is_some()
            || self.turn.clearing_web_history
            || self.activity.is_loading()
            || self.activity.is_fetching()
            || self.activity.is_deleting()
    }

    /// True only when visual animation (spinner frames) is actively needed.
    /// Static `Y/N` approval waiting pauses spinner wakeups for near-zero idle CPU.
    pub(super) fn needs_animation(&self) -> bool {
        let active_animating = self.turn.active.is_some()
            && (self.turn.tool_approvals.is_empty()
                || self.tool_blocks.has_running_tools()
                || !self.turn.stream.is_empty()
                || !self.turn.thinking_preview.is_empty()
                || !self.turn.subagents.is_empty());
        active_animating
            || self.turn.pending.is_some()
            || self.turn.deleting_conversation.is_some()
            || self.turn.clearing_web_history
            || self.activity.is_loading()
            || self.activity.is_fetching()
            || self.activity.is_deleting()
            || self.overlay.as_ref().is_some_and(Overlay::needs_animation)
    }

    /// Returns the exact set of time-dependent bands needing a 120ms animation tick.
    /// Empty (`DirtyFlags::NONE`) when completely idle or statically waiting on `Y/N`
    /// approval with no concurrently running tools, subagents, mention searches, or
    /// animated overlays.
    pub(in crate::tui) fn animated_dirty_flags(&self) -> DirtyFlags {
        let mut flags = DirtyFlags::NONE;
        if self.needs_animation() {
            if self.busy() {
                flags |= DirtyFlags::HINT | DirtyFlags::FOOTER;
            }
            if self.scroll.has_unread_below && self.scroll.offset > 0 {
                flags |= DirtyFlags::HINT;
            }
        }
        if self.tool_blocks.has_running_tools() {
            flags |= DirtyFlags::WORKSPACE;
        }
        if !self.turn.subagents.is_empty() {
            flags |= DirtyFlags::SUBAGENTS;
        }
        if self.mention_loading() {
            flags |= DirtyFlags::COMPLETION;
        }
        if self.overlay.as_ref().is_some_and(Overlay::needs_animation) {
            flags |= DirtyFlags::OVERLAY;
        }
        flags
    }

    #[cfg(test)]
    pub(super) fn logs(&self) -> String {
        self.transcript.plain_text()
    }

    pub(super) fn copy_text(&mut self, text: &str, selected: bool, sink: &mut dyn EffectSink) {
        let result = clipboard::write_text(text).and_then(|outcome| match outcome {
            clipboard::CopyOutcome::Copied => Ok(format!(
                "Copied {} characters to clipboard.",
                text.chars().count()
            )),
            clipboard::CopyOutcome::TerminalSequence(sequence) => {
                sink.write_terminal(&sequence).map_err(|error| {
                    format!("Could not send the clipboard request to your terminal: {error}")
                })?;
                Ok(
                    "Copy request sent to terminal; clipboard access depends on terminal settings."
                        .into(),
                )
            }
        });
        let failed = result.is_err();
        let message = match result {
            Ok(message) => message,
            Err(error) => format!("Could not copy: {error}"),
        };
        if selected {
            if failed {
                self.log_error(&message);
            }
            self.frame.clipboard_notice = Some(message);
            self.dirty |= DirtyFlags::HINT;
        } else if failed {
            self.log_error(&message);
        } else if let Some(rest) = message.strip_prefix("Copied ") {
            if let Some((count, tail)) = rest.split_once(' ') {
                self.log_spans(
                    &message,
                    vec![
                        ("· ".into(), Face::ACCENT),
                        ("Copied ".into(), Face::MUTED),
                        (format!("{count} "), Face::HIGHLIGHT_BOLD),
                        (tail.into(), Face::MUTED),
                    ],
                );
                return;
            }
            self.log(&message);
        } else {
            self.log(&message);
        }
    }

    pub(super) fn copy_last_response(&mut self, sink: &mut dyn EffectSink) {
        if self.turn.copy_response.is_empty() {
            self.log("No assistant response to copy yet.");
        } else {
            self.copy_text(&self.turn.copy_response.clone(), false, sink);
        }
    }

    pub(super) fn send(&mut self, sink: &mut dyn EffectSink, command: Command) {
        if let Err(e) = sink.send_command(command) {
            self.error(&format!("could not queue command: {e}"));
        }
    }

    pub(super) fn next_refresh_seq(&mut self, kind: super::worker::RefreshKind) -> u64 {
        self.refresh_seq = self.refresh_seq.wrapping_add(1).max(1);
        self.active_refresh = Some((self.refresh_seq, kind));
        self.refresh_seq
    }

    #[cfg(test)]
    pub(in crate::tui) fn next_usage_seq(&mut self) -> u64 {
        self.next_usage_seq_with_mode(false)
    }

    pub(in crate::tui) fn next_usage_seq_with_mode(&mut self, full_transcript: bool) -> u64 {
        self.refresh_seq = self.refresh_seq.wrapping_add(1).max(1);
        self.active_usage_seq = Some(self.refresh_seq);
        self.active_usage_full = full_transcript;
        self.refresh_seq
    }

    pub(in crate::tui) fn push_alert(&mut self, level: AlertLevel, source: &str, message: &str) {
        self.push_alert_inner(level, source, None, message, false);
    }

    pub(in crate::tui) fn push_alert_replacing_info(
        &mut self,
        level: AlertLevel,
        source: &str,
        summary: Option<&str>,
        message: &str,
    ) {
        self.push_alert_inner(level, source, summary, message, true);
    }

    fn push_alert_inner(
        &mut self,
        level: AlertLevel,
        source: &str,
        summary: Option<&str>,
        message: &str,
        replace_same_source: bool,
    ) {
        if self.debug.level > 0 {
            self.write_debug_log(source, message);
        }
        let alerts_open = self.is_alerts_open();
        let had_entries = !self.alerts.is_empty();
        self.alerts.push_with_state(
            level,
            source,
            summary,
            message,
            replace_same_source,
            alerts_open,
        );
        if alerts_open {
            if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                if had_entries {
                    let max_idx = self.alerts.len().saturating_sub(1);
                    if panel.selected >= max_idx {
                        panel.selected = max_idx;
                        panel.detail_scroll = 0;
                    } else {
                        panel.selected += 1;
                    }
                }
            }
            self.dirty |= DirtyFlags::OVERLAY;
        } else {
            self.dirty |= DirtyFlags::POPUP | DirtyFlags::FOOTER;
        }
    }

    pub(super) fn cancel_loading(&mut self, sink: &mut dyn EffectSink) -> bool {
        if self.turn.active.is_some() || self.turn.pending.is_some() || !self.activity.is_loading()
        {
            return false;
        }
        if let Some((_, kind)) = self.active_refresh.take() {
            self.send(sink, Command::CancelRefresh);
            if self.active_usage_seq.is_none() {
                self.activity = Activity::Idle;
            }
            match kind {
                super::worker::RefreshKind::Models => self.log("Model refresh cancelled."),
                super::worker::RefreshKind::AccountSession => {
                    self.log("Account refresh cancelled.")
                }
            }
            return true;
        }
        if self.active_usage_seq.take().is_some() {
            let full_transcript = std::mem::take(&mut self.active_usage_full);
            self.send(sink, Command::CancelUsage);
            if self.active_refresh.is_none() {
                self.activity = Activity::Idle;
            }
            self.dirty |= DirtyFlags::FOOTER;
            if full_transcript {
                self.log("Usage check cancelled.");
            }
            return true;
        }
        false
    }

    fn restore_pending_draft(&mut self) {
        if let Some((draft, files)) = self.turn.pending.take() {
            if self.composer.editor.text.is_empty() {
                self.composer.editor.restore(draft);
            } else {
                self.composer.saved_draft = draft;
                self.log("Previous draft retained in input history (Up).");
            }
            self.composer.files = files;
        }
    }

    pub(super) fn cancel_fetching(&mut self, sink: &mut dyn EffectSink) -> bool {
        if self.turn.pending.is_none() {
            return false;
        }
        if self.turn.active.is_some() {
            if !self.turn.fetching_steer {
                return false;
            }
            self.turn.fetching_steer = false;
            self.turn.active_upload_seq = None;
            self.restore_pending_draft();
            self.send(sink, Command::CancelUpload);
            self.log("URL fetch cancelled.");
            return true;
        }
        if !self.activity.is_fetching() {
            return false;
        }
        self.turn.active_upload_seq = None;
        self.session.pending_temporary = None;
        self.activity = Activity::Idle;
        self.restore_pending_draft();
        self.send(sink, Command::CancelUpload);
        self.log("URL fetch cancelled.");
        true
    }

    pub(super) fn error(&mut self, error: &str) {
        self.session.exit_requested = false;
        self.turn.fetching_steer = false;
        self.turn.active_upload_seq = None;
        self.log_error(&format!("! {error}"));
        self.restore_pending_draft();
        if self.turn.active.is_none() {
            self.session.pending_temporary = None;
            if !self.activity.is_loading()
                || (self.active_refresh.is_none() && self.active_usage_seq.is_none())
            {
                self.activity = Activity::Idle;
            }
        }
    }

    pub(super) fn clear_in_flight_turn(&mut self) {
        self.turn.clear_in_flight();
    }

    pub(in crate::tui) fn reset_turn_metrics(&mut self) {
        self.turn.reset_metrics();
    }

    pub(super) fn reset_conversation_state(&mut self) {
        self.session.pending_temporary = None;
        self.clear_mention();
        self.turn.reset_for_conversation();
        if matches!(
            self.overlay,
            Some(Overlay::Shortcuts { .. } | Overlay::Alerts(_))
        ) {
            self.overlay = None;
        }
        if self.layout.zoomed_pane.take().is_some() {
            self.layout.bump_rev();
        }
        self.inspector_zoom_scroll = 0;
        if matches!(self.focus, FocusTarget::Pane(PaneId::Inspector)) {
            self.focus = FocusTarget::Composer;
        }
        self.reset_scroll();
        self.clear_selection();
        self.clear_painted_regions();
        self.dirty |= DirtyFlags::ALL;
    }
}
