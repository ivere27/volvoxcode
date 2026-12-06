//! Last painted terminal regions, mouse hitboxes, divider dragging, and text selection.
use crate::tui::{
    inspector::{BlockId, PaintedInspectorPane, PaintedToolBlock},
    layout::FrameLayout,
    markdown, selection,
    transcript::TranscriptLines,
};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(in crate::tui) struct LastClick {
    pub at: Instant,
    pub column: u16,
    pub row: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SelectionTarget {
    Transcript,
    Inspector,
    Hint,
    Composer,
    Subagents,
    Footer,
}

#[derive(Clone, Copy, Debug)]
pub(in crate::tui) struct SelectionDrag {
    pub anchor_viewport_row: usize,
    pub column: u16,
    pub row: u16,
    pub moved: bool,
    pub entered_top_at: Option<Instant>,
    pub last_autoscroll: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalButtonsHitbox {
    pub row: u16,
    pub approve: Option<(u16, u16)>,
    pub always: Option<(u16, u16)>,
    pub reject: Option<(u16, u16)>,
}

pub(in crate::tui) struct PaintedFrame {
    pub transcript: Vec<markdown::Line>,
    pub all_transcript: TranscriptLines,
    pub transcript_start: usize,
    pub effective_scroll: usize,
    pub hint: Vec<markdown::Line>,
    pub composer: Vec<markdown::Line>,
    pub subagents: Vec<markdown::Line>,
    pub footer: Vec<markdown::Line>,
    pub blocks: Vec<PaintedToolBlock>,
    pub inspector: Option<PaintedInspectorPane>,
    pub inline_inspector_target: Option<BlockId>,
    pub size: (u16, u16),
    pub layout: Option<FrameLayout>,
    pub scroll_bottom_button: Option<(u16, u16, u16)>,
    pub approval_buttons: Option<ApprovalButtonsHitbox>,
    pub divider_drag: bool,
    pub selection: Option<selection::Selection>,
    pub selection_target: SelectionTarget,
    pub selection_drag: Option<SelectionDrag>,
    pub last_click: Option<LastClick>,
    pub clipboard_notice: Option<String>,
}

impl Default for PaintedFrame {
    fn default() -> Self {
        Self {
            transcript: Vec::new(),
            all_transcript: TranscriptLines::default(),
            transcript_start: 0,
            effective_scroll: 0,
            hint: Vec::new(),
            composer: Vec::new(),
            subagents: Vec::new(),
            footer: Vec::new(),
            blocks: Vec::new(),
            inspector: None,
            inline_inspector_target: None,
            size: (0, 0),
            layout: None,
            scroll_bottom_button: None,
            approval_buttons: None,
            divider_drag: false,
            selection: None,
            selection_target: SelectionTarget::Transcript,
            selection_drag: None,
            last_click: None,
            clipboard_notice: None,
        }
    }
}

impl PaintedFrame {
    pub(in crate::tui) fn clear_selection(&mut self) {
        self.selection = None;
        self.selection_drag = None;
        self.inline_inspector_target = None;
    }

    pub(in crate::tui) fn clear_regions(&mut self) {
        self.transcript.clear();
        self.all_transcript.clear();
        self.transcript_start = 0;
        self.effective_scroll = 0;
        self.hint.clear();
        self.composer.clear();
        self.subagents.clear();
        self.footer.clear();
        self.blocks.clear();
        self.inspector = None;
        self.inline_inspector_target = None;
        self.divider_drag = false;
        self.layout = None;
        self.scroll_bottom_button = None;
        self.approval_buttons = None;
    }
}
