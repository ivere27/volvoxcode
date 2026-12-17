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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) enum InspectorSelectionKind {
    Zoomed(BlockId),
    Side(BlockId),
    Inline(BlockId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) enum SelectionTarget {
    Transcript,
    Inspector(InspectorSelectionKind),
    Hint,
    Composer,
    Subagents,
    Footer,
    Overlay(Rect),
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

pub(in crate::tui) struct ActiveSelection {
    pub selection: selection::Selection,
    pub target: SelectionTarget,
    pub drag: Option<SelectionDrag>,
    /// Frozen scroll offset (interpreted via the viewport's `ScrollAnchor`) for
    /// non-Transcript scrollable targets so background resets (e.g. `follow_tool`)
    /// cannot yank the viewport mid-drag.
    pub scroll_offset: Option<usize>,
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
#[derive(Default)]
pub(in crate::tui) struct FrameState {
    pub renderer: FrameRenderer,
    /// O(1) `Rc` reference to `Transcript`'s incremental wrap cache (zero copying).
    pub all_transcript: TranscriptLines,
    pub transcript_start: usize,
    pub effective_scroll: usize,
    pub editor_from: usize,
    pub blocks: Vec<InlineBlockMeta>,
    pub inspector: Option<InspectorPaneMeta>,
    pub size: (u16, u16),
    pub active_drag: Option<ActiveDividerDrag>,
    pub active_selection: Option<ActiveSelection>,
    pub selection_rev: u64,
    pub last_click: Option<LastClick>,
    pub clipboard_notice: Option<String>,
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
    pub(in crate::tui) fn selection(&self) -> Option<&selection::Selection> {
        self.active_selection.as_ref().map(|a| &a.selection)
    }

    #[inline]
    pub(in crate::tui) fn selection_mut(&mut self) -> Option<&mut selection::Selection> {
        self.active_selection.as_mut().map(|a| &mut a.selection)
    }

    #[inline]
    pub(in crate::tui) fn selection_target(&self) -> Option<SelectionTarget> {
        self.active_selection.as_ref().map(|a| a.target)
    }

    #[inline]
    pub(in crate::tui) fn has_selection(&self) -> bool {
        self.active_selection.is_some()
    }

    #[inline]
    pub(in crate::tui) fn is_dragging(&self) -> bool {
        self.active_selection
            .as_ref()
            .is_some_and(|a| a.drag.is_some())
    }

    #[inline]
    pub(in crate::tui) fn is_selecting(&self, target: SelectionTarget) -> bool {
        self.active_selection
            .as_ref()
            .is_some_and(|a| a.target == target)
    }

    #[inline]
    pub(in crate::tui) fn selection_drag_mut(&mut self) -> Option<&mut SelectionDrag> {
        self.active_selection.as_mut().and_then(|a| a.drag.as_mut())
    }

    #[inline]
    pub(in crate::tui) fn bump_selection_rev(&mut self) {
        self.selection_rev = self.selection_rev.wrapping_add(1);
    }

    pub(in crate::tui) fn clear_selection(&mut self) -> Option<SelectionTarget> {
        let cleared = self.active_selection.take().map(|a| a.target);
        if cleared.is_some() {
            self.bump_selection_rev();
        }
        cleared
    }

    pub(in crate::tui) fn clear_regions(&mut self) {
        self.all_transcript.clear();
        self.transcript_start = 0;
        self.effective_scroll = 0;
        self.editor_from = 0;
        self.blocks.clear();
        self.inspector = None;
        self.active_drag = None;
        self.renderer.reset();
    }
}
