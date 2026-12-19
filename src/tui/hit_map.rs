//! Unified Z-order mouse click, divider drag, and wheel hit-testing map.
//!
//! Entries are tagged by `HitOwner` and `layer` (0 = Shell/Workspace, 1 = Popup,
//! 2 = Modal Overlay) so partial repaints can refresh only the hitboxes owned by
//! a dirty pane while preserving all unchanged panes' hitboxes intact.

use super::{
    inspector::{BlockId, InspectorBadgeAction},
    layout::{Axis, DividerId, PaneId, Rect, TabGroupId},
};

pub(in crate::tui) const LAYER_BASE: u8 = 0;
pub(in crate::tui) const LAYER_POPUP: u8 = 1;
pub(in crate::tui) const LAYER_OVERLAY: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) enum HitOwner {
    Pane(PaneId),
    TabBar(TabGroupId),
    Divider(DividerId),
    Popup,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum HitAction {
    FocusPane(PaneId),
    SelectTab(TabGroupId, usize),
    ApprovalApprove,
    ApprovalAlways,
    ApprovalReject,
    ScrollToBottom,
    MentionItem(usize),
    HashItem(usize),
    ResizeSplitDivider(DividerId),
    ResizeInlineInspector,
    ToggleBlockCollapse(BlockId),
    ToggleSubagentExpand(BlockId, usize),
    ExpandSubagentChildren(BlockId, usize),
    SelectToolItem(BlockId, usize),
    SelectToolChild(BlockId, usize, usize),
    FocusSubagent(usize),
    FocusZoomTree,
    InspectorBadge(BlockId, InspectorBadgeAction),
    OpenAlerts,
    DismissToasts,
}

impl HitAction {
    /// Priority tier within the same Z-order layer:
    /// - 3: Explicit interactive controls/buttons (always win over divider `±1` tolerance)
    /// - 2: Split / inline inspector resize dividers (`±1 cell` tolerance)
    /// - 1: Block collapse / tool item selection rows
    /// - 0: Background pane focus regions
    const fn priority_tier(self) -> u8 {
        match self {
            Self::ApprovalApprove
            | Self::ApprovalAlways
            | Self::ApprovalReject
            | Self::ScrollToBottom
            | Self::MentionItem(_)
            | Self::HashItem(_)
            | Self::SelectTab(_, _)
            | Self::ToggleSubagentExpand(_, _)
            | Self::ExpandSubagentChildren(_, _)
            | Self::FocusSubagent(_)
            | Self::InspectorBadge(_, _)
            | Self::OpenAlerts
            | Self::DismissToasts => 3,
            Self::ResizeSplitDivider(_) | Self::ResizeInlineInspector => 2,
            Self::ToggleBlockCollapse(_)
            | Self::SelectToolItem(_, _)
            | Self::SelectToolChild(_, _, _) => 1,
            Self::FocusPane(_) | Self::FocusZoomTree => 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum WheelTarget {
    Overlay,
    Mention,
    Pane(PaneId),
    InlineInspector(BlockId),
    ZoomTree,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitShape {
    Exact,
    /// Perpendicular `±1 cell` grab tolerance along a 1-cell visual divider.
    DividerPerp(Axis),
}

impl HitShape {
    fn contains(self, rect: Rect, col: u16, row: u16) -> bool {
        if rect.is_empty() {
            return false;
        }
        match self {
            Self::Exact => rect.contains(col, row),
            Self::DividerPerp(Axis::Horizontal) => {
                // Horizontal split draws a 1-col vertical divider at `rect.x`.
                row >= rect.y && row < rect.bottom() && col.abs_diff(rect.x) <= 1
            }
            Self::DividerPerp(Axis::Vertical) => {
                // Vertical split draws a 1-row horizontal divider at `rect.y`.
                col >= rect.x && col < rect.right() && row.abs_diff(rect.y) <= 1
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct ClickEntry {
    owner: HitOwner,
    layer: u8,
    rect: Rect,
    shape: HitShape,
    action: HitAction,
}

#[derive(Clone, Copy, Debug)]
struct WheelEntry {
    owner: HitOwner,
    layer: u8,
    rect: Rect,
    target: WheelTarget,
}

#[derive(Clone, Debug, Default)]
pub(in crate::tui) struct HitMap {
    clicks: Vec<ClickEntry>,
    wheels: Vec<WheelEntry>,
    current_owner: Option<(HitOwner, u8)>,
}

impl HitMap {
    pub fn clear(&mut self) {
        self.clicks.clear();
        self.wheels.clear();
        self.current_owner = None;
    }

    pub fn clear_owner(&mut self, owner: HitOwner) {
        self.clicks.retain(|e| e.owner != owner);
        self.wheels.retain(|e| e.owner != owner);
    }

    #[allow(dead_code)]
    pub fn clear_layer(&mut self, layer: u8) {
        self.clicks.retain(|e| e.layer != layer);
        self.wheels.retain(|e| e.layer != layer);
    }

    pub fn clear_dividers_and_tabs(&mut self) {
        self.clicks
            .retain(|e| !matches!(e.owner, HitOwner::Divider(_) | HitOwner::TabBar(_)));
        self.wheels
            .retain(|e| !matches!(e.owner, HitOwner::Divider(_) | HitOwner::TabBar(_)));
    }

    pub fn retain_panes(&mut self, mut keep: impl FnMut(PaneId) -> bool) {
        self.clicks.retain(|e| match e.owner {
            HitOwner::Pane(id) => keep(id),
            _ => true,
        });
        self.wheels.retain(|e| match e.owner {
            HitOwner::Pane(id) => keep(id),
            _ => true,
        });
    }

    /// Begin registering hitboxes for `owner` at `layer`, first removing any
    /// stale hitboxes previously registered by that owner.
    pub fn begin_owner(&mut self, owner: HitOwner, layer: u8) {
        self.clear_owner(owner);
        self.current_owner = Some((owner, layer));
    }

    pub fn end_owner(&mut self) {
        self.current_owner = None;
    }

    fn active_owner(&self) -> (HitOwner, u8) {
        self.current_owner
            .unwrap_or((HitOwner::Pane(PaneId::Transcript), LAYER_BASE))
    }

    pub fn push_click(&mut self, rect: Rect, action: HitAction) {
        if rect.is_empty() {
            return;
        }
        let (owner, layer) = self.active_owner();
        self.clicks.push(ClickEntry {
            owner,
            layer,
            rect,
            shape: HitShape::Exact,
            action,
        });
    }

    pub fn push_divider(&mut self, rect: Rect, axis: Axis, action: HitAction) {
        if rect.is_empty() {
            return;
        }
        let (owner, layer) = self.active_owner();
        self.clicks.push(ClickEntry {
            owner,
            layer,
            rect,
            shape: HitShape::DividerPerp(axis),
            action,
        });
    }

    pub fn push_wheel(&mut self, rect: Rect, target: WheelTarget) {
        if rect.is_empty() {
            return;
        }
        let (owner, layer) = self.active_owner();
        self.wheels.push(WheelEntry {
            owner,
            layer,
            rect,
            target,
        });
    }

    /// Resolve the winning click action at `(col, row)`.
    ///
    /// Highest `layer` wins first; within the same layer, higher `priority_tier`
    /// wins (so explicit buttons beat divider `±1 cell` tolerance, and dividers
    /// beat underlying pane background focus); within the same layer and tier,
    /// later-registered entries win (reverse Z-order).
    pub fn hit_click(&self, col: u16, row: u16) -> Option<HitAction> {
        let mut best: Option<(u8, u8, usize, HitAction)> = None;
        for (idx, entry) in self.clicks.iter().enumerate() {
            if !entry.shape.contains(entry.rect, col, row) {
                continue;
            }
            let key = (entry.layer, entry.action.priority_tier(), idx);
            if best.is_none_or(|(bl, bt, bi, _)| key > (bl, bt, bi)) {
                best = Some((key.0, key.1, key.2, entry.action));
            }
        }
        best.map(|(_, _, _, action)| action)
    }

    /// Resolve the winning wheel target at `(col, row)`.
    ///
    /// Highest `layer` wins first, then reverse insertion order.
    pub fn hit_wheel(&self, col: u16, row: u16) -> Option<WheelTarget> {
        let mut best: Option<(u8, usize, WheelTarget)> = None;
        for (idx, entry) in self.wheels.iter().enumerate() {
            if !entry.rect.contains(col, row) {
                continue;
            }
            let key = (entry.layer, idx);
            if best.is_none_or(|(bl, bi, _)| key > (bl, bi)) {
                best = Some((key.0, key.1, entry.target));
            }
        }
        best.map(|(_, _, target)| target)
    }

    /// Find the topmost `PaneId` whose `FocusPane` region contains `(col, row)`.
    #[allow(dead_code)]
    pub fn hit_pane(&self, col: u16, row: u16) -> Option<PaneId> {
        let mut best: Option<(u8, usize, PaneId)> = None;
        for (idx, entry) in self.clicks.iter().enumerate() {
            if let HitAction::FocusPane(pane) = entry.action {
                if entry.rect.contains(col, row) {
                    let key = (entry.layer, idx);
                    if best.is_none_or(|(bl, bi, _)| key > (bl, bi)) {
                        best = Some((key.0, key.1, pane));
                    }
                }
            }
        }
        best.map(|(_, _, pane)| pane)
    }

    #[cfg(test)]
    pub fn rect_for_action(&self, target: HitAction) -> Option<Rect> {
        self.clicks
            .iter()
            .rev()
            .find(|e| e.action == target)
            .map(|e| e.rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn divider_tolerance_wins_over_pane_background_but_loses_to_buttons() {
        let mut map = HitMap::default();
        map.begin_owner(HitOwner::Pane(PaneId::Transcript), LAYER_BASE);
        map.push_click(
            Rect::new(0, 0, 50, 20),
            HitAction::FocusPane(PaneId::Transcript),
        );
        map.end_owner();

        map.begin_owner(HitOwner::Pane(PaneId::Inspector), LAYER_BASE);
        map.push_click(
            Rect::new(51, 0, 50, 20),
            HitAction::FocusPane(PaneId::Inspector),
        );
        // Badge right next to the divider at x=51, y=19.
        map.push_click(
            Rect::new(51, 19, 10, 1),
            HitAction::InspectorBadge(BlockId(1), InspectorBadgeAction::ToggleFollow),
        );
        map.end_owner();

        map.begin_owner(HitOwner::Divider(DividerId(0)), LAYER_BASE);
        map.push_divider(
            Rect::new(50, 0, 1, 20),
            Axis::Horizontal,
            HitAction::ResizeSplitDivider(DividerId(0)),
        );
        map.end_owner();

        // Exact divider and ±1 cells hit the divider over pane backgrounds.
        for x in [49u16, 50, 51] {
            assert_eq!(
                map.hit_click(x, 5),
                Some(HitAction::ResizeSplitDivider(DividerId(0)))
            );
        }
        assert_eq!(
            map.hit_click(48, 5),
            Some(HitAction::FocusPane(PaneId::Transcript))
        );
        assert_eq!(
            map.hit_click(52, 5),
            Some(HitAction::FocusPane(PaneId::Inspector))
        );

        // At (51, 19), the InspectorBadge (tier 3) beats the divider ±1 tolerance (tier 2).
        assert_eq!(
            map.hit_click(51, 19),
            Some(HitAction::InspectorBadge(
                BlockId(1),
                InspectorBadgeAction::ToggleFollow
            ))
        );
    }

    #[test]
    fn vertical_divider_applies_plus_minus_one_row_tolerance() {
        let mut map = HitMap::default();
        map.begin_owner(HitOwner::Divider(DividerId(2)), LAYER_BASE);
        map.push_divider(
            Rect::new(0, 15, 80, 1),
            Axis::Vertical,
            HitAction::ResizeSplitDivider(DividerId(2)),
        );
        map.end_owner();

        for y in [14u16, 15, 16] {
            assert_eq!(
                map.hit_click(20, y),
                Some(HitAction::ResizeSplitDivider(DividerId(2)))
            );
        }
        assert_eq!(map.hit_click(20, 13), None);
        assert_eq!(map.hit_click(20, 17), None);
    }

    #[test]
    fn higher_layer_wins_and_owner_scoping_preserves_siblings() {
        let mut map = HitMap::default();
        map.begin_owner(HitOwner::Pane(PaneId::Transcript), LAYER_BASE);
        map.push_wheel(
            Rect::new(0, 0, 80, 20),
            WheelTarget::Pane(PaneId::Transcript),
        );
        map.push_click(
            Rect::new(0, 0, 80, 20),
            HitAction::FocusPane(PaneId::Transcript),
        );
        map.end_owner();

        map.begin_owner(HitOwner::Pane(PaneId::Hint), LAYER_BASE);
        map.push_click(Rect::new(30, 21, 20, 1), HitAction::ScrollToBottom);
        map.end_owner();

        // Layer 2 overlay shadows wheel & clicks inside its rect.
        map.begin_owner(HitOwner::Overlay, LAYER_OVERLAY);
        map.push_wheel(Rect::new(0, 0, 80, 24), WheelTarget::Overlay);
        map.end_owner();
        assert_eq!(map.hit_wheel(10, 10), Some(WheelTarget::Overlay));

        // Partial repaint of Composer only replaces Composer owner; Hint and Transcript survive.
        map.begin_owner(HitOwner::Pane(PaneId::Composer), LAYER_BASE);
        map.push_click(
            Rect::new(0, 22, 80, 1),
            HitAction::FocusPane(PaneId::Composer),
        );
        map.end_owner();
        assert_eq!(map.hit_click(35, 21), Some(HitAction::ScrollToBottom));

        // Closing overlay restores underlying wheel target.
        map.clear_owner(HitOwner::Overlay);
        assert_eq!(
            map.hit_wheel(10, 10),
            Some(WheelTarget::Pane(PaneId::Transcript))
        );
    }
}
