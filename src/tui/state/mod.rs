//! Cohesive TUI application state composed of domain sub-states.
pub(in crate::tui) mod activity;
pub(in crate::tui) mod composer;
pub(in crate::tui) mod daemon;
pub(in crate::tui) mod frame;
pub(in crate::tui) mod scroll;
pub(in crate::tui) mod session;
pub(in crate::tui) mod turn;

pub(in crate::tui) use activity::Activity;
pub(in crate::tui) use composer::ComposerState;
#[cfg(test)]
pub(in crate::tui) use daemon::WorkspaceAlert;
pub(in crate::tui) use daemon::{DaemonState, WorkspaceAlertKind};
pub(in crate::tui) use frame::{
    ActiveDividerDrag, ActiveSelection, FocusTarget, FrameState, InspectorSelectionKind, LastClick,
    SelectionDrag, SelectionTarget,
};
pub(in crate::tui) use scroll::{
    step_scroll_offset, viewport_line_range, ScrollAnchor, ScrollBottomBadge, ScrollState,
};
pub(in crate::tui) use session::SessionState;
pub(in crate::tui) use turn::{PendingToolApproval, SubagentView, TurnState};
