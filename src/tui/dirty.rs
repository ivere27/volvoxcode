//! Zero-dependency hierarchical dirty bitmask for event-driven TUI rendering.
//!
//! Shell chrome bands use dedicated bits so hot paths (such as typing in the
//! composer) skip workspace work completely. Workspace panes share a single
//! `WORKSPACE` bit and rely on per-pane `PaintKey(u64)` memoization so adding
//! new workspace panes never requires expanding `DirtyFlags`.

use super::layout::PaneId;
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct DirtyFlags(u16);

impl DirtyFlags {
    pub const NONE: Self = Self(0);
    /// Terminal resize, split/tab/zoom toggle, or BottomDock row count change.
    pub const LAYOUT: Self = Self(1 << 0);
    pub const TOP_BAR: Self = Self(1 << 1);
    /// Approval prompts, scroll-to-bottom badge, selection/clipboard notices.
    pub const HINT: Self = Self(1 << 2);
    /// Key input and cursor movement (isolated typing hot path).
    pub const COMPOSER: Self = Self(1 << 3);
    /// `@` mention list, selection, and loading indicator.
    pub const COMPLETION: Self = Self(1 << 4);
    /// Subagent status rows and spinners.
    pub const SUBAGENTS: Self = Self(1 << 5);
    /// Daemon health, model, usage, and elapsed timer.
    pub const FOOTER: Self = Self(1 << 6);
    /// All panes inside the Workspace split/tab tree (per-pane skipping via `PaintKey`).
    pub const WORKSPACE: Self = Self(1 << 7);
    /// Layer 1 anchored popups / corner toasts.
    #[allow(dead_code)]
    pub const POPUP: Self = Self(1 << 8);
    /// Layer 2 modal overlays.
    pub const OVERLAY: Self = Self(1 << 9);
    /// Initial frame, resize, or theme switch requiring full clear + prev invalidation.
    pub const FULL_CLEAR: Self = Self(1 << 10);
    pub const ALL: Self = Self(0x07FF);

    #[allow(dead_code)]
    #[inline]
    pub const fn bits(self) -> u16 {
        self.0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[allow(dead_code)]
    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[allow(dead_code)]
    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[inline]
    pub fn clear(&mut self) {
        self.0 = 0;
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn for_pane(pane: PaneId) -> Self {
        match pane {
            PaneId::TopBar => Self::TOP_BAR,
            PaneId::Hint => Self::HINT,
            PaneId::Composer => Self::COMPOSER,
            PaneId::Completion => Self::COMPLETION,
            PaneId::Subagents => Self::SUBAGENTS,
            PaneId::Footer => Self::FOOTER,
            PaneId::Transcript | PaneId::Inspector | PaneId::Drawer | PaneId::SideTab(_) => {
                Self::WORKSPACE
            }
        }
    }
}

impl BitOr for DirtyFlags {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for DirtyFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for DirtyFlags {
    type Output = Self;

    #[inline]
    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for DirtyFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for DirtyFlags {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self((!self.0) & Self::ALL.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitmask_operations_and_pane_mapping_behave_predictably() {
        let mut flags = DirtyFlags::NONE;
        assert!(flags.is_empty());

        flags |= DirtyFlags::COMPOSER;
        assert!(flags.contains(DirtyFlags::COMPOSER));
        assert!(!flags.intersects(DirtyFlags::WORKSPACE));
        assert!(!flags.intersects(DirtyFlags::FOOTER));

        flags.insert(DirtyFlags::HINT | DirtyFlags::FOOTER);
        assert!(flags.contains(DirtyFlags::HINT | DirtyFlags::FOOTER));
        flags.remove(DirtyFlags::HINT);
        assert!(!flags.contains(DirtyFlags::HINT));
        assert!(flags.contains(DirtyFlags::COMPOSER | DirtyFlags::FOOTER));

        assert_eq!(DirtyFlags::for_pane(PaneId::Composer), DirtyFlags::COMPOSER);
        assert_eq!(
            DirtyFlags::for_pane(PaneId::Transcript),
            DirtyFlags::WORKSPACE
        );
        assert_eq!(
            DirtyFlags::for_pane(PaneId::SideTab(3)),
            DirtyFlags::WORKSPACE
        );
        assert_eq!(DirtyFlags::for_pane(PaneId::Drawer), DirtyFlags::WORKSPACE);

        assert_eq!(!DirtyFlags::NONE, DirtyFlags::ALL);
        assert_eq!(!DirtyFlags::ALL, DirtyFlags::NONE);
        flags.clear();
        assert!(flags.is_empty());
    }
}
