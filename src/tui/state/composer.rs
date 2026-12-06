//! Prompt composer editor, attachments, input history, slash completion, and `@` mentions.
use crate::tui::{
    editor::{Draft, Editor},
    features::{Completion, CompletionCycle},
    mentions::MentionPopup,
    preferences,
};
use std::{path::PathBuf, time::Instant};

pub(in crate::tui) struct ComposerState {
    pub editor: Editor,
    pub files: Vec<PathBuf>,
    pub history: Vec<Draft>,
    pub history_index: usize,
    pub saved_draft: Draft,
    pub completion: Option<Completion>,
    pub completion_cycle: Option<CompletionCycle>,
    pub mention: Option<MentionPopup>,
    pub mention_dismissed: Option<(usize, String)>,
    pub recent_mentions: Vec<preferences::RecentMention>,
    pub next_mention_id: u64,
    pub last_ctrl_c: Option<Instant>,
}

impl ComposerState {
    pub(in crate::tui) fn new(editor: Editor, files: Vec<PathBuf>) -> Self {
        Self {
            editor,
            files,
            history: Vec::new(),
            history_index: 0,
            saved_draft: Draft::default(),
            completion: None,
            completion_cycle: None,
            mention: None,
            mention_dismissed: None,
            recent_mentions: Vec::new(),
            next_mention_id: 1,
            last_ctrl_c: None,
        }
    }

    pub(in crate::tui) fn clear_mention(&mut self) {
        self.mention = None;
        self.mention_dismissed = None;
    }

    pub(in crate::tui) fn mention_loading(&self) -> bool {
        self.mention.as_ref().is_some_and(|m| m.loading)
    }
}
