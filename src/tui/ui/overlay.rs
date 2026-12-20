//! Unified modal overlay state machine — compile-time exhaustive routing for
//! keyboard, paste, mouse wheel, hint bar, and rendering.
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        alerts::AlertsOverlay,
        features::{
            account::{
                AccountAddPrompt, AccountMenuOverlay, AccountRenamePrompt, HistoryClearOverlay,
            },
            inspector::InspectorOverlay,
            models::ModelPickerOverlay,
            policy::PermissionsOverlay,
            provider::ProviderMenuOverlay,
            resume::ResumeOverlay,
            subagent::SubagentConfigOverlay,
            theme::ThemePickerOverlay,
        },
        layout::{PaneId, Placement, Rect},
        provider_form::{self, ProviderFormState},
        reducer::{EffectSink, FocusTarget, State},
        snippet_editor::{SnippetEditorAction, SnippetEditorOverlay},
        thoughts_view::{ThoughtsAction, ThoughtsViewState},
        ui::simple_menu::{list_nav_key, PickerAction, SimpleMenu},
        worker::{Command, RpcTag},
    },
};
use crossterm::event::{self, KeyCode, KeyModifiers};

/// Single active modal overlay on `State`. Each interactive feature owns its
/// own strongly-typed overlay state, making illegal concurrent overlay
/// combinations unrepresentable and guaranteeing exhaustive routing at compile time.
pub(in crate::tui) enum Overlay {
    Picker(SimpleMenu<PickerAction>),
    Models(ModelPickerOverlay),
    Theme(ThemePickerOverlay),
    Inspector(InspectorOverlay),
    Permissions(Box<PermissionsOverlay>),
    SubagentConfig(Box<SubagentConfigOverlay>),
    Providers(ProviderMenuOverlay),
    Accounts(AccountMenuOverlay),
    Resume(ResumeOverlay),
    AccountAdd(AccountAddPrompt),
    AccountRename(AccountRenamePrompt),
    HistoryClear(HistoryClearOverlay),
    ProviderForm(Box<ProviderFormState>),
    SnippetEditor(Box<SnippetEditorOverlay>),
    Thoughts(Box<ThoughtsViewState>),
    Shortcuts { scroll: usize },
    Alerts(AlertsOverlay),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayKind {
    Picker,
    Models,
    Theme,
    Inspector,
    Permissions,
    SubagentConfig,
    Providers,
    Accounts,
    Resume,
    AccountAdd,
    AccountRename,
    HistoryClear,
    ProviderForm,
    SnippetEditor,
    Thoughts,
    Shortcuts,
    Alerts,
}

impl Overlay {
    fn kind(&self) -> OverlayKind {
        match self {
            Self::Picker(_) => OverlayKind::Picker,
            Self::Models(_) => OverlayKind::Models,
            Self::Theme(_) => OverlayKind::Theme,
            Self::Inspector(_) => OverlayKind::Inspector,
            Self::Permissions(_) => OverlayKind::Permissions,
            Self::SubagentConfig(_) => OverlayKind::SubagentConfig,
            Self::Providers(_) => OverlayKind::Providers,
            Self::Accounts(_) => OverlayKind::Accounts,
            Self::Resume(_) => OverlayKind::Resume,
            Self::AccountAdd(_) => OverlayKind::AccountAdd,
            Self::AccountRename(_) => OverlayKind::AccountRename,
            Self::HistoryClear(_) => OverlayKind::HistoryClear,
            Self::ProviderForm(_) => OverlayKind::ProviderForm,
            Self::SnippetEditor(_) => OverlayKind::SnippetEditor,
            Self::Thoughts(_) => OverlayKind::Thoughts,
            Self::Shortcuts { .. } => OverlayKind::Shortcuts,
            Self::Alerts(_) => OverlayKind::Alerts,
        }
    }

    pub(in crate::tui) fn placement(
        &self,
        workspace: Rect,
        shortcuts_total_rows: usize,
    ) -> Placement {
        match self {
            Self::Picker(menu) => menu.placement(),
            Self::Models(models) => models.placement(workspace),
            Self::Theme(picker) => picker.placement(workspace),
            Self::Inspector(modal) => modal.placement(),
            Self::Permissions(modal) => modal.placement(),
            Self::SubagentConfig(modal) => modal.placement(workspace),
            Self::Providers(modal) => modal.placement(),
            Self::Accounts(modal) => modal.placement(),
            Self::Resume(modal) => modal.placement(),
            Self::AccountAdd(prompt) => prompt.placement(),
            Self::AccountRename(prompt) => prompt.placement(),
            Self::HistoryClear(hc) => hc.placement(),
            Self::ProviderForm(form) => provider_form::provider_form_placement(form, workspace),
            Self::SnippetEditor(editor) => editor.placement(workspace),
            Self::Thoughts(_) => Placement::WorkspaceFull,
            Self::Shortcuts { .. } => {
                if workspace.h < 2 || shortcuts_total_rows == 0 {
                    Placement::BottomAnchored { max_h: 0 }
                } else {
                    Placement::BottomAnchored {
                        max_h: (1 + shortcuts_total_rows).min(usize::from(workspace.h)) as u16,
                    }
                }
            }
            Self::Alerts(panel) => panel.placement(workspace),
        }
    }

    pub(in crate::tui) fn is_blocking_form(&self) -> bool {
        matches!(
            self,
            Self::AccountAdd(_)
                | Self::AccountRename(_)
                | Self::HistoryClear(_)
                | Self::ProviderForm(_)
                | Self::SnippetEditor(_)
                | Self::Thoughts(_)
        )
    }

    pub(in crate::tui) fn blocks_background_mouse(&self) -> bool {
        true
    }

    /// Single source of truth for whether tool approval hint bar, clickable
    /// `[Y]/[A]/[N]` buttons, and `Y/N/A` approval hotkeys are active while this
    /// overlay is open.
    pub(in crate::tui) fn allows_tool_approval(&self) -> bool {
        matches!(self, Self::Shortcuts { .. } | Self::Alerts(_))
    }

    pub(in crate::tui) fn needs_animation(&self) -> bool {
        matches!(self, Self::Shortcuts { .. })
    }

    pub(in crate::tui) fn hint_line(&self) -> Option<&'static str> {
        match self {
            Self::AccountAdd(_) => {
                Some(" Add account · ↑↓/Tab field · ←→ cursor · Enter add · Esc cancel")
            }
            Self::AccountRename(_) => Some(
                " Rename account · ←→ cursor · Ctrl+U clear · Enter save (blank clears) · Esc cancel",
            ),
            Self::HistoryClear(_) => Some(" Type DELETE + Enter to confirm · Esc cancels"),
            Self::ProviderForm(_) => Some(
                " API Provider · ↑↓ field · ←→ select · Ctrl+T test · Ctrl+S save · Esc cancel",
            ),
            Self::SnippetEditor(_) => Some(
                " Snippet Editor · ↑↓/Tab field · ←→ scope · Ctrl+S save · Esc cancel",
            ),
            Self::Thoughts(_) => {
                Some(" Thoughts · ↑↓ select · / search · s stats · g resume · y copy · Esc close")
            }
            Self::Picker(_)
            | Self::Models(_)
            | Self::Theme(_)
            | Self::Inspector(_)
            | Self::Permissions(_)
            | Self::SubagentConfig(_)
            | Self::Providers(_)
            | Self::Accounts(_)
            | Self::Resume(_)
            | Self::Shortcuts { .. }
            | Self::Alerts(_) => None,
        }
    }
}

impl State {
    pub(in crate::tui) fn has_overlay(&self) -> bool {
        self.overlay.is_some()
    }

    pub(in crate::tui) fn blocking_overlay(&self) -> bool {
        self.overlay.as_ref().is_some_and(Overlay::is_blocking_form)
    }

    pub(in crate::tui) fn allows_tool_approval(&self) -> bool {
        self.overlay
            .as_ref()
            .is_none_or(Overlay::allows_tool_approval)
    }

    pub(in crate::tui) fn is_inspector_zoom(&self) -> bool {
        self.layout.zoomed_pane == Some(PaneId::Inspector)
    }

    pub(in crate::tui) fn inspector_zoom_scroll(&self) -> usize {
        if self.is_inspector_zoom() {
            self.inspector_zoom_scroll
        } else {
            0
        }
    }

    pub(in crate::tui) fn set_inspector_zoom_scroll(&mut self, next: usize) {
        if self.is_inspector_zoom() {
            self.inspector_zoom_scroll = next;
        }
    }

    pub(in crate::tui) fn is_shortcuts_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Shortcuts { .. }))
    }

    pub(in crate::tui) fn is_alerts_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::Alerts(_)))
    }

    #[cfg(test)]
    pub(in crate::tui) fn alerts_overlay(&self) -> Option<&AlertsOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Alerts(panel)) => Some(panel),
            _ => None,
        }
    }

    pub(in crate::tui) fn provider_form(&self) -> Option<&ProviderFormState> {
        match self.overlay.as_ref() {
            Some(Overlay::ProviderForm(form)) => Some(form),
            _ => None,
        }
    }

    pub(in crate::tui) fn provider_form_mut(&mut self) -> Option<&mut ProviderFormState> {
        match self.overlay.as_mut() {
            Some(Overlay::ProviderForm(form)) => Some(form),
            _ => None,
        }
    }

    pub(in crate::tui) fn thoughts_view_mut(&mut self) -> Option<&mut ThoughtsViewState> {
        match self.overlay.as_mut() {
            Some(Overlay::Thoughts(view)) => Some(view),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn picker(&self) -> Option<&SimpleMenu<PickerAction>> {
        match self.overlay.as_ref() {
            Some(Overlay::Picker(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn picker_mut(&mut self) -> Option<&mut SimpleMenu<PickerAction>> {
        match self.overlay.as_mut() {
            Some(Overlay::Picker(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn theme_overlay(&self) -> Option<&ThemePickerOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Theme(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn inspector_overlay(&self) -> Option<&InspectorOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Inspector(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn permissions_overlay(&self) -> Option<&PermissionsOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Permissions(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn subagent_config_overlay(&self) -> Option<&SubagentConfigOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::SubagentConfig(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn providers_overlay_mut(&mut self) -> Option<&mut ProviderMenuOverlay> {
        match self.overlay.as_mut() {
            Some(Overlay::Providers(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn accounts_overlay(&self) -> Option<&AccountMenuOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Accounts(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn resume_overlay(&self) -> Option<&ResumeOverlay> {
        match self.overlay.as_ref() {
            Some(Overlay::Resume(m)) => Some(m),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn thoughts_view(&self) -> Option<&ThoughtsViewState> {
        match self.overlay.as_ref() {
            Some(Overlay::Thoughts(view)) => Some(view),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn shortcuts_scroll(&self) -> usize {
        match self.overlay {
            Some(Overlay::Shortcuts { scroll }) => scroll,
            _ => 0,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_shortcuts_scroll(&mut self, next: usize) {
        if let Some(Overlay::Shortcuts { scroll }) = self.overlay.as_mut() {
            *scroll = next;
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn is_history_clear_open(&self) -> bool {
        matches!(self.overlay, Some(Overlay::HistoryClear(_)))
    }

    #[cfg(test)]
    pub(in crate::tui) fn account_add_prompt(&self) -> Option<&AccountAddPrompt> {
        match self.overlay.as_ref() {
            Some(Overlay::AccountAdd(p)) => Some(p),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(in crate::tui) fn account_rename_prompt(&self) -> Option<&AccountRenamePrompt> {
        match self.overlay.as_ref() {
            Some(Overlay::AccountRename(p)) => Some(p),
            _ => None,
        }
    }

    /// Routes a non-release key event to the active overlay. Returns `true` if
    /// an overlay was active and consumed the key.
    pub(in crate::tui) fn handle_overlay_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) -> bool {
        let Some(kind) = self.overlay.as_ref().map(Overlay::kind) else {
            return false;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match kind {
            OverlayKind::Picker => self.handle_picker_key(key, sink),
            OverlayKind::Models => self.handle_models_key(key),
            OverlayKind::Theme => self.handle_theme_key(key),
            OverlayKind::Inspector => self.handle_inspector_menu_key(key),
            OverlayKind::Permissions => self.handle_permissions_key(key, sink),
            OverlayKind::SubagentConfig => self.handle_subagent_config_key(key, sink),
            OverlayKind::Providers => self.handle_providers_key(key, sink),
            OverlayKind::Accounts => self.handle_accounts_key(key, sink),
            OverlayKind::Resume => self.handle_resume_key(key, sink),
            OverlayKind::AccountAdd => self.account_add_key(key, sink),
            OverlayKind::AccountRename => self.account_rename_key(key, sink),
            OverlayKind::HistoryClear => self.history_clear_key(key, sink),
            OverlayKind::ProviderForm => self.provider_form_key(key, sink),
            OverlayKind::SnippetEditor => self.snippet_editor_key(key),
            OverlayKind::Thoughts => self.handle_thoughts_key(key, sink),
            OverlayKind::Shortcuts => self.handle_shortcuts_key(key, ctrl, alt, sink),
            OverlayKind::Alerts => self.handle_alerts_key(key, ctrl, alt, sink),
        }
        true
    }

    fn handle_picker_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Picker(m)) = self.overlay.as_mut() {
                m.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Enter => {
                if let Some(Overlay::Picker(mut menu)) = self.overlay.take() {
                    if let Some(action) = menu.take_selected() {
                        self.execute_picker_action(action, sink);
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn is_zoom_master_detail(&self) -> bool {
        if !self.is_inspector_zoom() {
            return false;
        }
        let width = self
            .frame
            .layout()
            .and_then(|l| l.pane(PaneId::Inspector))
            .map(|r| r.w)
            .unwrap_or(self.frame.size.0);
        width >= 100
    }

    pub(in crate::tui) fn handle_inspector_zoom_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        let master_detail = self.is_zoom_master_detail();
        match key.code {
            KeyCode::Esc => self.exit_zoom(),
            KeyCode::Char('o' | 'O') if ctrl && !alt => self.exit_zoom(),
            KeyCode::Tab if master_detail && !ctrl && !alt => {
                self.zoom_focus = match self.zoom_focus {
                    crate::tui::reducer::ZoomFocus::Tree => crate::tui::reducer::ZoomFocus::Detail,
                    crate::tui::reducer::ZoomFocus::Detail => crate::tui::reducer::ZoomFocus::Tree,
                };
                self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
            }
            KeyCode::Enter | KeyCode::Char(' ')
                if master_detail
                    && self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree
                    && !ctrl
                    && !alt =>
            {
                if let Some(block_id) = self.tool_blocks.focused_id() {
                    if let Some(item_idx) = self.tool_blocks.get(block_id).map(|b| b.selected.item)
                    {
                        self.tool_blocks.toggle_subagent_expand(block_id, item_idx);
                        self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                    }
                }
            }
            KeyCode::Up | KeyCode::Char('k' | 'K')
                if master_detail
                    && self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree
                    && !ctrl
                    && !alt =>
            {
                self.select_prev_next_tool(false, sink);
            }
            KeyCode::Down | KeyCode::Char('j' | 'J')
                if master_detail
                    && self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree
                    && !ctrl
                    && !alt =>
            {
                self.select_prev_next_tool(true, sink);
            }
            KeyCode::Right
                if master_detail
                    && self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree
                    && !ctrl
                    && !alt =>
            {
                let mut handled = false;
                if let Some(block_id) = self.tool_blocks.focused_id() {
                    if let Some((item_idx, is_sub, is_exp, first_child)) =
                        self.tool_blocks.get(block_id).and_then(|b| {
                            if b.selected.child.is_some() {
                                return None;
                            }
                            let tool = b.items.get(b.selected.item)?.as_tool()?;
                            let (vis, _) = tool.visible_child_indices(self.thoughts_config, true);
                            Some((
                                b.selected.item,
                                tool.is_subagent(),
                                tool.is_tree_expanded(),
                                vis.first().copied(),
                            ))
                        })
                    {
                        if is_sub && !is_exp {
                            self.tool_blocks.toggle_subagent_expand(block_id, item_idx);
                            self.zoom_tree_follow_selection = true;
                            self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                            handled = true;
                        } else if is_sub && is_exp {
                            if let Some(cidx) = first_child {
                                self.tool_blocks.select_child(block_id, item_idx, cidx);
                                self.set_inspector_zoom_scroll(0);
                                self.zoom_tree_follow_selection = true;
                                self.maybe_hydrate_selected_tool(sink);
                                self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                                handled = true;
                            }
                        }
                    }
                }
                if !handled {
                    self.select_prev_next_tool(true, sink);
                }
            }
            KeyCode::Left
                if master_detail
                    && self.zoom_focus == crate::tui::reducer::ZoomFocus::Tree
                    && !ctrl
                    && !alt =>
            {
                let mut handled = false;
                if let Some(block_id) = self.tool_blocks.focused_id() {
                    if let Some((item_idx, has_child, is_sub_expanded)) =
                        self.tool_blocks.get(block_id).map(|b| {
                            let is_sub_exp = b
                                .items
                                .get(b.selected.item)
                                .and_then(|e| e.as_tool())
                                .is_some_and(|t| t.is_subagent() && t.is_tree_expanded());
                            (b.selected.item, b.selected.child.is_some(), is_sub_exp)
                        })
                    {
                        if has_child {
                            self.tool_blocks.select_item(block_id, item_idx);
                            self.set_inspector_zoom_scroll(0);
                            self.zoom_tree_follow_selection = true;
                            self.maybe_hydrate_selected_tool(sink);
                            self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                            handled = true;
                        } else if is_sub_expanded {
                            self.tool_blocks.toggle_subagent_expand(block_id, item_idx);
                            self.zoom_tree_follow_selection = true;
                            self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
                            handled = true;
                        }
                    }
                }
                if !handled {
                    self.select_prev_next_tool(false, sink);
                }
            }
            KeyCode::Left if !ctrl && !alt => {
                self.select_prev_next_tool(false, sink);
            }
            KeyCode::Right if !ctrl && !alt => {
                self.select_prev_next_tool(true, sink);
            }
            KeyCode::Up => self.scroll_zoom_overlay(true, 1, None),
            KeyCode::Down => self.scroll_zoom_overlay(false, 1, None),
            KeyCode::PageUp => self.scroll_zoom_overlay(true, 10, None),
            KeyCode::PageDown => self.scroll_zoom_overlay(false, 10, None),
            KeyCode::Home => self.scroll_zoom_overlay(true, 0, Some(true)),
            KeyCode::End => self.scroll_zoom_overlay(false, 0, Some(false)),
            KeyCode::Char('f' | 'F' | 'l' | 'L') if !ctrl && !alt => {
                self.toggle_inspector_follow(sink);
            }
            KeyCode::Char('l' | 'L') if alt && !ctrl => {
                self.toggle_inspector_follow(sink);
            }
            KeyCode::Char(ch @ ('y' | 'Y' | 'n' | 'N' | 'a' | 'A'))
                if !ctrl
                    && !alt
                    && !self.turn.tool_approvals.is_empty()
                    && key.kind == event::KeyEventKind::Press =>
            {
                if matches!(ch, 'a' | 'A') {
                    self.respond_tool_approval_always(sink);
                } else {
                    self.respond_tool_approval(matches!(ch, 'y' | 'Y'), sink);
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn exit_zoom(&mut self) {
        if self.layout.zoomed_pane.take().is_some() {
            self.layout.bump_rev();
            self.inspector_zoom_scroll = 0;
            self.zoom_focus = crate::tui::reducer::ZoomFocus::Tree;
            self.zoom_tree_scroll = 0;
            self.zoom_tree_follow_selection = true;
            if matches!(self.focus, FocusTarget::Pane(PaneId::Inspector)) {
                self.focus = FocusTarget::Composer;
            }
            self.clear_selection();
            self.dirty |= crate::tui::dirty::DirtyFlags::LAYOUT
                | crate::tui::dirty::DirtyFlags::WORKSPACE
                | crate::tui::dirty::DirtyFlags::HINT;
        }
    }

    fn snippet_editor_key(&mut self, key: event::KeyEvent) {
        let action = match self.overlay.as_mut() {
            Some(Overlay::SnippetEditor(editor)) => editor.handle_key(key),
            _ => return,
        };
        match action {
            SnippetEditorAction::None => {}
            SnippetEditorAction::Cancel => {
                self.overlay = None;
                self.dirty |=
                    crate::tui::dirty::DirtyFlags::OVERLAY | crate::tui::dirty::DirtyFlags::HINT;
            }
            SnippetEditorAction::Saved { path, is_new } => {
                let workspace = self.session.options.workspace.clone();
                let next_gen = self
                    .composer
                    .hash
                    .catalog
                    .as_ref()
                    .map_or(1, |c| c.generation.saturating_add(1));
                self.overlay = None;
                self.composer.hash.pending_delete = None;
                self.composer.hash.catalog =
                    Some(crate::tui::skills::load_catalog(&workspace, next_gen));
                if is_new {
                    self.log(&format!("Saved snippet: {}", path.display()));
                } else {
                    self.log(&format!("Updated snippet: {}", path.display()));
                }
                self.refresh_hash_popup();
                self.dirty |= crate::tui::dirty::DirtyFlags::OVERLAY
                    | crate::tui::dirty::DirtyFlags::HINT
                    | crate::tui::dirty::DirtyFlags::COMPLETION;
            }
        }
    }

    fn handle_thoughts_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        let action = match self.thoughts_view_mut() {
            Some(view) => view.handle_key(key),
            None => return,
        };
        match action {
            ThoughtsAction::None => {}
            ThoughtsAction::Close => self.overlay = None,
            ThoughtsAction::List(filter) => self.send(sink, Command::ListThoughts(filter)),
            ThoughtsAction::Get(id) => self.send(
                sink,
                Command::rpc(
                    RpcTag::ThoughtDetail,
                    RpcRequest::GetThought(pb::ThoughtRef { id }),
                ),
            ),
            ThoughtsAction::Stats { workspace, days } => {
                self.send(
                    sink,
                    Command::rpc(
                        RpcTag::ThoughtStats,
                        RpcRequest::GetThoughtStats(pb::ThoughtStatsRequest {
                            workspace_id: workspace,
                            days,
                        }),
                    ),
                );
            }
            ThoughtsAction::ResumeConversation(conv_id) => {
                self.overlay = None;
                self.send(
                    sink,
                    Command::LoadConversation(conv_id, self.session.options.clone()),
                );
            }
            ThoughtsAction::Copy(text) => self.copy_text(&text, false, sink),
        }
    }

    fn handle_shortcuts_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        match key.code {
            KeyCode::Esc => self.close_shortcuts(),
            KeyCode::Char('?' | 'q' | 'Q')
                if !ctrl && !alt && key.kind == event::KeyEventKind::Press =>
            {
                self.close_shortcuts();
            }
            KeyCode::Char('c' | 'C') if ctrl => self.close_shortcuts(),
            KeyCode::Char('o' | 'O') if ctrl && !alt => {
                self.toggle_inspector_zoom(sink);
            }
            KeyCode::Up => self.scroll_shortcuts(true, 1, None),
            KeyCode::Down => self.scroll_shortcuts(false, 1, None),
            KeyCode::Char('k' | 'K') if !ctrl && !alt => {
                self.scroll_shortcuts(true, 1, None);
            }
            KeyCode::Char('j' | 'J') if !ctrl && !alt => {
                self.scroll_shortcuts(false, 1, None);
            }
            KeyCode::PageUp => self.scroll_shortcuts(true, 10, None),
            KeyCode::PageDown => self.scroll_shortcuts(false, 10, None),
            KeyCode::Home => self.scroll_shortcuts(true, 0, Some(true)),
            KeyCode::End => self.scroll_shortcuts(false, 0, Some(false)),
            KeyCode::Char(ch @ ('y' | 'Y' | 'n' | 'N' | 'a' | 'A'))
                if !ctrl
                    && !alt
                    && !self.turn.tool_approvals.is_empty()
                    && key.kind == event::KeyEventKind::Press =>
            {
                if matches!(ch, 'a' | 'A') {
                    if self
                        .turn
                        .tool_approvals
                        .front()
                        .is_some_and(|a| a.always_allow.is_some())
                    {
                        self.respond_tool_approval_always(sink);
                    }
                } else {
                    self.respond_tool_approval(matches!(ch, 'y' | 'Y'), sink);
                }
            }
            _ => {}
        }
    }

    fn handle_alerts_key(
        &mut self,
        key: event::KeyEvent,
        ctrl: bool,
        alt: bool,
        sink: &mut dyn EffectSink,
    ) {
        let len = self.alerts.len();
        match key.code {
            KeyCode::Esc => self.close_alerts(),
            KeyCode::Char('!' | 'q' | 'Q')
                if !ctrl && !alt && key.kind == event::KeyEventKind::Press =>
            {
                self.close_alerts();
            }
            KeyCode::Char('c' | 'C') if ctrl => self.close_alerts(),
            KeyCode::Char('o' | 'O') if ctrl && !alt => {
                self.toggle_inspector_zoom(sink);
            }
            KeyCode::Up if alt && !ctrl => {
                self.scroll_alerts_detail(true, 3);
            }
            KeyCode::Down if alt && !ctrl => {
                self.scroll_alerts_detail(false, 3);
            }
            KeyCode::Up => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.move_selection(true, len);
                }
            }
            KeyCode::Down => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.move_selection(false, len);
                }
            }
            KeyCode::Char('k' | 'K') if !ctrl && !alt => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.move_selection(true, len);
                }
            }
            KeyCode::Char('j' | 'J') if !ctrl && !alt => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.move_selection(false, len);
                }
            }
            KeyCode::PageUp => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.page_selection(true, 5, len);
                }
            }
            KeyCode::PageDown => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.page_selection(false, 5, len);
                }
            }
            KeyCode::Home => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.jump_edge(true, len);
                }
            }
            KeyCode::End => {
                if let Some(Overlay::Alerts(panel)) = self.overlay.as_mut() {
                    panel.jump_edge(false, len);
                }
            }
            KeyCode::Char('[') if !ctrl && !alt => {
                self.scroll_alerts_detail(true, 3);
            }
            KeyCode::Char(']') if !ctrl && !alt => {
                self.scroll_alerts_detail(false, 3);
            }
            KeyCode::Char('c' | 'C') if !ctrl && !alt && key.kind == event::KeyEventKind::Press => {
                self.copy_selected_alert(sink);
            }
            KeyCode::Char('x' | 'X') if !ctrl && !alt && key.kind == event::KeyEventKind::Press => {
                self.clear_alerts();
            }
            KeyCode::Char(ch @ ('y' | 'Y' | 'n' | 'N' | 'a' | 'A'))
                if !ctrl
                    && !alt
                    && !self.turn.tool_approvals.is_empty()
                    && key.kind == event::KeyEventKind::Press =>
            {
                if matches!(ch, 'a' | 'A') {
                    if self
                        .turn
                        .tool_approvals
                        .front()
                        .is_some_and(|a| a.always_allow.is_some())
                    {
                        self.respond_tool_approval_always(sink);
                    }
                } else {
                    self.respond_tool_approval(matches!(ch, 'y' | 'Y'), sink);
                }
            }
            _ => {}
        }
    }

    /// Routes bracketed paste to the active overlay. Returns `true` if consumed.
    pub(in crate::tui) fn handle_overlay_paste(
        &mut self,
        text: &str,
        sink: &mut dyn EffectSink,
    ) -> bool {
        match self.overlay.as_mut() {
            None => false,
            Some(Overlay::HistoryClear(hc)) => {
                hc.confirmation.typed.extend(
                    text.chars()
                        .filter(|ch| !ch.is_control())
                        .take(32_usize.saturating_sub(hc.confirmation.typed.chars().count())),
                );
                true
            }
            Some(Overlay::AccountAdd(_)) => {
                self.account_add_paste(text);
                true
            }
            Some(Overlay::AccountRename(_)) => {
                self.account_rename_paste(text);
                true
            }
            Some(Overlay::ProviderForm(_)) => {
                self.provider_form_paste(text, sink);
                true
            }
            Some(Overlay::SnippetEditor(editor)) => {
                editor.handle_paste(text);
                true
            }
            Some(Overlay::Thoughts(view)) => {
                view.handle_paste(text);
                true
            }
            Some(
                Overlay::Picker(_)
                | Overlay::Models(_)
                | Overlay::Theme(_)
                | Overlay::Inspector(_)
                | Overlay::Permissions(_)
                | Overlay::SubagentConfig(_)
                | Overlay::Providers(_)
                | Overlay::Accounts(_)
                | Overlay::Resume(_),
            ) => {
                // Consume paste while modal is open so text never leaks silently into the composer.
                true
            }
            Some(Overlay::Shortcuts { .. }) => {
                self.close_shortcuts();
                false
            }
            Some(Overlay::Alerts(_)) => {
                self.close_alerts();
                false
            }
        }
    }

    /// Position-aware mouse wheel routing for overlays (e.g. Alerts detail pane vs list pane).
    pub(in crate::tui) fn handle_overlay_wheel_at(
        &mut self,
        up: bool,
        column: u16,
        row: u16,
    ) -> bool {
        if let Some(Overlay::Alerts(panel)) = self.overlay.as_ref() {
            let rect = self.alerts_overlay_rect();
            if panel.is_in_detail_pane(self.alerts.len(), rect, column, row) {
                self.scroll_alerts_detail(up, 3);
                return true;
            }
        }
        self.handle_overlay_wheel(up)
    }

    /// Routes mouse wheel scrolling to the active overlay. Returns `true` if consumed.
    pub(in crate::tui) fn handle_overlay_wheel(&mut self, up: bool) -> bool {
        match self.overlay.as_mut() {
            None => false,
            Some(Overlay::Picker(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Models(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Theme(_)) => {
                self.move_theme_picker(up);
                true
            }
            Some(Overlay::Inspector(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Permissions(p)) => {
                p.move_selection(up);
                true
            }
            Some(Overlay::SubagentConfig(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Providers(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Accounts(m)) => {
                m.move_selection(up);
                true
            }
            Some(Overlay::Resume(r)) => {
                if self.turn.deleting_conversation.is_none() {
                    r.move_selection(up);
                }
                true
            }
            Some(Overlay::Shortcuts { .. }) => {
                self.scroll_shortcuts(up, 3, None);
                true
            }
            Some(Overlay::Alerts(panel)) => {
                let len = self.alerts.len();
                panel.move_selection(up, len);
                true
            }
            Some(Overlay::Thoughts(view)) => {
                view.handle_wheel(up);
                true
            }
            Some(
                Overlay::AccountAdd(_)
                | Overlay::AccountRename(_)
                | Overlay::HistoryClear(_)
                | Overlay::ProviderForm(_)
                | Overlay::SnippetEditor(_),
            ) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::PromptOptions;
    use crate::domain::ListThoughtsFilter;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use std::sync::mpsc;

    #[test]
    fn thoughts_overlay_captures_wheel_paste_and_blocks_background_mouse() {
        let mut state = State::new(PromptOptions::default());
        let (mut tx, _rx) = mpsc::sync_channel(8);
        state.scroll.offset = 5;
        state.overlay = Some(Overlay::Thoughts(Box::new(ThoughtsViewState::new_browser(
            "workspace".into(),
            ListThoughtsFilter::default(),
            30,
        ))));

        // Wheel scrolls thoughts detail instead of background transcript.
        state.scroll_wheel_at(false, 10, 5, 80, 24);
        assert_eq!(state.scroll.offset, 5);
        assert_eq!(state.thoughts_view().unwrap().detail_scroll, 3);

        // Paste while search is inactive is consumed and never leaks into composer.
        crate::tui::input_loop::handle_input(&mut state, Event::Paste("secret".into()), &mut tx)
            .unwrap();
        assert!(state.composer.editor.text.is_empty());

        // Press `/` to start search, then paste flows into search_input.
        crate::tui::input_loop::handle_input(
            &mut state,
            Event::Key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
            &mut tx,
        )
        .unwrap();
        crate::tui::input_loop::handle_input(&mut state, Event::Paste("needle".into()), &mut tx)
            .unwrap();
        assert_eq!(
            state.thoughts_view().unwrap().search_input.as_deref(),
            Some("needle")
        );
        assert!(state.composer.editor.text.is_empty());

        // Mouse click does not select background transcript.
        let sel = state.transcript_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 2,
                modifiers: KeyModifiers::NONE,
            },
            &mut tx,
        );
        assert!(sel.is_none());
        assert!(!state.frame.has_selection());
    }

    #[test]
    fn menu_overlay_consumes_paste_without_leaking_to_composer() {
        let mut state = State::new(PromptOptions::default());
        let (mut tx, _rx) = mpsc::sync_channel(4);
        state.overlay = Some(Overlay::Picker(SimpleMenu::new("Test", Vec::new(), 0)));
        crate::tui::input_loop::handle_input(&mut state, Event::Paste("leaked".into()), &mut tx)
            .unwrap();
        assert!(state.composer.editor.text.is_empty());
    }

    #[test]
    fn overlay_tool_approval_policy_unifies_hint_hitbox_and_mouse_clicks() {
        let mut state = State::new(PromptOptions::default());
        let (mut tx, rx) = mpsc::sync_channel(8);
        state.turn.active = Some("run-1".into());
        state
            .turn
            .tool_approvals
            .push_back(crate::tui::state::PendingToolApproval {
                id: "ap-1".into(),
                step: 1,
                source: None,
                call_count: 1,
                always_allow: None,
            });

        // 1. Menu/Picker overlay suppresses approval hint & hitbox and ignores approval clicks.
        state.overlay = Some(Overlay::Picker(SimpleMenu::new("Pick", Vec::new(), 0)));
        let mut out = Vec::new();
        state.render_frame(&mut out, 100, 24).unwrap();
        let hint_rect = state
            .frame
            .layout()
            .and_then(|l| l.pane(PaneId::Hint))
            .expect("hint pane");
        let picker_hint = state.frame.renderer.grid_row_text(hint_rect.y);
        assert!(!picker_hint.contains("[Y] Approve"), "got: {picker_hint:?}");
        assert!(!(0..hint_rect.w).any(|col| matches!(
            state.frame.hit_map().hit_click(col, hint_rect.y),
            Some(
                crate::tui::hit_map::HitAction::ApprovalApprove
                    | crate::tui::hit_map::HitAction::ApprovalAlways
                    | crate::tui::hit_map::HitAction::ApprovalReject
            )
        )));

        // 2. Shortcuts overlay allows both Y/N hotkeys AND clickable [Y]/[N] buttons consistently.
        state.overlay = Some(Overlay::Shortcuts { scroll: 0 });
        out.clear();
        state.render_frame(&mut out, 100, 24).unwrap();
        let shortcuts_hint = state.frame.renderer.grid_row_text(hint_rect.y);
        assert!(
            shortcuts_hint.contains("[Y] Approve"),
            "got: {shortcuts_hint:?}"
        );
        let y_col = (0..hint_rect.w)
            .find(|&col| {
                state.frame.hit_map().hit_click(col, hint_rect.y)
                    == Some(crate::tui::hit_map::HitAction::ApprovalApprove)
            })
            .expect("Shortcuts overlay exposes clickable [Y] ApprovalApprove hitbox");
        crate::tui::input_loop::handle_input(
            &mut state,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: y_col + 1,
                row: hint_rect.y,
                modifiers: KeyModifiers::NONE,
            }),
            &mut tx,
        )
        .unwrap();
        assert!(state.turn.tool_approvals.is_empty());
        assert!(rx.try_recv().is_ok());
    }
}
