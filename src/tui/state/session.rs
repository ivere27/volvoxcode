//! Session identity, prompt options, workspace binding, and persistent preferences.
use crate::{cli::PromptOptions, tui::preferences::Preferences};

pub(in crate::tui) struct SessionState {
    pub options: PromptOptions,
    /// Whether `Shift+Tab` toggles `CHAT <-> YOLO` instead of `CHAT <-> AGENT`.
    /// Armed only by explicit CLI `--yolo` or `/mode yolo` (and disarmed by
    /// `/mode agent` or narrowing `/permissions`). Never armed implicitly by `/resume`.
    pub yolo_toggle_armed: bool,
    pub preferences: Option<Preferences>,
    pub conversation_id: Option<String>,
    pub conversation_temporary: Option<bool>,
    pub pending_temporary: Option<bool>,
    pub active_workspace_id: Option<String>,
    pub active_workspace_name: Option<String>,
    pub exit_requested: bool,
    pub policy_sync_seq: u64,
    pub pending_policy_syncs: usize,
    pub subagent_config_seq: u64,
    pub subagent_catalog_seq: u64,
}

impl SessionState {
    pub(in crate::tui) fn new(options: PromptOptions, yolo_toggle_armed: bool) -> Self {
        Self {
            options,
            yolo_toggle_armed,
            preferences: None,
            conversation_id: None,
            conversation_temporary: None,
            pending_temporary: None,
            active_workspace_id: None,
            active_workspace_name: None,
            exit_requested: false,
            policy_sync_seq: 0,
            pending_policy_syncs: 0,
            subagent_config_seq: 0,
            subagent_catalog_seq: 0,
        }
    }
}
