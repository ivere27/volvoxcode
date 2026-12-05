//! Core TUI state, event reducer, debug/clipboard helpers, and scroll/selection logic.
mod events;
mod input;
mod logging;
mod mouse;
mod overlays;
mod provider;
mod scroll;
mod status;
mod updates;

use super::{
    clipboard,
    commands::{
        AccountAddPrompt, AccountRenamePrompt, Completion, CompletionCycle,
        HistoryClearConfirmation, Menu,
    },
    debug_log::DebugLogger,
    editor::{Draft, Editor},
    highlight::HighlightCache,
    inspector::{BlockId, PaintedInspectorPane, PaintedToolBlock, ToolBlockStore},
    layout::{FrameLayout, InspectorConfig, InspectorMode, LayoutConfig},
    markdown::{self, Face},
    mentions::MentionPopup,
    preferences::{self, Preferences},
    selection, theme,
    thoughts_view::ThoughtsViewState,
    transcript::{Transcript, TranscriptLines},
    worker::Command,
};
use crate::{cli::PromptOptions, domain::ThoughtsConfig};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    path::PathBuf,
    sync::mpsc,
    time::Instant,
};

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
            crate::input::cleanup_temp_files(cmd.temp_files());
            e.to_string()
        })
    }

    fn write_terminal(&mut self, _sequence: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct LastClick {
    pub at: Instant,
    pub column: u16,
    pub row: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SelectionTarget {
    Transcript,
    Inspector,
    Hint,
    Composer,
    Subagents,
    Footer,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct SelectionDrag {
    pub anchor_viewport_row: usize,
    pub column: u16,
    pub row: u16,
    pub moved: bool,
    pub entered_top_at: Option<Instant>,
    pub last_autoscroll: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PendingToolApproval {
    pub id: String,
    pub step: usize,
    pub source: Option<String>,
    pub call_count: usize,
    pub shell_allow_prefixes: Vec<String>,
}

#[derive(Clone, Debug)]
pub(super) struct SubagentView {
    pub id: String,
    pub label: String,
    pub phase: String,
    pub detail: String,
    pub started: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScrollBottomBadge {
    Idle,
    NewOutput,
    Streaming,
}

impl ScrollBottomBadge {
    pub(super) fn label(self, spinner: &str) -> String {
        match self {
            Self::Idle => "[ ↓ Jump to bottom ]".into(),
            Self::NewOutput => "[ ↓ New output ]".into(),
            Self::Streaming => format!("[ {spinner} ↓ New output ]"),
        }
    }

    pub(super) fn compact_label(self, spinner: &str) -> String {
        match self {
            Self::Idle => "[ ↓ Bottom ]".into(),
            Self::NewOutput => "[ ↓ New ]".into(),
            Self::Streaming => format!("[ {spinner} ↓ New ]"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalButtonsHitbox {
    pub row: u16,
    pub approve: Option<(u16, u16)>,
    pub always: Option<(u16, u16)>,
    pub reject: Option<(u16, u16)>,
}

pub(super) struct State {
    pub options: PromptOptions,
    /// Whether `Shift+Tab` toggles `CHAT <-> YOLO` instead of `CHAT <-> AGENT`.
    /// Armed only by explicit CLI `--yolo` or `/mode yolo` (and disarmed by
    /// `/mode agent` or narrowing `/permissions`). Never armed implicitly by `/resume`.
    pub yolo_toggle_armed: bool,
    pub preferences: Option<Preferences>,
    pub theme: theme::Theme,
    pub theme_preview_origin: Option<theme::Theme>,
    pub catalog: Value,
    pub conversation_id: Option<String>,
    pub active_workspace_id: Option<String>,
    pub active_workspace_name: Option<String>,
    pub active: Option<String>,
    pub conversation_temporary: Option<bool>,
    pub pending_temporary: Option<bool>,
    pub phase: String,
    pub editor: Editor,
    pub transcript: Transcript,
    pub status: Value,
    pub last_status_at: Option<Instant>,
    pub status_disconnected: bool,
    pub remote_tls_pin: Option<String>,
    pub remote_tls_endpoint: Option<String>,
    pub last_login_status: Value,
    pub last_chat_cleanup: Value,
    pub web_usage: Option<Value>,
    pub web_usage_stale: bool,
    pub started: Instant,
    pub active_model: Option<String>,
    pub in_chars: usize,
    pub out_chars: usize,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub history: Vec<Draft>,
    pub history_index: usize,
    pub saved_draft: Draft,
    pub files: Vec<PathBuf>,
    pub pending: Option<(Draft, Vec<PathBuf>)>,
    pub menu: Option<Menu>,
    pub resume_menu: Option<Menu>,
    pub resume_notice: Option<String>,
    pub deleting_conversation: Option<String>,
    pub history_clear_confirmation: Option<HistoryClearConfirmation>,
    pub account_add_prompt: Option<AccountAddPrompt>,
    pub account_rename_prompt: Option<AccountRenamePrompt>,
    pub provider_form: Option<super::provider_form::ProviderFormState>,
    pub clearing_web_history: bool,
    pub web_history_status: Value,
    pub completion: Option<Completion>,
    pub completion_cycle: Option<CompletionCycle>,
    pub mention: Option<MentionPopup>,
    pub mention_dismissed: Option<(usize, String)>,
    pub recent_mentions: Vec<preferences::RecentMention>,
    pub next_mention_id: u64,
    pub scroll: usize,
    pub last_response: String,
    pub copy_response: String,
    pub painted_transcript: Vec<markdown::Line>,
    pub painted_all_transcript: TranscriptLines,
    pub painted_transcript_start: usize,
    pub painted_effective_scroll: usize,
    pub scroll_anchor_width: usize,
    pub scroll_anchor_total_lines: usize,
    pub scroll_anchor_evicted_lines: u64,
    pub scroll_relative: bool,
    pub scroll_anchor_deficit: Option<usize>,
    pub scroll_anchor_stream_len: usize,
    pub scroll_anchor_revision: u64,
    pub scroll_anchor_tool_rev: u64,
    pub has_unread_below: bool,
    pub painted_hint: Vec<markdown::Line>,
    pub painted_composer: Vec<markdown::Line>,
    pub painted_subagents: Vec<markdown::Line>,
    pub painted_footer: Vec<markdown::Line>,
    pub painted_blocks: Vec<PaintedToolBlock>,
    pub painted_inspector: Option<PaintedInspectorPane>,
    pub painted_inline_inspector_target: Option<BlockId>,
    pub painted_size: (u16, u16),
    pub painted_layout: Option<FrameLayout>,
    pub scroll_bottom_button: Option<(u16, u16, u16)>,
    pub approval_buttons: Option<ApprovalButtonsHitbox>,
    pub layout: LayoutConfig,
    pub thoughts_config: ThoughtsConfig,
    pub thoughts_view: Option<ThoughtsViewState>,
    pub tool_blocks: ToolBlockStore,
    pub highlights: HighlightCache,
    pub inspector_zoom: bool,
    pub inspector_zoom_scroll: usize,
    pub shortcuts_open: bool,
    pub shortcuts_scroll: usize,
    pub inspector_preview_origin: Option<InspectorConfig>,
    pub inspector_last_active_mode: InspectorMode,
    pub divider_drag: bool,
    pub selection: Option<selection::Selection>,
    pub selection_target: SelectionTarget,
    pub selection_drag: Option<SelectionDrag>,
    pub last_click: Option<LastClick>,
    pub clipboard_notice: Option<String>,
    pub stream: String,
    pub thinking_preview: String,
    pub subagents: Vec<SubagentView>,
    pub tool_approvals: VecDeque<PendingToolApproval>,
    pub answered_approvals: HashSet<String>,
    pub debug: DebugLogger,
    pub exit_requested: bool,
    pub last_ctrl_c: Option<Instant>,
    pub refresh_seq: u64,
    pub active_refresh: Option<(u64, super::worker::RefreshKind)>,
    pub active_usage_seq: Option<u64>,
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
            options,
            yolo_toggle_armed,
            preferences: None,
            theme: theme::default_theme(),
            theme_preview_origin: None,
            catalog: Value::Null,
            files,
            editor,
            conversation_id: None,
            active_workspace_id: None,
            active_workspace_name: None,
            active: None,
            conversation_temporary: None,
            pending_temporary: None,
            phase: "ready".into(),
            transcript: Transcript::default(),
            status: json!({}),
            last_status_at: None,
            status_disconnected: false,
            remote_tls_pin: None,
            remote_tls_endpoint: None,
            last_login_status: Value::Null,
            last_chat_cleanup: Value::Null,
            web_usage: None,
            web_usage_stale: false,
            started: Instant::now(),
            active_model: None,
            in_chars: 0,
            out_chars: 0,
            in_tokens: 0,
            out_tokens: 0,
            history: Vec::new(),
            history_index: 0,
            saved_draft: Draft::default(),
            pending: None,
            menu: None,
            resume_menu: None,
            resume_notice: None,
            deleting_conversation: None,
            history_clear_confirmation: None,
            account_add_prompt: None,
            account_rename_prompt: None,
            provider_form: None,
            clearing_web_history: false,
            web_history_status: Value::Null,
            completion: None,
            completion_cycle: None,
            mention: None,
            mention_dismissed: None,
            recent_mentions: Vec::new(),
            next_mention_id: 1,
            scroll: 0,
            last_response: String::new(),
            copy_response: String::new(),
            painted_transcript: Vec::new(),
            painted_all_transcript: TranscriptLines::default(),
            painted_transcript_start: 0,
            painted_effective_scroll: 0,
            scroll_anchor_width: 0,
            scroll_anchor_total_lines: 0,
            scroll_anchor_evicted_lines: 0,
            scroll_relative: false,
            scroll_anchor_deficit: None,
            scroll_anchor_stream_len: 0,
            scroll_anchor_revision: 0,
            scroll_anchor_tool_rev: 0,
            has_unread_below: false,
            painted_hint: Vec::new(),
            painted_composer: Vec::new(),
            painted_subagents: Vec::new(),
            painted_footer: Vec::new(),
            painted_blocks: Vec::new(),
            painted_inspector: None,
            painted_inline_inspector_target: None,
            painted_size: (0, 0),
            painted_layout: None,
            scroll_bottom_button: None,
            approval_buttons: None,
            layout: LayoutConfig::default(),
            thoughts_config: ThoughtsConfig::default(),
            thoughts_view: None,
            tool_blocks: ToolBlockStore::default(),
            highlights: HighlightCache::default(),
            inspector_zoom: false,
            inspector_zoom_scroll: 0,
            shortcuts_open: false,
            shortcuts_scroll: 0,
            inspector_preview_origin: None,
            inspector_last_active_mode: InspectorMode::Inline,
            divider_drag: false,
            selection: None,
            selection_target: SelectionTarget::Transcript,
            selection_drag: None,
            last_click: None,
            clipboard_notice: None,
            stream: String::new(),
            thinking_preview: String::new(),
            subagents: Vec::new(),
            tool_approvals: VecDeque::new(),
            answered_approvals: HashSet::new(),
            debug: DebugLogger::default(),
            exit_requested: false,
            last_ctrl_c: None,
            refresh_seq: 0,
            active_refresh: None,
            active_usage_seq: None,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.active.is_some()
            || self.pending.is_some()
            || self.deleting_conversation.is_some()
            || self.clearing_web_history
            || self.phase == "loading"
    }

    /// True only when visual animation (spinner frames) is actively needed.
    /// Static `Y/N` approval waiting pauses spinner wakeups for near-zero idle CPU.
    pub(super) fn needs_animation(&self) -> bool {
        let active_animating = self.active.is_some()
            && (self.tool_approvals.is_empty()
                || self.tool_blocks.has_running_tools()
                || !self.stream.is_empty()
                || !self.thinking_preview.is_empty()
                || !self.subagents.is_empty());
        active_animating
            || self.pending.is_some()
            || self.deleting_conversation.is_some()
            || self.clearing_web_history
            || self.phase == "loading"
            || self.shortcuts_open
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
            self.clipboard_notice = Some(message);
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
        if self.copy_response.is_empty() {
            self.log("No assistant response to copy yet.");
        } else {
            self.copy_text(&self.copy_response.clone(), false, sink);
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

    pub(super) fn next_usage_seq(&mut self) -> u64 {
        self.refresh_seq = self.refresh_seq.wrapping_add(1).max(1);
        self.active_usage_seq = Some(self.refresh_seq);
        self.refresh_seq
    }

    pub(super) fn finish_loading_if_idle(&mut self) {
        if self.active.is_none()
            && self.pending.is_none()
            && self.phase == "loading"
            && self.active_refresh.is_none()
            && self.active_usage_seq.is_none()
        {
            self.phase = "ready".into();
        }
    }

    pub(super) fn cancel_loading(&mut self, sink: &mut dyn EffectSink) -> bool {
        if self.active.is_some() || self.pending.is_some() || self.phase != "loading" {
            return false;
        }
        if let Some((_, kind)) = self.active_refresh.take() {
            self.send(sink, Command::CancelModels);
            if self.active_usage_seq.is_none() {
                self.phase = "ready".into();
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
            self.send(sink, Command::CancelUsage);
            if self.active_refresh.is_none() {
                self.phase = "ready".into();
            }
            self.log("Usage check cancelled.");
            return true;
        }
        false
    }

    pub(super) fn error(&mut self, error: &str) {
        self.exit_requested = false;
        self.log_error(&format!("! {error}"));
        if let Some((draft, files)) = self.pending.take() {
            if self.editor.text.is_empty() {
                self.editor.restore(draft);
            } else {
                self.saved_draft = draft;
                self.log("Previous draft retained in input history (Up).");
            }
            self.files = files;
        }
        if self.active.is_none() {
            self.pending_temporary = None;
            if self.phase != "loading"
                || (self.active_refresh.is_none() && self.active_usage_seq.is_none())
            {
                self.phase = "ready".into();
            }
        }
    }

    fn clear_in_flight_turn(&mut self) {
        self.active_model = None;
        self.stream.clear();
        self.thinking_preview.clear();
        self.subagents.clear();
        self.tool_approvals.clear();
        self.answered_approvals.clear();
    }

    fn reset_turn_metrics(&mut self) {
        self.in_chars = 0;
        self.out_chars = 0;
        self.in_tokens = 0;
        self.out_tokens = 0;
    }

    pub(super) fn reset_conversation_state(&mut self) {
        self.pending_temporary = None;
        self.clear_mention();
        self.reset_turn_metrics();
        self.last_response.clear();
        self.copy_response.clear();
        self.clear_in_flight_turn();
        self.inspector_zoom = false;
        self.inspector_zoom_scroll = 0;
        self.shortcuts_open = false;
        self.shortcuts_scroll = 0;
        self.reset_scroll();
        self.clear_selection();
        self.clear_painted_regions();
    }
}
