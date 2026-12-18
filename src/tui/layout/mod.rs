//! Pure-geometry TUI layout solver: 3-layer shell chrome, `BottomDock`
//! priority height solver, recursive `SplitNode` (Leaf / Tabs / Split) tree,
//! generalized `zoomed_pane`, and declarative Layer 1/2 `Placement` rules.

pub(in crate::tui) mod preset;

pub(in crate::tui) const INSPECTOR_MIN_WIDTH_PCT: u8 = 35;
pub(in crate::tui) const INSPECTOR_MAX_WIDTH_PCT: u8 = 70;
pub(in crate::tui) const INSPECTOR_MIN_LEFT_COLS: u16 = 28;
pub(in crate::tui) const INSPECTOR_MIN_RIGHT_COLS: u16 = 44;

/// Screen-space rectangle (0-based cell coordinates).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(in crate::tui) struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    #[inline]
    pub const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    #[inline]
    pub const fn right(self) -> u16 {
        self.x.saturating_add(self.w)
    }

    #[inline]
    pub const fn bottom(self) -> u16 {
        self.y.saturating_add(self.h)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }

    #[allow(dead_code)]
    #[inline]
    pub const fn area(self) -> u32 {
        (self.w as u32) * (self.h as u32)
    }

    #[inline]
    pub const fn contains(self, col: u16, row: u16) -> bool {
        col >= self.x && col < self.right() && row >= self.y && row < self.bottom()
    }

    #[inline]
    pub fn intersect(self, other: Self) -> Self {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = self.right().min(other.right());
        let y1 = self.bottom().min(other.bottom());
        if x1 <= x0 || y1 <= y0 {
            Self::default()
        } else {
            Self {
                x: x0,
                y: y0,
                w: x1 - x0,
                h: y1 - y0,
            }
        }
    }

    #[inline]
    pub fn intersects(self, other: Self) -> bool {
        !self.intersect(other).is_empty()
    }
}

/// Lightweight identifier for every independent TUI pane (`Copy`, 2 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(in crate::tui) enum PaneId {
    // Shell Chrome / BottomDock
    TopBar,
    Hint,
    Composer,
    /// `@` mention docked slot (fixed directly below Composer).
    Completion,
    Subagents,
    Footer,
    // Workspace Area (SplitNode Leaf / Tabs)
    Transcript,
    /// Side-docked or zoomed Tool Inspector.
    Inspector,
    /// Future bottom drawer slot (e.g. `/btw`).
    Drawer,
    /// Future side-tab extension slots (e.g. `/artifact`, file preview, diff).
    SideTab(u8),
}

impl PaneId {
    #[inline]
    pub const fn is_workspace(self) -> bool {
        matches!(
            self,
            Self::Transcript | Self::Inspector | Self::Drawer | Self::SideTab(_)
        )
    }

    pub const fn tab_label(self) -> &'static str {
        match self {
            Self::Transcript => "Transcript",
            Self::Inspector => "Inspector",
            Self::Drawer => "Drawer",
            Self::SideTab(0) => "Artifact",
            Self::SideTab(1) => "File",
            Self::SideTab(_) => "Tab",
            Self::TopBar => "Top",
            Self::Hint => "Hint",
            Self::Composer => "Composer",
            Self::Completion => "Completion",
            Self::Subagents => "Subagents",
            Self::Footer => "Footer",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum Axis {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) struct DividerId(pub u16);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(in crate::tui) struct TabGroupId(pub u16);

/// Split sizing policy supporting both proportional (`Ratio`) and fixed cell
/// counts (`FixedFirst` / `FixedSecond`). Integer-based for exact `Eq` and
/// deterministic solving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SplitSize {
    /// First child proportion in permille (`0..=1000`).
    Ratio { permille: u16, min: u16, max: u16 },
    /// Fixed cell count for the first child (e.g. 28-col left tree).
    #[allow(dead_code)]
    FixedFirst { len: u16, min: u16, max: u16 },
    /// Fixed cell count for the second child (e.g. 8-row bottom drawer).
    FixedSecond { len: u16, min: u16, max: u16 },
}

/// Fallback behavior when available space falls below a split node's threshold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum CollapsePolicy {
    KeepFirst,
    #[allow(dead_code)]
    KeepSecond,
    #[allow(dead_code)]
    ShrinkBoth,
}

/// Recursive binary split and tab container tree for the Workspace Area.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum SplitNode {
    Leaf {
        id: PaneId,
        min_w: u16,
        min_h: u16,
    },
    /// Multi-tab container sharing a single workspace slot.
    /// Automatically omits the 1-row tab header when `tabs.len() <= 1`.
    #[allow(dead_code)]
    Tabs {
        id: TabGroupId,
        tabs: Vec<PaneId>,
        active: usize,
        min_w: u16,
        min_h: u16,
    },
    Split {
        id: DividerId,
        axis: Axis,
        size: SplitSize,
        /// Minimum parent length along `axis` required to keep the split expanded.
        /// Effective threshold = `max(min_split_len, first.collapsed_min + 1 + second.collapsed_min)`.
        min_split_len: u16,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
        collapse: CollapsePolicy,
    },
}

impl SplitNode {
    /// Minimum size along `axis` after applying collapse rules.
    pub fn collapsed_min_size(&self, axis: Axis) -> u16 {
        match self {
            Self::Leaf { min_w, min_h, .. } => match axis {
                Axis::Horizontal => (*min_w).max(1),
                Axis::Vertical => (*min_h).max(1),
            },
            Self::Tabs {
                tabs, min_w, min_h, ..
            } => match axis {
                Axis::Horizontal => (*min_w).max(1),
                Axis::Vertical => {
                    let tab_bar = u16::from(tabs.len() >= 2);
                    (*min_h).max(1 + tab_bar)
                }
            },
            Self::Split {
                axis: node_axis,
                first,
                second,
                collapse,
                ..
            } => {
                if first.is_effectively_empty() && !second.is_effectively_empty() {
                    return second.collapsed_min_size(axis);
                }
                if second.is_effectively_empty() && !first.is_effectively_empty() {
                    return first.collapsed_min_size(axis);
                }
                if *node_axis == axis {
                    match collapse {
                        CollapsePolicy::KeepFirst => first.collapsed_min_size(axis),
                        CollapsePolicy::KeepSecond => second.collapsed_min_size(axis),
                        CollapsePolicy::ShrinkBoth => 1,
                    }
                } else {
                    match collapse {
                        CollapsePolicy::KeepFirst => first.collapsed_min_size(axis),
                        CollapsePolicy::KeepSecond => second.collapsed_min_size(axis),
                        CollapsePolicy::ShrinkBoth => first
                            .collapsed_min_size(axis)
                            .max(second.collapsed_min_size(axis)),
                    }
                }
            }
        }
    }

    fn is_effectively_empty(&self) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Tabs { tabs, .. } => tabs.is_empty(),
            Self::Split { first, second, .. } => {
                first.is_effectively_empty() && second.is_effectively_empty()
            }
        }
    }

    /// Minimum length along `axis` required for a `Split` node to remain expanded.
    #[allow(dead_code)]
    pub fn expanded_min_size(&self, axis: Axis) -> u16 {
        match self {
            Self::Split {
                min_split_len,
                first,
                second,
                ..
            } => {
                let children = first
                    .collapsed_min_size(axis)
                    .saturating_add(1)
                    .saturating_add(second.collapsed_min_size(axis));
                (*min_split_len).max(children)
            }
            _ => self.collapsed_min_size(axis),
        }
    }

    /// Update the `SplitSize` of the divider matching `target_id` in-place.
    pub fn update_divider_size(&mut self, target_id: DividerId, new_size: SplitSize) -> bool {
        match self {
            Self::Split {
                id,
                size,
                first,
                second,
                ..
            } => {
                if *id == target_id {
                    if *size != new_size {
                        *size = new_size;
                        return true;
                    }
                    return false;
                }
                first.update_divider_size(target_id, new_size)
                    || second.update_divider_size(target_id, new_size)
            }
            Self::Leaf { .. } | Self::Tabs { .. } => false,
        }
    }

    /// Switch the active tab index of the `Tabs` group matching `target_id`.
    pub fn set_active_tab(&mut self, target_id: TabGroupId, index: usize) -> bool {
        match self {
            Self::Tabs {
                id, tabs, active, ..
            } => {
                if *id == target_id && !tabs.is_empty() {
                    let clamped = index.min(tabs.len() - 1);
                    if *active != clamped {
                        *active = clamped;
                        return true;
                    }
                }
                false
            }
            Self::Split { first, second, .. } => {
                first.set_active_tab(target_id, index) || second.set_active_tab(target_id, index)
            }
            Self::Leaf { .. } => false,
        }
    }
}

/// Anchor corner for Layer 1 floating toasts inside the workspace bounds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[allow(dead_code)]
pub(in crate::tui) enum Corner {
    #[default]
    TopRight,
    BottomRight,
    TopLeft,
    BottomLeft,
}

/// Declarative Layer 1/2 popup and modal placement rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(in crate::tui) enum Placement {
    BottomAnchored {
        max_h: u16,
    },
    CenterModal {
        w_pct: u8,
        h_pct: u8,
        min_w: u16,
        min_h: u16,
    },
    Anchored {
        anchor: Rect,
        prefer_below: bool,
        w: u16,
        h: u16,
    },
    CornerToast {
        corner: Corner,
        w: u16,
        h: u16,
    },
    WorkspaceFull,
}

/// Persisted Tool Inspector mode (`preferences.json` / `tui.json` compatible).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectorMode {
    #[default]
    Inline,
    Side,
    Off,
}

impl InspectorMode {
    pub(in crate::tui) fn label(self) -> &'static str {
        match self {
            Self::Inline => "Inline",
            Self::Side => "Side",
            Self::Off => "Off",
        }
    }

    pub(in crate::tui) fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Inline, true) | (Self::Off, false) => Self::Side,
            (Self::Side, true) | (Self::Inline, false) => Self::Off,
            (Self::Off, true) | (Self::Side, false) => Self::Inline,
        }
    }
}

/// Persisted post-turn tool-block fold policy (`tui.json` compatible).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterTurnPolicy {
    #[default]
    Fit,
    Collapse,
    Keep,
}

impl AfterTurnPolicy {
    pub(in crate::tui) fn label(self) -> &'static str {
        match self {
            Self::Fit => "Fit",
            Self::Collapse => "Collapse",
            Self::Keep => "Keep",
        }
    }

    pub(in crate::tui) fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Fit, true) | (Self::Keep, false) => Self::Collapse,
            (Self::Collapse, true) | (Self::Fit, false) => Self::Keep,
            (Self::Keep, true) | (Self::Collapse, false) => Self::Fit,
        }
    }
}

/// Persisted Tool Inspector user preferences (`width_pct: 35..=70`, `min_split_width: 100`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InspectorConfig {
    pub mode: InspectorMode,
    pub width_pct: u8,
    pub after_turn: AfterTurnPolicy,
    pub follow: bool,
    pub min_split_width: u16,
}

impl Default for InspectorConfig {
    fn default() -> Self {
        Self {
            mode: InspectorMode::Inline,
            width_pct: 55,
            after_turn: AfterTurnPolicy::Fit,
            follow: true,
            min_split_width: 100,
        }
    }
}

impl InspectorConfig {
    pub fn normalized(mut self) -> Self {
        self.width_pct = self
            .width_pct
            .clamp(INSPECTOR_MIN_WIDTH_PCT, INSPECTOR_MAX_WIDTH_PCT);
        let floor = INSPECTOR_MIN_LEFT_COLS + 1 + INSPECTOR_MIN_RIGHT_COLS;
        self.min_split_width = self.min_split_width.clamp(floor, 400);
        self
    }

    pub(in crate::tui) fn summary(&self) -> String {
        format!(
            "{} · {}% · after-turn {} · {}",
            self.mode.label().to_ascii_lowercase(),
            self.width_pct,
            self.after_turn.label().to_ascii_lowercase(),
            if self.follow { "follow" } else { "manual" }
        )
    }
}

/// Inputs for the shell chrome + `BottomDock` vertical height solver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct BottomDockSpec {
    pub show_top_bar: bool,
    pub show_hint: bool,
    pub show_footer: bool,
    pub min_workspace_rows: u16,
    pub editor_rows: u16,
    pub max_composer_rows: u16,
    pub completion_rows: u16,
    pub max_completion_rows: u16,
    pub subagent_count: u16,
    pub max_subagent_rows: u16,
}

impl Default for BottomDockSpec {
    fn default() -> Self {
        Self {
            show_top_bar: false,
            show_hint: true,
            show_footer: true,
            min_workspace_rows: 2,
            editor_rows: 1,
            max_composer_rows: 5,
            completion_rows: 0,
            max_completion_rows: super::mentions::POPUP_ROWS as u16,
            subagent_count: 0,
            max_subagent_rows: 8,
        }
    }
}

/// Persistent + runtime workspace layout configuration owned by `State`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct LayoutState {
    pub show_top_bar: bool,
    pub show_hint: bool,
    pub show_footer: bool,
    pub min_workspace_rows: u16,
    pub max_composer_rows: u16,
    pub max_completion_rows: u16,
    pub max_subagent_rows: u16,
    pub inspector: InspectorConfig,
    pub zoomed_pane: Option<PaneId>,
    /// Optional explicit workspace split/tab tree (e.g. `TabbedSide`, `Drawer`).
    /// When `None`, `preset::side_inspector(&self.inspector, has_any_tools)` is solved.
    pub custom_workspace: Option<SplitNode>,
    pub layout_rev: u64,
}

impl Default for LayoutState {
    fn default() -> Self {
        Self {
            show_top_bar: false,
            show_hint: true,
            show_footer: true,
            min_workspace_rows: 2,
            max_composer_rows: 5,
            max_completion_rows: super::mentions::POPUP_ROWS as u16,
            max_subagent_rows: 8,
            inspector: InspectorConfig::default(),
            zoomed_pane: None,
            custom_workspace: None,
            layout_rev: 0,
        }
    }
}

impl LayoutState {
    #[inline]
    pub fn bump_rev(&mut self) {
        self.layout_rev = self.layout_rev.wrapping_add(1);
    }

    pub fn dock_spec(
        &self,
        editor_rows: u16,
        completion_rows: u16,
        subagent_count: u16,
    ) -> BottomDockSpec {
        BottomDockSpec {
            show_top_bar: self.show_top_bar,
            show_hint: self.show_hint,
            show_footer: self.show_footer,
            min_workspace_rows: self.min_workspace_rows,
            editor_rows,
            max_composer_rows: self.max_composer_rows,
            completion_rows,
            max_completion_rows: self.max_completion_rows,
            subagent_count,
            max_subagent_rows: self.max_subagent_rows,
        }
    }

    pub fn workspace_tree(&self, has_any_tools: bool) -> SplitNode {
        if let Some(custom) = &self.custom_workspace {
            custom.clone()
        } else {
            preset::side_inspector(&self.inspector, has_any_tools)
        }
    }

    #[allow(dead_code)]
    pub fn set_custom_workspace(&mut self, tree: Option<SplitNode>) {
        self.custom_workspace = tree;
        self.bump_rev();
    }

    pub fn select_tab(&mut self, id: TabGroupId, index: usize) -> bool {
        if let Some(tree) = self.custom_workspace.as_mut() {
            if tree.set_active_tab(id, index) {
                self.bump_rev();
                return true;
            }
        }
        false
    }

    pub fn update_divider(&mut self, id: DividerId, new_size: SplitSize) -> bool {
        let mut changed = false;
        if let Some(tree) = self.custom_workspace.as_mut() {
            changed |= tree.update_divider_size(id, new_size);
        }
        if id == preset::DIVIDER_SIDE_INSPECTOR {
            if let SplitSize::Ratio { permille, .. } = new_size {
                let pct = preset::permille_to_inspector_width_pct(permille);
                if self.inspector.width_pct != pct {
                    self.inspector.width_pct = pct;
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_rev();
        }
        changed
    }

    #[cfg(test)]
    pub fn subagent_rows(&self, height: usize, count: usize) -> u16 {
        let h = height.min(usize::from(u16::MAX)) as u16;
        let fixed_chrome =
            u16::from(self.show_top_bar) + u16::from(self.show_hint) + u16::from(self.show_footer);
        let min_composer = 1u16.min(h.saturating_sub(fixed_chrome));
        let reserved_ws = self
            .min_workspace_rows
            .max(1)
            .min(h.saturating_sub(fixed_chrome + min_composer));
        let flex = h.saturating_sub(fixed_chrome + min_composer + reserved_ws);
        (count.min(usize::from(u16::MAX)) as u16)
            .min(self.max_subagent_rows)
            .min(flex)
    }
}

/// Top 1-row header region for a `SplitNode::Tabs` container with `>= 2` tabs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct TabBarLayout {
    pub id: TabGroupId,
    pub rect: Rect,
    pub tabs: Vec<PaneId>,
    pub active: usize,
}

/// Visual and hit-testing geometry of a top-level workspace split divider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) struct DividerHitbox {
    pub id: DividerId,
    pub axis: Axis,
    /// 1-col (`Horizontal`) or 1-row (`Vertical`) visual divider rect.
    pub rect: Rect,
    /// Enclosing split area used to compute updated `Ratio` or `Fixed` lengths on drag.
    pub parent_rect: Rect,
    pub size: SplitSize,
}

/// Pure-geometry result of `layout::solve`. Contains no cursor state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct SolvedLayout {
    pub screen: Rect,
    pub workspace: Rect,
    pub zoomed: Option<PaneId>,
    pub panes: Vec<(PaneId, Rect)>,
    pub tab_bars: Vec<TabBarLayout>,
    pub dividers: Vec<DividerHitbox>,
}

impl SolvedLayout {
    #[inline]
    pub fn pane(&self, id: PaneId) -> Option<Rect> {
        self.panes
            .iter()
            .find_map(|&(pane_id, rect)| (pane_id == id).then_some(rect))
    }

    #[inline]
    pub fn divider(&self, id: DividerId) -> Option<DividerHitbox> {
        self.dividers.iter().copied().find(|d| d.id == id)
    }

    #[inline]
    pub fn tab_bar(&self, id: TabGroupId) -> Option<&TabBarLayout> {
        self.tab_bars.iter().find(|t| t.id == id)
    }
}

/// Single source of truth for Composer text wrapping width so `input_loop.rs`
/// multiline `Up/Down` cursor navigation always matches rendered width.
#[inline]
pub(in crate::tui) const fn editor_width(terminal_width: usize) -> usize {
    terminal_width.saturating_sub(4)
}

/// Solve full screen geometry from shell chrome + `BottomDockSpec` + Workspace `SplitNode`.
///
/// Returns `None` when `width < 12 || height < 6` to prevent underflow on tiny terminals.
pub(in crate::tui) fn solve(
    width: u16,
    height: u16,
    dock: BottomDockSpec,
    tree: &SplitNode,
    zoomed_pane: Option<PaneId>,
) -> Option<SolvedLayout> {
    if width < 12 || height < 6 {
        return None;
    }
    let screen = Rect::new(0, 0, width, height);

    // Priority height allocation:
    // 1) Fixed chrome (TopBar, Hint, Footer) + minimum 1-row Composer
    // 2) Guaranteed min_workspace_rows (default 2)
    // 3) Subagents (0..=max_subagent_rows)
    // 4) Completion (0..=max_completion_rows) — stays docked directly below Composer
    // 5) Composer expansion (1..=max_composer_rows)
    // 6) Remaining height to Workspace Area
    let top_bar_h = u16::from(dock.show_top_bar);
    let hint_h = u16::from(dock.show_hint);
    let footer_h = u16::from(dock.show_footer);
    let fixed_chrome = top_bar_h + hint_h + footer_h;
    let min_composer = 1u16.min(height.saturating_sub(fixed_chrome));
    let reserved_ws = dock
        .min_workspace_rows
        .max(1)
        .min(height.saturating_sub(fixed_chrome + min_composer));

    let mut flex = height.saturating_sub(fixed_chrome + min_composer + reserved_ws);
    let subagents_h = dock.subagent_count.min(dock.max_subagent_rows).min(flex);
    flex = flex.saturating_sub(subagents_h);

    let completion_h = dock.completion_rows.min(dock.max_completion_rows).min(flex);
    flex = flex.saturating_sub(completion_h);

    let desired_composer = dock.editor_rows.max(1).min(dock.max_composer_rows.max(1));
    let composer_extra = desired_composer.saturating_sub(min_composer).min(flex);
    let composer_h = min_composer + composer_extra;
    flex = flex.saturating_sub(composer_extra);

    let workspace_h = reserved_ws + flex;

    let mut panes = Vec::with_capacity(8);
    let mut tab_bars = Vec::new();
    let mut dividers = Vec::new();

    let mut y = 0u16;
    if top_bar_h > 0 {
        panes.push((PaneId::TopBar, Rect::new(0, y, width, top_bar_h)));
        y += top_bar_h;
    }

    let workspace = Rect::new(0, y, width, workspace_h);
    y += workspace_h;

    if let Some(zoomed_id) = zoomed_pane {
        if !workspace.is_empty() {
            panes.push((zoomed_id, workspace));
        }
    } else {
        solve_node(tree, workspace, &mut panes, &mut tab_bars, &mut dividers);
    }

    if hint_h > 0 {
        panes.push((PaneId::Hint, Rect::new(0, y, width, hint_h)));
        y += hint_h;
    }
    if composer_h > 0 {
        panes.push((PaneId::Composer, Rect::new(0, y, width, composer_h)));
        y += composer_h;
    }
    if completion_h > 0 {
        panes.push((PaneId::Completion, Rect::new(0, y, width, completion_h)));
        y += completion_h;
    }
    if subagents_h > 0 {
        panes.push((PaneId::Subagents, Rect::new(0, y, width, subagents_h)));
        y += subagents_h;
    }
    if footer_h > 0 {
        panes.push((PaneId::Footer, Rect::new(0, y, width, footer_h)));
    }

    Some(SolvedLayout {
        screen,
        workspace,
        zoomed: zoomed_pane,
        panes,
        tab_bars,
        dividers,
    })
}

fn solve_node(
    node: &SplitNode,
    area: Rect,
    panes: &mut Vec<(PaneId, Rect)>,
    tab_bars: &mut Vec<TabBarLayout>,
    dividers: &mut Vec<DividerHitbox>,
) {
    if area.is_empty() {
        return;
    }
    match node {
        SplitNode::Leaf { id, .. } => {
            panes.push((*id, area));
        }
        SplitNode::Tabs {
            id, tabs, active, ..
        } => {
            if tabs.is_empty() {
                return;
            }
            let active_idx = (*active).min(tabs.len() - 1);
            if tabs.len() >= 2 && area.h >= 2 {
                tab_bars.push(TabBarLayout {
                    id: *id,
                    rect: Rect::new(area.x, area.y, area.w, 1),
                    tabs: tabs.clone(),
                    active: active_idx,
                });
                let body = Rect::new(area.x, area.y + 1, area.w, area.h - 1);
                panes.push((tabs[active_idx], body));
            } else {
                panes.push((tabs[active_idx], area));
            }
        }
        SplitNode::Split {
            id,
            axis,
            size,
            min_split_len,
            first,
            second,
            collapse,
        } => {
            // Defensively collapse away effectively empty subtrees (including
            // nested empty `Tabs`) so they never leave an unrendered hole.
            match (first.is_effectively_empty(), second.is_effectively_empty()) {
                (true, true) => return,
                (true, false) => {
                    solve_node(second, area, panes, tab_bars, dividers);
                    return;
                }
                (false, true) => {
                    solve_node(first, area, panes, tab_bars, dividers);
                    return;
                }
                (false, false) => {}
            }
            let total = match axis {
                Axis::Horizontal => area.w,
                Axis::Vertical => area.h,
            };
            let min_first = first.collapsed_min_size(*axis);
            let min_second = second.collapsed_min_size(*axis);
            let threshold =
                (*min_split_len).max(min_first.saturating_add(1).saturating_add(min_second));

            let (first_len, second_len) = if total < threshold {
                match collapse {
                    CollapsePolicy::KeepFirst => {
                        solve_node(first, area, panes, tab_bars, dividers);
                        return;
                    }
                    CollapsePolicy::KeepSecond => {
                        solve_node(second, area, panes, tab_bars, dividers);
                        return;
                    }
                    CollapsePolicy::ShrinkBoth => {
                        if total < 3 {
                            solve_node(first, area, panes, tab_bars, dividers);
                            return;
                        }
                        let usable = total - 1;
                        let max_first = usable - 1;
                        let first_l = match *size {
                            SplitSize::Ratio { permille, min, max } => {
                                let lo = min.min(max).min(1000);
                                let hi = max.max(min).min(1000);
                                let p = permille.clamp(lo, hi);
                                let desired =
                                    ((u32::from(usable) * u32::from(p) + 500) / 1000) as u16;
                                desired.clamp(1, max_first)
                            }
                            SplitSize::FixedFirst { len, min, max } => {
                                let lo = min.min(max);
                                let hi = max.max(min);
                                let ref_total = threshold.saturating_sub(1).max(1);
                                let ref_max_first =
                                    ref_total.saturating_sub(min_second).max(min_first);
                                let target = len.clamp(lo, hi).clamp(min_first, ref_max_first);
                                let scaled = ((u32::from(usable) * u32::from(target)
                                    + u32::from(ref_total) / 2)
                                    / u32::from(ref_total))
                                    as u16;
                                scaled.clamp(1, max_first)
                            }
                            SplitSize::FixedSecond { len, min, max } => {
                                let lo = min.min(max);
                                let hi = max.max(min);
                                let ref_total = threshold.saturating_sub(1).max(1);
                                let ref_max_second =
                                    ref_total.saturating_sub(min_first).max(min_second);
                                let target = len.clamp(lo, hi).clamp(min_second, ref_max_second);
                                let scaled_second = ((u32::from(usable) * u32::from(target)
                                    + u32::from(ref_total) / 2)
                                    / u32::from(ref_total))
                                    as u16;
                                usable - scaled_second.clamp(1, max_first)
                            }
                        };
                        (first_l, usable - first_l)
                    }
                }
            } else {
                let usable = total - 1;
                let max_first = usable.saturating_sub(min_second).max(min_first);
                let first_l = match *size {
                    SplitSize::Ratio { permille, min, max } => {
                        let lo = min.min(max).min(1000);
                        let hi = max.max(min).min(1000);
                        let p = permille.clamp(lo, hi);
                        let desired = ((u32::from(usable) * u32::from(p) + 500) / 1000) as u16;
                        desired.clamp(min_first, max_first)
                    }
                    SplitSize::FixedFirst { len, min, max } => {
                        let lo = min.min(max);
                        let hi = max.max(min);
                        len.clamp(lo, hi).clamp(min_first, max_first)
                    }
                    SplitSize::FixedSecond { len, min, max } => {
                        let lo = min.min(max);
                        let hi = max.max(min);
                        let max_second = usable.saturating_sub(min_first).max(min_second);
                        let second_l = len.clamp(lo, hi).clamp(min_second, max_second);
                        usable.saturating_sub(second_l)
                    }
                };
                (first_l, usable - first_l)
            };

            let (first_rect, div_rect, second_rect) = match axis {
                Axis::Horizontal => (
                    Rect::new(area.x, area.y, first_len, area.h),
                    Rect::new(area.x + first_len, area.y, 1, area.h),
                    Rect::new(area.x + first_len + 1, area.y, second_len, area.h),
                ),
                Axis::Vertical => (
                    Rect::new(area.x, area.y, area.w, first_len),
                    Rect::new(area.x, area.y + first_len, area.w, 1),
                    Rect::new(area.x, area.y + first_len + 1, area.w, second_len),
                ),
            };
            dividers.push(DividerHitbox {
                id: *id,
                axis: *axis,
                rect: div_rect,
                parent_rect: area,
                size: *size,
            });
            solve_node(first, first_rect, panes, tab_bars, dividers);
            solve_node(second, second_rect, panes, tab_bars, dividers);
        }
    }
}

/// Pure placement solver for Layer 1 popups and Layer 2 modal overlays.
/// Guarantees the returned `Rect` lies strictly inside `screen`.
pub(in crate::tui) fn place(screen: Rect, workspace: Rect, placement: Placement) -> Rect {
    if screen.is_empty() {
        return Rect::default();
    }
    let ws = workspace.intersect(screen);
    match placement {
        Placement::BottomAnchored { max_h } => {
            let bounds = if ws.is_empty() { screen } else { ws };
            let h = max_h.min(bounds.h);
            if h == 0 {
                return Rect::default();
            }
            Rect::new(bounds.x, bounds.bottom().saturating_sub(h), bounds.w, h).intersect(screen)
        }
        Placement::CenterModal {
            w_pct,
            h_pct,
            min_w,
            min_h,
        } => {
            let desired_w = ((u32::from(screen.w) * u32::from(w_pct.min(100)) + 50) / 100) as u16;
            let desired_h = ((u32::from(screen.h) * u32::from(h_pct.min(100)) + 50) / 100) as u16;
            let w = desired_w.max(min_w).min(screen.w);
            let h = desired_h.max(min_h).min(screen.h);
            let x = screen.x + screen.w.saturating_sub(w) / 2;
            let y = screen.y + screen.h.saturating_sub(h) / 2;
            Rect::new(x, y, w, h).intersect(screen)
        }
        Placement::Anchored {
            anchor,
            prefer_below,
            w,
            h,
        } => {
            let w = w.min(screen.w);
            let h = h.min(screen.h);
            if w == 0 || h == 0 {
                return Rect::default();
            }
            let max_x = screen.right().saturating_sub(w);
            let x = anchor.x.clamp(screen.x, max_x);
            let below_space = screen.bottom().saturating_sub(anchor.bottom());
            let above_space = anchor.y.saturating_sub(screen.y);
            let y = if prefer_below {
                if below_space >= h {
                    anchor.bottom()
                } else if above_space >= h {
                    anchor.y.saturating_sub(h)
                } else if below_space >= above_space {
                    screen.bottom().saturating_sub(h)
                } else {
                    screen.y
                }
            } else if above_space >= h {
                anchor.y.saturating_sub(h)
            } else if below_space >= h {
                anchor.bottom()
            } else if above_space >= below_space {
                screen.y
            } else {
                screen.bottom().saturating_sub(h)
            };
            Rect::new(x, y, w, h).intersect(screen)
        }
        Placement::CornerToast { corner, w, h } => {
            let bounds = if ws.is_empty() { screen } else { ws };
            let w = w.min(bounds.w);
            let h = h.min(bounds.h);
            if w == 0 || h == 0 {
                return Rect::default();
            }
            let margin_x = u16::from(bounds.w > w);
            let x = match corner {
                Corner::TopRight | Corner::BottomRight => bounds
                    .right()
                    .saturating_sub(w)
                    .saturating_sub(margin_x)
                    .max(bounds.x),
                Corner::TopLeft | Corner::BottomLeft => bounds
                    .x
                    .saturating_add(margin_x)
                    .min(bounds.right().saturating_sub(w)),
            };
            let y = match corner {
                Corner::TopRight | Corner::TopLeft => bounds.y,
                Corner::BottomRight | Corner::BottomLeft => {
                    bounds.bottom().saturating_sub(h).max(bounds.y)
                }
            };
            Rect::new(x, y, w, h).intersect(screen)
        }
        Placement::WorkspaceFull => ws,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_layout_tiling_invariants(solved: &SolvedLayout, expect_exact_tile: bool) {
        let screen = solved.screen;
        let mut all_rects: Vec<Rect> = Vec::new();
        for &(_, r) in &solved.panes {
            assert!(!r.is_empty(), "empty pane rect in {solved:?}");
            assert!(
                r.right() <= screen.right() && r.bottom() <= screen.bottom(),
                "pane {r:?} exceeds screen {screen:?}"
            );
            all_rects.push(r);
        }
        for tb in &solved.tab_bars {
            assert!(!tb.rect.is_empty(), "empty tab_bar rect");
            assert_eq!(tb.rect.h, 1);
            assert!(tb.tabs.len() >= 2);
            assert!(tb.active < tb.tabs.len());
            assert!(
                tb.rect.right() <= screen.right() && tb.rect.bottom() <= screen.bottom(),
                "tab_bar {:?} exceeds screen {screen:?}",
                tb.rect
            );
            all_rects.push(tb.rect);
        }
        for d in &solved.dividers {
            assert!(!d.rect.is_empty(), "empty divider rect");
            match d.axis {
                Axis::Horizontal => assert_eq!(d.rect.w, 1),
                Axis::Vertical => assert_eq!(d.rect.h, 1),
            }
            assert!(
                d.rect.right() <= screen.right() && d.rect.bottom() <= screen.bottom(),
                "divider {:?} exceeds screen {screen:?}",
                d.rect
            );
            all_rects.push(d.rect);
        }

        // Zero pairwise overlap.
        for i in 0..all_rects.len() {
            for j in (i + 1)..all_rects.len() {
                assert!(
                    !all_rects[i].intersects(all_rects[j]),
                    "overlap between {:?} and {:?} in {solved:?}",
                    all_rects[i],
                    all_rects[j]
                );
            }
        }

        if expect_exact_tile {
            let covered: u32 = all_rects.iter().map(|r| r.area()).sum();
            assert_eq!(
                covered,
                screen.area(),
                "layout did not tile screen cleanly (covered={covered}, screen={})",
                screen.area()
            );
        }
    }

    #[test]
    fn small_terminals_return_none_without_underflow() {
        let tree = preset::single(PaneId::Transcript);
        let dock = BottomDockSpec::default();
        assert!(solve(11, 26, dock, &tree, None).is_none());
        assert!(solve(80, 5, dock, &tree, None).is_none());
        assert!(solve(0, 0, dock, &tree, None).is_none());
        assert!(solve(12, 6, dock, &tree, None).is_some());
    }

    #[test]
    fn bottom_dock_combinatorial_sizes_toggles_and_mention_docking_invariants() {
        let tree = preset::single(PaneId::Transcript);
        for width in [12u16, 48, 80, 110, 200, 300] {
            for height in [6u16, 7, 10, 24, 26, 60, 100] {
                for show_top_bar in [false, true] {
                    for show_hint in [true, false] {
                        for show_footer in [true, false] {
                            for subagent_count in [0u16, 2, 10] {
                                for completion_rows in [0u16, 3, 10, 14] {
                                    for editor_rows in [1u16, 3, 7] {
                                        let dock = BottomDockSpec {
                                            show_top_bar,
                                            show_hint,
                                            show_footer,
                                            editor_rows,
                                            completion_rows,
                                            subagent_count,
                                            ..BottomDockSpec::default()
                                        };
                                        let solved = solve(width, height, dock, &tree, None)
                                            .expect("valid screen");
                                        assert_layout_tiling_invariants(&solved, true);
                                        let composer = solved
                                            .pane(PaneId::Composer)
                                            .expect("composer always present");
                                        assert!((1..=5).contains(&composer.h));
                                        if let Some(comp) = solved.pane(PaneId::Completion) {
                                            // `@` mention MUST remain docked immediately below Composer.
                                            assert_eq!(comp.y, composer.bottom());
                                            assert!(comp.h <= 10);
                                        }
                                        if let Some(sub) = solved.pane(PaneId::Subagents) {
                                            assert!(sub.h <= 8);
                                        }
                                        assert!(solved.workspace.h >= 2);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn nested_three_way_splits_mixing_ratio_fixed_first_fixed_second_and_collapse_policies() {
        for collapse in [
            CollapsePolicy::KeepFirst,
            CollapsePolicy::KeepSecond,
            CollapsePolicy::ShrinkBoth,
        ] {
            let left_vertical = SplitNode::Split {
                id: DividerId(2),
                axis: Axis::Vertical,
                size: SplitSize::FixedSecond {
                    len: 8,
                    min: 4,
                    max: 16,
                },
                min_split_len: 12,
                first: Box::new(SplitNode::Leaf {
                    id: PaneId::Transcript,
                    min_w: 20,
                    min_h: 4,
                }),
                second: Box::new(SplitNode::Leaf {
                    id: PaneId::Drawer,
                    min_w: 20,
                    min_h: 4,
                }),
                collapse,
            };
            let right_tabs = SplitNode::Tabs {
                id: TabGroupId(1),
                tabs: vec![PaneId::Inspector, PaneId::SideTab(0), PaneId::SideTab(1)],
                active: 1,
                min_w: 30,
                min_h: 4,
            };
            let with_left_tree = SplitNode::Split {
                id: DividerId(3),
                axis: Axis::Horizontal,
                size: SplitSize::FixedFirst {
                    len: 28,
                    min: 18,
                    max: 40,
                },
                min_split_len: 60,
                first: Box::new(SplitNode::Leaf {
                    id: PaneId::SideTab(9),
                    min_w: 18,
                    min_h: 2,
                }),
                second: Box::new(SplitNode::Split {
                    id: DividerId(1),
                    axis: Axis::Horizontal,
                    size: SplitSize::Ratio {
                        permille: 500,
                        min: 300,
                        max: 700,
                    },
                    min_split_len: 70,
                    first: Box::new(left_vertical),
                    second: Box::new(right_tabs),
                    collapse,
                }),
                collapse,
            };

            let dock = BottomDockSpec::default();
            for width in [12u16, 20, 50, 75, 100, 140, 220, 300] {
                for height in [6u16, 10, 16, 30, 60, 100] {
                    let solved = solve(width, height, dock, &with_left_tree, None).unwrap();
                    assert_layout_tiling_invariants(&solved, true);
                }
            }

            // At 220x50, all 3 splits expand simultaneously with exact fixed sizes respected.
            let wide = solve(220, 50, dock, &with_left_tree, None).unwrap();
            assert_eq!(wide.pane(PaneId::SideTab(9)).unwrap().w, 28);
            assert_eq!(wide.pane(PaneId::Drawer).unwrap().h, 8);
            assert_eq!(wide.tab_bars.len(), 1);
            assert_eq!(wide.tab_bars[0].rect.h, 1);
            assert_eq!(wide.tab_bars[0].active, 1);
            assert!(wide.pane(PaneId::SideTab(0)).is_some());
            assert_eq!(wide.dividers.len(), 3);
        }
    }

    #[test]
    fn tabs_omit_header_for_single_tab_and_allocate_one_row_for_multiple_tabs() {
        let dock = BottomDockSpec::default();
        let single_tab = SplitNode::Tabs {
            id: TabGroupId(1),
            tabs: vec![PaneId::Inspector],
            active: 0,
            min_w: 20,
            min_h: 2,
        };
        let s1 = solve(100, 26, dock, &single_tab, None).unwrap();
        assert_layout_tiling_invariants(&s1, true);
        assert!(s1.tab_bars.is_empty(), "single tab must omit tab bar");
        assert_eq!(s1.pane(PaneId::Inspector), Some(s1.workspace));

        let multi_tab = SplitNode::Tabs {
            id: TabGroupId(1),
            tabs: vec![PaneId::Inspector, PaneId::SideTab(0)],
            active: 1,
            min_w: 20,
            min_h: 2,
        };
        let s2 = solve(100, 26, dock, &multi_tab, None).unwrap();
        assert_layout_tiling_invariants(&s2, true);
        assert_eq!(s2.tab_bars.len(), 1);
        assert_eq!(s2.tab_bars[0].rect, Rect::new(0, 0, 100, 1));
        assert_eq!(
            s2.pane(PaneId::SideTab(0)),
            Some(Rect::new(0, 1, 100, s2.workspace.h - 1))
        );
    }

    #[test]
    fn zoomed_pane_short_circuits_split_tree_and_clears_dividers() {
        let cfg = InspectorConfig {
            mode: InspectorMode::Side,
            ..InspectorConfig::default()
        };
        let tree = preset::side_inspector(&cfg, true);
        let dock = BottomDockSpec::default();

        let normal = solve(140, 30, dock, &tree, None).unwrap();
        assert_eq!(normal.dividers.len(), 1);
        assert!(normal.pane(PaneId::Transcript).is_some());
        assert!(normal.pane(PaneId::Inspector).is_some());

        let zoomed = solve(140, 30, dock, &tree, Some(PaneId::Inspector)).unwrap();
        assert_layout_tiling_invariants(&zoomed, true);
        assert_eq!(zoomed.zoomed, Some(PaneId::Inspector));
        assert!(zoomed.dividers.is_empty());
        assert!(zoomed.tab_bars.is_empty());
        assert_eq!(zoomed.pane(PaneId::Inspector), Some(zoomed.workspace));
        assert!(zoomed.pane(PaneId::Transcript).is_none());
    }

    #[test]
    fn placement_variants_clamp_strictly_inside_screen() {
        for (w, h) in [(12u16, 6u16), (48, 20), (110, 26), (300, 100)] {
            let screen = Rect::new(0, 0, w, h);
            let workspace = Rect::new(0, 0, w, h.saturating_sub(3));
            let cases = [
                Placement::BottomAnchored { max_h: 10 },
                Placement::BottomAnchored { max_h: 200 },
                Placement::CenterModal {
                    w_pct: 60,
                    h_pct: 50,
                    min_w: 30,
                    min_h: 10,
                },
                Placement::Anchored {
                    anchor: Rect::new(w.saturating_sub(2), h.saturating_sub(1), 2, 1),
                    prefer_below: true,
                    w: 40,
                    h: 8,
                },
                Placement::Anchored {
                    anchor: Rect::new(0, 0, 10, 1),
                    prefer_below: false,
                    w: 40,
                    h: 8,
                },
                Placement::CornerToast {
                    corner: Corner::TopRight,
                    w: 36,
                    h: 4,
                },
                Placement::CornerToast {
                    corner: Corner::BottomRight,
                    w: 36,
                    h: 4,
                },
                Placement::CornerToast {
                    corner: Corner::TopLeft,
                    w: 36,
                    h: 4,
                },
                Placement::CornerToast {
                    corner: Corner::BottomLeft,
                    w: 36,
                    h: 4,
                },
                Placement::WorkspaceFull,
            ];
            for placement in cases {
                let r = place(screen, workspace, placement);
                assert!(
                    r.right() <= screen.right() && r.bottom() <= screen.bottom(),
                    "placement {placement:?} produced out-of-bounds {r:?} for screen {screen:?}"
                );
            }
        }
    }

    #[test]
    fn inspector_config_serde_and_normalization_roundtrip() {
        let cfg = InspectorConfig {
            mode: InspectorMode::Side,
            width_pct: 62,
            after_turn: AfterTurnPolicy::Collapse,
            follow: false,
            min_split_width: 112,
        };
        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: InspectorConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.normalized(), cfg);

        // Extreme values clamp cleanly.
        let extreme = InspectorConfig {
            mode: InspectorMode::Inline,
            width_pct: 5,
            after_turn: AfterTurnPolicy::Keep,
            follow: true,
            min_split_width: 10,
        }
        .normalized();
        assert_eq!(extreme.width_pct, INSPECTOR_MIN_WIDTH_PCT);
        assert_eq!(
            extreme.min_split_width,
            INSPECTOR_MIN_LEFT_COLS + 1 + INSPECTOR_MIN_RIGHT_COLS
        );
    }

    #[test]
    fn orthogonal_shrink_both_min_size_proportional_shrink_and_empty_tabs_collapse() {
        // 1. Nested Vertical ShrinkBoth inside Horizontal split must preserve orthogonal min_w.
        let nested_vert = SplitNode::Split {
            id: DividerId(10),
            axis: Axis::Vertical,
            size: SplitSize::Ratio {
                permille: 500,
                min: 200,
                max: 800,
            },
            min_split_len: 10,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Inspector,
                min_w: 28,
                min_h: 4,
            }),
            second: Box::new(SplitNode::Leaf {
                id: PaneId::Drawer,
                min_w: 20,
                min_h: 4,
            }),
            collapse: CollapsePolicy::ShrinkBoth,
        };
        assert_eq!(nested_vert.collapsed_min_size(Axis::Vertical), 1);
        assert_eq!(nested_vert.collapsed_min_size(Axis::Horizontal), 28);

        // 2. Asymmetric 70:30 ShrinkBoth preserves proportion below threshold instead of jumping to 50:50.
        let asym = SplitNode::Split {
            id: DividerId(11),
            axis: Axis::Horizontal,
            size: SplitSize::Ratio {
                permille: 700,
                min: 200,
                max: 800,
            },
            min_split_len: 80,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Transcript,
                min_w: 30,
                min_h: 2,
            }),
            second: Box::new(SplitNode::Leaf {
                id: PaneId::Inspector,
                min_w: 30,
                min_h: 2,
            }),
            collapse: CollapsePolicy::ShrinkBoth,
        };
        let solved = solve(60, 20, BottomDockSpec::default(), &asym, None).unwrap();
        let left = solved.pane(PaneId::Transcript).unwrap();
        let right = solved.pane(PaneId::Inspector).unwrap();
        assert_eq!(left.w + 1 + right.w, 60);
        assert!(
            left.w > right.w + 15,
            "70:30 ShrinkBoth should stay proportional (left={}, right={})",
            left.w,
            right.w
        );

        // 3. Empty Tabs child inside Split collapses cleanly to the non-empty sibling (no hole).
        let with_empty_tabs = SplitNode::Split {
            id: DividerId(12),
            axis: Axis::Horizontal,
            size: SplitSize::Ratio {
                permille: 500,
                min: 200,
                max: 800,
            },
            min_split_len: 40,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Transcript,
                min_w: 20,
                min_h: 2,
            }),
            second: Box::new(SplitNode::Tabs {
                id: TabGroupId(9),
                tabs: Vec::new(),
                active: 0,
                min_w: 20,
                min_h: 2,
            }),
            collapse: CollapsePolicy::KeepFirst,
        };
        let solved_tabs =
            solve(100, 20, BottomDockSpec::default(), &with_empty_tabs, None).unwrap();
        assert_eq!(
            solved_tabs.pane(PaneId::Transcript),
            Some(solved_tabs.workspace)
        );
    }

    #[test]
    fn shrink_both_fixed_splits_are_continuous_across_threshold_and_nested_empty_tabs_collapse() {
        // 1. FixedFirst boundary continuity across total == threshold (49) -> threshold - 1 (48).
        let fixed_first = SplitNode::Split {
            id: DividerId(20),
            axis: Axis::Horizontal,
            size: SplitSize::FixedFirst {
                len: 40,
                min: 18,
                max: 40,
            },
            min_split_len: 0,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Transcript,
                min_w: 18,
                min_h: 2,
            }),
            second: Box::new(SplitNode::Leaf {
                id: PaneId::Inspector,
                min_w: 30,
                min_h: 2,
            }),
            collapse: CollapsePolicy::ShrinkBoth,
        };
        let at_thresh = solve(49, 20, BottomDockSpec::default(), &fixed_first, None).unwrap();
        let below_thresh = solve(48, 20, BottomDockSpec::default(), &fixed_first, None).unwrap();
        let first_49 = at_thresh.pane(PaneId::Transcript).unwrap().w;
        let second_49 = at_thresh.pane(PaneId::Inspector).unwrap().w;
        let first_48 = below_thresh.pane(PaneId::Transcript).unwrap().w;
        let second_48 = below_thresh.pane(PaneId::Inspector).unwrap().w;
        assert_eq!((first_49, second_49), (18, 30));
        assert!(
            first_48 <= first_49 && second_48 <= second_49,
            "FixedFirst ShrinkBoth must shrink monotonically across threshold: 49->({first_49},{second_49}), 48->({first_48},{second_48})"
        );
        assert_eq!(first_48 + 1 + second_48, 48);

        // 2. FixedSecond symmetric boundary continuity across total == 49 -> 48.
        let fixed_second = SplitNode::Split {
            id: DividerId(21),
            axis: Axis::Horizontal,
            size: SplitSize::FixedSecond {
                len: 40,
                min: 18,
                max: 40,
            },
            min_split_len: 0,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Transcript,
                min_w: 30,
                min_h: 2,
            }),
            second: Box::new(SplitNode::Leaf {
                id: PaneId::Inspector,
                min_w: 18,
                min_h: 2,
            }),
            collapse: CollapsePolicy::ShrinkBoth,
        };
        let s_49 = solve(49, 20, BottomDockSpec::default(), &fixed_second, None).unwrap();
        let s_48 = solve(48, 20, BottomDockSpec::default(), &fixed_second, None).unwrap();
        let f_49 = s_49.pane(PaneId::Transcript).unwrap().w;
        let sec_49 = s_49.pane(PaneId::Inspector).unwrap().w;
        let f_48 = s_48.pane(PaneId::Transcript).unwrap().w;
        let sec_48 = s_48.pane(PaneId::Inspector).unwrap().w;
        assert_eq!((f_49, sec_49), (30, 18));
        assert!(
            f_48 <= f_49 && sec_48 <= sec_49,
            "FixedSecond ShrinkBoth must shrink monotonically across threshold: 49->({f_49},{sec_49}), 48->({f_48},{sec_48})"
        );
        assert_eq!(f_48 + 1 + sec_48, 48);

        // 3. Nested Split(EmptyTabs, EmptyTabs) collapses recursively without leaving a hole.
        let empty_subtree = SplitNode::Split {
            id: DividerId(22),
            axis: Axis::Vertical,
            size: SplitSize::Ratio {
                permille: 500,
                min: 200,
                max: 800,
            },
            min_split_len: 10,
            first: Box::new(SplitNode::Tabs {
                id: TabGroupId(10),
                tabs: Vec::new(),
                active: 0,
                min_w: 20,
                min_h: 4,
            }),
            second: Box::new(SplitNode::Tabs {
                id: TabGroupId(11),
                tabs: Vec::new(),
                active: 0,
                min_w: 20,
                min_h: 4,
            }),
            collapse: CollapsePolicy::KeepFirst,
        };
        let outer = SplitNode::Split {
            id: DividerId(23),
            axis: Axis::Horizontal,
            size: SplitSize::Ratio {
                permille: 500,
                min: 200,
                max: 800,
            },
            min_split_len: 40,
            first: Box::new(SplitNode::Leaf {
                id: PaneId::Transcript,
                min_w: 20,
                min_h: 2,
            }),
            second: Box::new(empty_subtree),
            collapse: CollapsePolicy::KeepFirst,
        };
        let solved = solve(100, 20, BottomDockSpec::default(), &outer, None).unwrap();
        assert_eq!(solved.pane(PaneId::Transcript), Some(solved.workspace));
        assert!(solved.dividers.is_empty());
    }
}
