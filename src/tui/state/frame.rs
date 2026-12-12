//! Frame renderer ownership, lightweight geometry metadata, divider dragging, and on-demand selection.
use crate::tui::{
    hit_map::HitMap,
    inspector::{BlockId, InlineBlockMeta, InspectorPaneMeta},
    layout::{DividerHitbox, PaneId, Rect, SolvedLayout},
    render::FrameRenderer,
    selection,
    transcript::TranscriptLines,
};
use std::time::Instant;

#[derive(Clone, Copy)]
pub(in crate::tui) struct LastClick {
    pub at: Instant,
    pub column: u16,
    pub row: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::tui) enum FocusTarget {
    #[default]
    Composer,
    Pane(PaneId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SelectionTarget {
    Transcript,
    Inspector,
    Hint,
    Composer,
    Subagents,
    Footer,
    Overlay,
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
pub(in crate::tui) enum ActiveDividerDrag {
    Split(DividerHitbox),
    InlineInspector { parent_rect: Rect },
}

/// Runtime frame state owned by `State`.
///
/// Stores ZERO per-frame `Vec<markdown::Line>` copies; text selection builds
/// its `Selection` snapshot on demand once upon mouse-down.
pub(in crate::tui) struct FrameState {
    pub renderer: FrameRenderer,
    /// O(1) `Rc` reference to `Transcript`'s incremental wrap cache (zero copying).
    pub all_transcript: TranscriptLines,
    pub transcript_start: usize,
    pub effective_scroll: usize,
    pub editor_from: usize,
    pub blocks: Vec<InlineBlockMeta>,
    pub inspector: Option<InspectorPaneMeta>,
    pub inline_inspector_target: Option<BlockId>,
    pub size: (u16, u16),
    pub active_drag: Option<ActiveDividerDrag>,
    pub selection: Option<selection::Selection>,
    pub selection_target: SelectionTarget,
    pub overlay_selection_rect: Option<Rect>,
    pub selection_drag: Option<SelectionDrag>,
    pub selection_rev: u64,
    pub last_click: Option<LastClick>,
    pub clipboard_notice: Option<String>,
}

impl Default for FrameState {
    fn default() -> Self {
        Self {
            renderer: FrameRenderer::default(),
            all_transcript: TranscriptLines::default(),
            transcript_start: 0,
            effective_scroll: 0,
            editor_from: 0,
            blocks: Vec::new(),
            inspector: None,
            inline_inspector_target: None,
            size: (0, 0),
            active_drag: None,
            selection: None,
            selection_target: SelectionTarget::Transcript,
            overlay_selection_rect: None,
            selection_drag: None,
            selection_rev: 0,
            last_click: None,
            clipboard_notice: None,
        }
    }
}

impl FrameState {
    #[inline]
    pub(in crate::tui) fn layout(&self) -> Option<&SolvedLayout> {
        self.renderer.layout()
    }

    #[inline]
    pub(in crate::tui) fn hit_map(&self) -> &HitMap {
        self.renderer.hit_map()
    }

    #[inline]
    pub(in crate::tui) fn bump_selection_rev(&mut self) {
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    pub(in crate::tui) fn clear_selection(&mut self) {
        let had = self.selection.is_some()
            || self.selection_drag.is_some()
            || self.inline_inspector_target.is_some()
            || self.overlay_selection_rect.is_some();
        self.selection = None;
        self.selection_drag = None;
        self.inline_inspector_target = None;
        self.overlay_selection_rect = None;
        if had {
            self.bump_selection_rev();
        }
    }

    pub(in crate::tui) fn clear_regions(&mut self) {
        self.all_transcript.clear();
        self.transcript_start = 0;
        self.effective_scroll = 0;
        self.editor_from = 0;
        self.blocks.clear();
        self.inspector = None;
        self.inline_inspector_target = None;
        self.active_drag = None;
        self.renderer.reset();
    }
}
