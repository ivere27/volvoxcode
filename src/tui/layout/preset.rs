//! Composable workspace split presets and bidirectional `InspectorConfig`
//! <-> `SplitSize::Ratio` mapping (preserving `tui.json` compatibility).

use super::{
    Axis, CollapsePolicy, DividerHitbox, DividerId, InspectorConfig, InspectorMode, PaneId, Rect,
    SplitNode, SplitSize, TabGroupId, INSPECTOR_MAX_WIDTH_PCT, INSPECTOR_MIN_LEFT_COLS,
    INSPECTOR_MIN_RIGHT_COLS, INSPECTOR_MIN_WIDTH_PCT,
};

pub(in crate::tui) const DIVIDER_SIDE_INSPECTOR: DividerId = DividerId(1);
#[allow(dead_code)]
pub(in crate::tui) const DIVIDER_DRAWER: DividerId = DividerId(2);
#[allow(dead_code)]
pub(in crate::tui) const TAB_GROUP_SIDE: TabGroupId = TabGroupId(1);

/// Minimum first-pane permille when right Inspector is at max `70%` (`100 - 70 = 30%` -> `300`).
pub(in crate::tui) const INSPECTOR_MIN_LEFT_PERMILLE: u16 =
    (100 - INSPECTOR_MAX_WIDTH_PCT as u16) * 10;
/// Maximum first-pane permille when right Inspector is at min `35%` (`100 - 35 = 65%` -> `650`).
pub(in crate::tui) const INSPECTOR_MAX_LEFT_PERMILLE: u16 =
    (100 - INSPECTOR_MIN_WIDTH_PCT as u16) * 10;

/// Map `InspectorConfig.width_pct` (right pane `35..=70%`) to first-child
/// `SplitSize::Ratio` permille (`300..=650`).
#[inline]
pub(in crate::tui) fn inspector_width_pct_to_permille(width_pct: u8) -> u16 {
    let right_pct = width_pct.clamp(INSPECTOR_MIN_WIDTH_PCT, INSPECTOR_MAX_WIDTH_PCT);
    u16::from(100 - right_pct) * 10
}

/// Map first-child `SplitSize::Ratio` permille (`300..=650`) back to
/// `InspectorConfig.width_pct` (`35..=70%`).
#[inline]
pub(in crate::tui) fn permille_to_inspector_width_pct(permille: u16) -> u8 {
    let clamped = permille.clamp(INSPECTOR_MIN_LEFT_PERMILLE, INSPECTOR_MAX_LEFT_PERMILLE);
    let right_pct = (1000 - clamped + 5) / 10;
    (right_pct as u8).clamp(INSPECTOR_MIN_WIDTH_PCT, INSPECTOR_MAX_WIDTH_PCT)
}

/// Single workspace pane preset.
pub(in crate::tui) fn single(pane: PaneId) -> SplitNode {
    SplitNode::Leaf {
        id: pane,
        min_w: INSPECTOR_MIN_LEFT_COLS,
        min_h: 2,
    }
}

/// Build the Workspace `SplitNode` for `InspectorMode::{Inline, Side, Off}`.
///
/// - `Off` / `Inline` / `!has_tool_blocks`: `Leaf(Transcript)`
/// - `Side` with tool blocks: horizontal `Split(Transcript, Inspector)` with
///   `CollapsePolicy::KeepFirst` below `config.min_split_width`.
pub(in crate::tui) fn side_inspector(config: &InspectorConfig, has_tool_blocks: bool) -> SplitNode {
    let cfg = config.normalized();
    if cfg.mode != InspectorMode::Side || !has_tool_blocks {
        return single(PaneId::Transcript);
    }
    SplitNode::Split {
        id: DIVIDER_SIDE_INSPECTOR,
        axis: Axis::Horizontal,
        size: SplitSize::Ratio {
            permille: inspector_width_pct_to_permille(cfg.width_pct),
            min: INSPECTOR_MIN_LEFT_PERMILLE,
            max: INSPECTOR_MAX_LEFT_PERMILLE,
        },
        min_split_len: cfg.min_split_width,
        first: Box::new(SplitNode::Leaf {
            id: PaneId::Transcript,
            min_w: INSPECTOR_MIN_LEFT_COLS,
            min_h: 2,
        }),
        second: Box::new(SplitNode::Leaf {
            id: PaneId::Inspector,
            min_w: INSPECTOR_MIN_RIGHT_COLS,
            min_h: 2,
        }),
        collapse: CollapsePolicy::KeepFirst,
    }
}

/// Build a horizontal split pairing `Transcript` on the left with a tabbed side
/// pane on the right (automatically omits the tab header when `tabs.len() <= 1`).
#[allow(dead_code)]
pub(in crate::tui) fn tabbed_side(
    tabs: Vec<PaneId>,
    active: usize,
    config: &InspectorConfig,
) -> SplitNode {
    if tabs.is_empty() {
        return single(PaneId::Transcript);
    }
    let cfg = config.normalized();
    SplitNode::Split {
        id: DIVIDER_SIDE_INSPECTOR,
        axis: Axis::Horizontal,
        size: SplitSize::Ratio {
            permille: inspector_width_pct_to_permille(cfg.width_pct),
            min: INSPECTOR_MIN_LEFT_PERMILLE,
            max: INSPECTOR_MAX_LEFT_PERMILLE,
        },
        min_split_len: cfg.min_split_width,
        first: Box::new(SplitNode::Leaf {
            id: PaneId::Transcript,
            min_w: INSPECTOR_MIN_LEFT_COLS,
            min_h: 2,
        }),
        second: Box::new(SplitNode::Tabs {
            id: TAB_GROUP_SIDE,
            tabs,
            active,
            min_w: INSPECTOR_MIN_RIGHT_COLS,
            min_h: 2,
        }),
        collapse: CollapsePolicy::KeepFirst,
    }
}

/// Stack a fixed-height bottom drawer (e.g. `/btw`) underneath `base`.
#[allow(dead_code)]
pub(in crate::tui) fn with_fixed_drawer(
    base: SplitNode,
    drawer_height: u16,
    min_h: u16,
    max_h: u16,
) -> SplitNode {
    let min_h = min_h.max(2);
    let max_h = max_h.max(min_h);
    SplitNode::Split {
        id: DIVIDER_DRAWER,
        axis: Axis::Vertical,
        size: SplitSize::FixedSecond {
            len: drawer_height.clamp(min_h, max_h),
            min: min_h,
            max: max_h,
        },
        min_split_len: min_h.saturating_add(5),
        first: Box::new(base),
        second: Box::new(SplitNode::Leaf {
            id: PaneId::Drawer,
            min_w: 20,
            min_h,
        }),
        collapse: CollapsePolicy::KeepFirst,
    }
}

/// Compute `(left_rect, divider_rect, right_rect)` for `InspectorMode::Inline`
/// sub-splitting a visible `ToolBlock` row range inside `Transcript::paint()`.
pub(in crate::tui) fn inline_split_rects(
    area: Rect,
    config: &InspectorConfig,
) -> Option<(Rect, Rect, Rect)> {
    let cfg = config.normalized();
    if cfg.mode == InspectorMode::Off || area.is_empty() {
        return None;
    }
    let min_total = cfg
        .min_split_width
        .max(INSPECTOR_MIN_LEFT_COLS + 1 + INSPECTOR_MIN_RIGHT_COLS);
    if area.w < min_total {
        return None;
    }
    let usable = area.w - 1;
    let permille = inspector_width_pct_to_permille(cfg.width_pct);
    let desired_left = ((u32::from(usable) * u32::from(permille) + 500) / 1000) as u16;
    let max_left = usable.saturating_sub(INSPECTOR_MIN_RIGHT_COLS);
    let left_w = desired_left.clamp(INSPECTOR_MIN_LEFT_COLS, max_left);
    let right_w = usable - left_w;
    Some((
        Rect::new(area.x, area.y, left_w, area.h),
        Rect::new(area.x + left_w, area.y, 1, area.h),
        Rect::new(area.x + left_w + 1, area.y, right_w, area.h),
    ))
}

/// Unified divider drag math supporting `Ratio`, `FixedFirst`, and `FixedSecond`.
pub(in crate::tui) fn compute_drag_split_size(
    hitbox: DividerHitbox,
    col: u16,
    row: u16,
) -> SplitSize {
    let (origin, total, cursor) = match hitbox.axis {
        Axis::Horizontal => (hitbox.parent_rect.x, hitbox.parent_rect.w, col),
        Axis::Vertical => (hitbox.parent_rect.y, hitbox.parent_rect.h, row),
    };
    let usable = total.saturating_sub(1).max(1);
    let rel = cursor.saturating_sub(origin).min(usable);
    match hitbox.size {
        SplitSize::Ratio { min, max, .. } => {
            let lo = min.min(max).min(1000);
            let hi = max.max(min).min(1000);
            let permille =
                ((u32::from(rel) * 1000 + u32::from(usable) / 2) / u32::from(usable)) as u16;
            SplitSize::Ratio {
                permille: permille.clamp(lo, hi),
                min,
                max,
            }
        }
        SplitSize::FixedFirst { min, max, .. } => {
            let lo = min.min(max);
            let hi = max.max(min);
            SplitSize::FixedFirst {
                len: rel.clamp(lo, hi),
                min,
                max,
            }
        }
        SplitSize::FixedSecond { min, max, .. } => {
            let lo = min.min(max);
            let hi = max.max(min);
            let second_len = usable.saturating_sub(rel);
            SplitSize::FixedSecond {
                len: second_len.clamp(lo, hi),
                min,
                max,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::layout::{solve, BottomDockSpec};

    #[test]
    fn inspector_width_pct_roundtrips_with_ratio_permille() {
        for pct in INSPECTOR_MIN_WIDTH_PCT..=INSPECTOR_MAX_WIDTH_PCT {
            let permille = inspector_width_pct_to_permille(pct);
            assert!((INSPECTOR_MIN_LEFT_PERMILLE..=INSPECTOR_MAX_LEFT_PERMILLE).contains(&permille));
            assert_eq!(permille_to_inspector_width_pct(permille), pct);
        }
        // Clamped extremes.
        assert_eq!(inspector_width_pct_to_permille(0), 650);
        assert_eq!(inspector_width_pct_to_permille(100), 300);
        assert_eq!(permille_to_inspector_width_pct(0), 70);
        assert_eq!(permille_to_inspector_width_pct(1000), 35);
    }

    #[test]
    fn side_inspector_and_inline_split_respect_min_split_width_and_mode() {
        let mut cfg = InspectorConfig::default();
        assert_eq!(cfg.mode, InspectorMode::Inline);
        // Inline top-level tree is always single Transcript leaf.
        let inline_tree = side_inspector(&cfg, true);
        let inline_solved = solve(120, 26, BottomDockSpec::default(), &inline_tree, None).unwrap();
        assert!(inline_solved.pane(PaneId::Inspector).is_none());
        assert!(inline_solved.dividers.is_empty());

        // Inline sub-rect splits at >= 100 and returns None below 100.
        assert!(inline_split_rects(Rect::new(0, 2, 99, 8), &cfg).is_none());
        let (l, d, r) = inline_split_rects(Rect::new(0, 2, 120, 8), &cfg).unwrap();
        assert_eq!(l.x, 0);
        assert_eq!(d.x, l.right());
        assert_eq!(d.w, 1);
        assert_eq!(r.x, d.right());
        assert_eq!(r.right(), 120);
        assert!(l.w >= INSPECTOR_MIN_LEFT_COLS);
        assert!(r.w >= INSPECTOR_MIN_RIGHT_COLS);

        // Side mode with 0 tool blocks keeps full Transcript width.
        cfg.mode = InspectorMode::Side;
        let side_empty = side_inspector(&cfg, false);
        let s_empty = solve(120, 26, BottomDockSpec::default(), &side_empty, None).unwrap();
        assert!(s_empty.pane(PaneId::Inspector).is_none());

        // Side mode with tool blocks splits cleanly at >= 100 and collapses to Transcript below 100.
        let side_active = side_inspector(&cfg, true);
        let s_wide = solve(120, 26, BottomDockSpec::default(), &side_active, None).unwrap();
        let tr = s_wide.pane(PaneId::Transcript).unwrap();
        let insp = s_wide.pane(PaneId::Inspector).unwrap();
        let div = s_wide.divider(DIVIDER_SIDE_INSPECTOR).unwrap();
        assert_eq!(tr.right(), div.rect.x);
        assert_eq!(div.rect.right(), insp.x);
        assert_eq!(insp.right(), 120);

        let s_narrow = solve(99, 26, BottomDockSpec::default(), &side_active, None).unwrap();
        assert!(s_narrow.pane(PaneId::Inspector).is_none());
        assert_eq!(s_narrow.pane(PaneId::Transcript), Some(s_narrow.workspace));
    }

    #[test]
    fn drag_split_size_handles_ratio_fixed_first_and_fixed_second() {
        let ratio_hb = DividerHitbox {
            id: DIVIDER_SIDE_INSPECTOR,
            axis: Axis::Horizontal,
            rect: Rect::new(45, 0, 1, 20),
            parent_rect: Rect::new(0, 0, 101, 20),
            size: SplitSize::Ratio {
                permille: 450,
                min: 300,
                max: 650,
            },
        };
        assert_eq!(
            compute_drag_split_size(ratio_hb, 60, 5),
            SplitSize::Ratio {
                permille: 600,
                min: 300,
                max: 650,
            }
        );
        // Dragging beyond bounds clamps cleanly.
        assert_eq!(
            compute_drag_split_size(ratio_hb, 10, 5),
            SplitSize::Ratio {
                permille: 300,
                min: 300,
                max: 650,
            }
        );

        let fixed_first_hb = DividerHitbox {
            id: DividerId(3),
            axis: Axis::Horizontal,
            rect: Rect::new(28, 0, 1, 20),
            parent_rect: Rect::new(0, 0, 120, 20),
            size: SplitSize::FixedFirst {
                len: 28,
                min: 18,
                max: 40,
            },
        };
        assert_eq!(
            compute_drag_split_size(fixed_first_hb, 34, 5),
            SplitSize::FixedFirst {
                len: 34,
                min: 18,
                max: 40,
            }
        );

        let fixed_second_hb = DividerHitbox {
            id: DIVIDER_DRAWER,
            axis: Axis::Vertical,
            rect: Rect::new(0, 19, 100, 1),
            parent_rect: Rect::new(0, 0, 100, 30),
            size: SplitSize::FixedSecond {
                len: 10,
                min: 4,
                max: 16,
            },
        };
        // usable = 29, dragging divider to row 17 -> second_len = 29 - 17 = 12.
        assert_eq!(
            compute_drag_split_size(fixed_second_hb, 10, 17),
            SplitSize::FixedSecond {
                len: 12,
                min: 4,
                max: 16,
            }
        );
    }
}
