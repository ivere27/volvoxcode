//! Account & web-session management (`/account`), account switcher menu, add/rename prompts,
//! and bulk web chat history clear confirmation modal.
use super::{resume::ResumeOverlay, CommandSpec};
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        canvas::{Canvas, StyleBits},
        hit_map::HitMap,
        layout::{Placement, Rect},
        reducer::{Activity, EffectSink, State},
        theme::Theme,
        transcript::clip,
        ui::{
            line_input::LineInput,
            overlay::Overlay,
            simple_menu::{
                list_nav_key, move_index, render_simple_list, simple_list_placement, PickerAction,
                SimpleMenu, SimpleMenuItem,
            },
        },
        worker::{Command, RefreshKind, RpcTag, Update},
    },
};
use crossterm::event::{self, KeyCode, KeyModifiers};
use unicode_width::UnicodeWidthStr;

pub(super) const SPEC: CommandSpec = CommandSpec {
    name: "/account",
    aliases: &[],
    summary: "Manage accounts & web sessions (login|view|hide|refresh|status|add|rename|remove|clear-history)",
    subcommands: &[
        "login",
        "view",
        "hide",
        "refresh",
        "status",
        "add",
        "rename",
        "remove",
        "clear-history",
    ],
    run: run_account,
};

pub(in crate::tui) enum AccountMenuEntry {
    Switch {
        label: String,
        account_id: String,
        provider_id: String,
        provider_name: String,
    },
    Add {
        label: String,
        provider_id: String,
    },
}

impl AccountMenuEntry {
    pub(in crate::tui) fn label(&self) -> &str {
        match self {
            Self::Switch { label, .. } | Self::Add { label, .. } => label,
        }
    }
}

pub(in crate::tui) struct AccountMenuOverlay {
    pub title: String,
    pub entries: Vec<AccountMenuEntry>,
    pub selected: usize,
    /// When `Some((account_id, confirm_idx))`, shows the 2-item delete confirmation inline
    /// (`0 = Cancel`, `1 = Delete account <id>`).
    pub confirm_delete: Option<(String, usize)>,
}

impl AccountMenuOverlay {
    pub(in crate::tui) fn move_selection(&mut self, up: bool) {
        if let Some((_, idx)) = self.confirm_delete.as_mut() {
            *idx = if up { 0 } else { 1 };
            return;
        }
        move_index(&mut self.selected, self.entries.len(), up);
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        if self.confirm_delete.is_some() {
            simple_list_placement(2)
        } else {
            simple_list_placement(self.entries.len())
        }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if let Some((id, idx)) = &self.confirm_delete {
            let delete_label = format!("Delete account {id} (removes managed Chrome profile)");
            let labels = ["Cancel", delete_label.as_str()];
            return render_simple_list(
                "Delete account? · d confirm · Esc cancel",
                false,
                &labels,
                *idx,
                canvas,
                rect,
                hit_map,
                theme,
            );
        }
        let labels: Vec<&str> = self.entries.iter().map(AccountMenuEntry::label).collect();
        render_simple_list(
            &self.title,
            true,
            &labels,
            self.selected,
            canvas,
            rect,
            hit_map,
            theme,
        )
    }
}

pub(in crate::tui) struct HistoryClearConfirmation {
    pub account: String,
    pub provider: String,
    pub typed: String,
}

pub(in crate::tui) struct HistoryClearOverlay {
    pub confirmation: HistoryClearConfirmation,
    pub return_resume: Option<ResumeOverlay>,
}

impl HistoryClearOverlay {
    pub(in crate::tui) fn placement(&self) -> Placement {
        Placement::BottomAnchored { max_h: 4 }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        _hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.is_empty() {
            return None;
        }
        let w = usize::from(rect.w);
        canvas.clear(theme.text.into(), theme.background.into());
        let prefix = " Type DELETE, then Enter: ";
        let lines = [
            format!(" Delete ALL {} chats?", self.confirmation.provider),
            format!(" Account: {}", self.confirmation.account),
            " Includes chats created outside volvoxcode.".to_owned(),
            format!("{prefix}{}", self.confirmation.typed),
        ];
        for (index, line) in lines.iter().enumerate() {
            if index >= usize::from(rect.h) {
                break;
            }
            let fg = if index == 0 { theme.accent } else { theme.text };
            canvas.draw_str(
                0,
                index as u16,
                &clip(line, w),
                fg.into(),
                theme.background.into(),
                StyleBits::NONE,
            );
        }
        let col =
            (prefix.width() + self.confirmation.typed.width()).min(w.saturating_sub(1)) as u16;
        let row = 3u16.min(rect.h.saturating_sub(1));
        Some((rect.x + col, rect.y + row))
    }
}

pub(in crate::tui) struct AccountRenamePrompt {
    pub account_id: String,
    pub provider_id: String,
    pub label: LineInput,
}

impl AccountRenamePrompt {
    pub(in crate::tui) fn push_char(&mut self, ch: char) {
        self.label.insert_char(ch, 64);
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        Placement::BottomAnchored { max_h: 3 }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        _hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.is_empty() {
            return None;
        }
        let w = usize::from(rect.w);
        canvas.clear(theme.text.into(), theme.background.into());
        let label_prefix = " › Label (blank clears): ";
        let lines = [
            format!(
                " Rename account '{}' ({})",
                self.account_id, self.provider_id
            ),
            format!("{label_prefix}{}", self.label.as_str()),
            " Enter saves label · ←→ move · Ctrl+U clears · Esc cancels".to_owned(),
        ];
        for (index, line) in lines.iter().enumerate() {
            if index >= usize::from(rect.h) {
                break;
            }
            let fg = if index == 1 { theme.accent } else { theme.text };
            canvas.draw_str(
                0,
                index as u16,
                &clip(line, w),
                fg.into(),
                theme.background.into(),
                StyleBits::NONE,
            );
        }
        let col =
            (label_prefix.width() + self.label.cursor_width()).min(w.saturating_sub(1)) as u16;
        let row = 1u16.min(rect.h.saturating_sub(1));
        Some((rect.x + col, rect.y + row))
    }
}

pub(in crate::tui) struct AccountAddPrompt {
    pub provider_id: String,
    pub provider_name: String,
    pub id: LineInput,
    pub label: LineInput,
    /// 0 = account id, 1 = label.
    pub field: usize,
}

impl AccountAddPrompt {
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn provider_label(&self) -> String {
        format!("{} ({})", self.provider_name, self.provider_id)
    }

    fn active_input(&mut self) -> &mut LineInput {
        if self.field == 0 {
            &mut self.id
        } else {
            &mut self.label
        }
    }

    pub(in crate::tui) fn push_char(&mut self, ch: char) {
        if ch.is_control() {
            return;
        }
        if self.field == 0
            && !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' || ch == '_')
        {
            return;
        }
        self.active_input().insert_char(ch, 64);
    }

    pub(in crate::tui) fn placement(&self) -> Placement {
        Placement::BottomAnchored { max_h: 4 }
    }

    pub(in crate::tui) fn render(
        &self,
        canvas: &mut Canvas<'_>,
        rect: Rect,
        _hit_map: &mut HitMap,
        theme: &Theme,
    ) -> Option<(u16, u16)> {
        if rect.is_empty() {
            return None;
        }
        let w = usize::from(rect.w);
        canvas.clear(theme.text.into(), theme.background.into());
        let mark = |f: usize| if self.field == f { "›" } else { " " };
        let provider = format!("   Provider: {}", self.provider_label());
        let id_prefix = format!(" {} Account ID (blank = auto): ", mark(0));
        let label_prefix = format!(" {} Label (optional): ", mark(1));
        let lines = [
            provider,
            format!("{id_prefix}{}", self.id.as_str()),
            format!("{label_prefix}{}", self.label.as_str()),
            " Enter creates the account (Web providers open Chrome sign-in)".to_owned(),
        ];
        for (index, line) in lines.iter().enumerate() {
            if index >= usize::from(rect.h) {
                break;
            }
            let fg = if index == self.field + 1 {
                theme.accent
            } else {
                theme.text
            };
            canvas.draw_str(
                0,
                index as u16,
                &clip(line, w),
                fg.into(),
                theme.background.into(),
                StyleBits::NONE,
            );
        }
        let (row, col) = match self.field {
            0 => (1u16, id_prefix.width() + self.id.cursor_width()),
            _ => (2u16, label_prefix.width() + self.label.cursor_width()),
        };
        let clamped_col = col.min(w.saturating_sub(1)) as u16;
        let clamped_row = row.min(rect.h.saturating_sub(1));
        Some((rect.x + clamped_col, rect.y + clamped_row))
    }
}

fn run_account(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
        Some((s, r)) => (s, r.trim()),
        None => (arg, ""),
    };
    match subcmd {
        "status" | "view" | "hide" => {
            if let Some(account_id) = state.resolve_account_session_target(subcmd, rest) {
                let req = match subcmd {
                    "view" => RpcRequest::SetAccountView(pb::SetAccountViewRequest {
                        account_id,
                        mode: pb::AccountViewMode::Visible as i32,
                    }),
                    "hide" => RpcRequest::SetAccountView(pb::SetAccountViewRequest {
                        account_id,
                        mode: pb::AccountViewMode::Hidden as i32,
                    }),
                    _ => RpcRequest::GetAccountSession(pb::AccountRef { account_id }),
                };
                state.send(
                    sink,
                    Command::rpc(RpcTag::AccountSession { is_login: false }, req),
                );
            }
        }
        "login" => {
            if state.busy() {
                state.log("Interrupt the current task before changing account session state.");
            } else if rest.is_empty() {
                if state.providers().is_empty() {
                    state.activity = Activity::Loading;
                    state.send(
                        sink,
                        Command::rpc(RpcTag::LoginPicker, RpcRequest::GetStatus(pb::Empty {})),
                    );
                } else {
                    state.open_account_login_picker();
                }
            } else {
                state.login_account_target(rest, sink);
            }
        }
        "refresh" => {
            if state.busy() {
                state.log("Interrupt the current task before changing account session state.");
            } else if let Some(account_id) = state.resolve_account_session_target(subcmd, rest) {
                if state.turn.active.is_none() {
                    state.activity = Activity::Loading;
                }
                let seq = state.next_refresh_seq(RefreshKind::AccountSession);
                state.send(sink, Command::RefreshAccountSession { account_id, seq });
            }
        }
        "clear-history" => {
            if !rest.is_empty() {
                state.log("Usage: /account clear-history");
            } else {
                state.open_history_clear();
            }
        }
        "help" => {
            state.log(
                "Usage: /account [TARGET | login|view|hide|refresh|status|add|rename|remove|clear-history]",
            );
        }
        _ if state.busy() => {
            state.log("Interrupt the current task before switching or managing accounts.");
        }
        "add" => match state.parse_account_add_args(rest) {
            Ok((provider, id, label, login)) => {
                state.add_account(&provider, id, label, login, sink)
            }
            Err(e) => state.log(&e),
        },
        "rename" => state.rename_account_arg(rest, sink),
        "remove" | "delete" => {
            if rest.is_empty() {
                state.log("Usage: /account remove <ID>");
            } else {
                state.remove_account_arg(rest, sink);
            }
        }
        "" => {
            if state.accounts().is_empty() {
                state.activity = Activity::Loading;
                state.send(
                    sink,
                    Command::rpc(RpcTag::Accounts(None), RpcRequest::GetStatus(pb::Empty {})),
                );
            } else {
                state.open_accounts();
            }
        }
        _ => {
            if state.accounts().is_empty() {
                state.activity = Activity::Loading;
                state.send(
                    sink,
                    Command::rpc(
                        RpcTag::Accounts(Some(arg.to_owned())),
                        RpcRequest::GetStatus(pb::Empty {}),
                    ),
                );
            } else {
                state.apply_account_arg(arg, sink);
            }
        }
    }
    false
}

impl State {
    pub(in crate::tui) fn open_history_clear(&mut self) {
        self.open_history_clear_with_return(None);
    }

    pub(in crate::tui) fn open_history_clear_with_return(
        &mut self,
        return_resume: Option<ResumeOverlay>,
    ) {
        if self.busy() {
            self.log("Finish the current task before deleting web chat history.");
            return;
        }
        self.overlay = Some(Overlay::HistoryClear(HistoryClearOverlay {
            confirmation: HistoryClearConfirmation {
                account: self.session.options.account.clone(),
                provider: self.provider_name().trim_end_matches(" Web").to_owned(),
                typed: String::new(),
            },
            return_resume,
        }));
        self.composer.completion = None;
        self.clear_mention();
    }

    pub(in crate::tui) fn history_clear_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let close_to_parent = |state: &mut State| {
            if let Some(Overlay::HistoryClear(HistoryClearOverlay {
                return_resume: Some(parent),
                ..
            })) = state.overlay.take()
            {
                state.overlay = Some(Overlay::Resume(parent));
            }
        };
        let Some(Overlay::HistoryClear(hc)) = self.overlay.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => close_to_parent(self),
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                close_to_parent(self);
            }
            KeyCode::Backspace => {
                hc.confirmation.typed.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !ch.is_control()
                    && hc.confirmation.typed.len() < 32 =>
            {
                hc.confirmation.typed.push(ch);
            }
            KeyCode::Enter if hc.confirmation.typed.is_empty() => close_to_parent(self),
            KeyCode::Enter if hc.confirmation.typed == "DELETE" && key.modifiers.is_empty() => {
                let account = hc.confirmation.account.clone();
                self.overlay = None;
                if self.busy() {
                    self.log("Finish the current task before deleting web chat history.");
                    return;
                }
                self.turn.resume_notice = None;
                self.turn.clearing_web_history = true;
                self.activity = Activity::Loading;
                let cmd = Command::rpc(
                    RpcTag::ClearWebHistory {
                        account_id: account.clone(),
                    },
                    RpcRequest::ClearWebHistory(pb::AccountRef {
                        account_id: account.clone(),
                    }),
                );
                if let Err(error) = sink.send_command(cmd) {
                    self.update(
                        Update::Rpc {
                            tag: RpcTag::ClearWebHistory {
                                account_id: account,
                            },
                            result: Err(format!("could not queue history cleanup: {error}")),
                        },
                        sink,
                    );
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn open_account_add_provider_picker(&mut self, default_provider: &str) {
        let providers: Vec<(String, String)> = self
            .providers()
            .iter()
            .filter(|p| !p.id.is_empty())
            .map(|p| {
                let name = if p.name.is_empty() {
                    p.id.clone()
                } else {
                    p.name.clone()
                };
                (p.id.clone(), name)
            })
            .collect();
        if providers.is_empty() {
            self.log("No providers available. Run /provider.");
            return;
        }
        let selected = providers
            .iter()
            .position(|(id, _)| id == default_provider)
            .unwrap_or(0);
        let items = providers
            .into_iter()
            .map(|(provider_id, provider_name)| SimpleMenuItem {
                label: format!("{provider_name} ({provider_id})"),
                value: PickerAction::AddAccountProvider {
                    provider_id,
                    provider_name,
                },
            })
            .collect();
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::Picker(SimpleMenu::new(
            "Add account · choose provider · ↑↓/jk move · Enter select · Esc cancel",
            items,
            selected,
        )));
    }

    pub(in crate::tui) fn open_account_add_prompt(
        &mut self,
        provider_id: &str,
        provider_name: &str,
    ) {
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::AccountAdd(AccountAddPrompt {
            provider_id: provider_id.to_owned(),
            provider_name: provider_name.to_owned(),
            id: LineInput::default(),
            label: LineInput::default(),
            field: 0,
        }));
    }

    pub(in crate::tui) fn open_account_rename_prompt(
        &mut self,
        account_id: &str,
        provider_id: &str,
    ) {
        let current_label = self
            .accounts()
            .iter()
            .find(|a| a.id == account_id)
            .and_then(|a| a.label.as_deref())
            .unwrap_or("")
            .to_owned();
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::AccountRename(AccountRenamePrompt {
            account_id: account_id.to_owned(),
            provider_id: provider_id.to_owned(),
            label: LineInput::new(current_label),
        }));
    }

    pub(in crate::tui) fn account_rename_paste(&mut self, text: &str) {
        if let Some(Overlay::AccountRename(p)) = self.overlay.as_mut() {
            for ch in text.chars() {
                p.push_char(ch);
            }
        }
    }

    pub(in crate::tui) fn account_rename_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(Overlay::AccountRename(p)) = self.overlay.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char('c' | 'd') if ctrl => self.overlay = None,
            KeyCode::Char('u') if ctrl => p.label.clear(),
            KeyCode::Left => p.label.move_left(),
            KeyCode::Char('b') if ctrl => p.label.move_left(),
            KeyCode::Right => p.label.move_right(),
            KeyCode::Char('f') if ctrl => p.label.move_right(),
            KeyCode::Home => p.label.move_home(),
            KeyCode::Char('a') if ctrl => p.label.move_home(),
            KeyCode::End => p.label.move_end(),
            KeyCode::Char('e') if ctrl => p.label.move_end(),
            KeyCode::Backspace => p.label.backspace(),
            KeyCode::Delete => p.label.delete(),
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                p.push_char(ch);
            }
            KeyCode::Enter => {
                let account_id = p.account_id.clone();
                let provider_id = p.provider_id.clone();
                let label = p.label.as_str().trim().to_owned();
                self.overlay = None;
                if self.busy() {
                    self.log("Interrupt the current task before managing accounts.");
                    return;
                }
                self.rename_account(&account_id, &provider_id, label, sink);
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn account_add_paste(&mut self, text: &str) {
        if let Some(Overlay::AccountAdd(p)) = self.overlay.as_mut() {
            for ch in text.chars() {
                p.push_char(ch);
            }
        }
    }

    pub(in crate::tui) fn account_add_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(Overlay::AccountAdd(p)) = self.overlay.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.overlay = None,
            KeyCode::Char('c' | 'd') if ctrl => self.overlay = None,
            KeyCode::Tab | KeyCode::Down | KeyCode::BackTab | KeyCode::Up => {
                p.field = 1 - p.field;
            }
            KeyCode::Char('u') if ctrl => p.active_input().clear(),
            KeyCode::Left => p.active_input().move_left(),
            KeyCode::Char('b') if ctrl => p.active_input().move_left(),
            KeyCode::Right => p.active_input().move_right(),
            KeyCode::Char('f') if ctrl => p.active_input().move_right(),
            KeyCode::Home => p.active_input().move_home(),
            KeyCode::Char('a') if ctrl => p.active_input().move_home(),
            KeyCode::End => p.active_input().move_end(),
            KeyCode::Char('e') if ctrl => p.active_input().move_end(),
            KeyCode::Backspace => p.active_input().backspace(),
            KeyCode::Delete => p.active_input().delete(),
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                p.push_char(ch);
            }
            KeyCode::Enter => {
                let provider = p.provider_id().to_owned();
                let id = (!p.id.is_empty()).then(|| p.id.text.clone());
                let label = (!p.label.as_str().trim().is_empty())
                    .then(|| p.label.as_str().trim().to_owned());
                self.overlay = None;
                if self.busy() {
                    self.log("Interrupt the current task before managing accounts.");
                    return;
                }
                let open_login = !self.provider_allows_anonymous(&provider);
                self.add_account(&provider, id, label, open_login, sink);
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn open_accounts(&mut self) {
        let provider_id = self.provider_id().to_owned();
        let provider_name = self.provider_name().to_owned();
        let mut entries = Vec::new();
        let mut selected = 0;
        for acct in self
            .accounts()
            .iter()
            .filter(|a| a.provider == provider_id && !a.id.is_empty())
        {
            let account_id = acct.id.as_str();
            let current = account_id == self.session.options.account;
            if current {
                selected = entries.len();
            }
            let marker = if current { "●" } else { "○" };
            let display = Self::format_account_entry(acct);
            let state = if acct.state.is_empty() {
                "unknown"
            } else {
                acct.state.as_str()
            };
            entries.push(AccountMenuEntry::Switch {
                label: format!("{marker} {display} · {state}"),
                account_id: account_id.to_owned(),
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            });
        }
        entries.push(AccountMenuEntry::Add {
            label: "+ Add account…".into(),
            provider_id: provider_id.clone(),
        });
        self.overlay = Some(Overlay::Accounts(AccountMenuOverlay {
            title: format!(
                "Accounts · {provider_name} · Enter switch · e rename · d remove · Esc close"
            ),
            entries,
            selected,
            confirm_delete: None,
        }));
    }

    pub(in crate::tui) fn handle_accounts_key(
        &mut self,
        key: event::KeyEvent,
        sink: &mut dyn EffectSink,
    ) {
        if let Some(up) = list_nav_key(&key) {
            if let Some(Overlay::Accounts(m)) = self.overlay.as_mut() {
                m.move_selection(up);
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                if let Some(Overlay::Accounts(m)) = self.overlay.as_mut() {
                    if m.confirm_delete.is_some() {
                        m.confirm_delete = None;
                        return;
                    }
                }
                self.overlay = None;
            }
            KeyCode::Char('e')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                let target = match self.overlay.as_ref() {
                    Some(Overlay::Accounts(m)) if m.confirm_delete.is_none() => {
                        m.entries.get(m.selected).and_then(|e| match e {
                            AccountMenuEntry::Switch {
                                account_id,
                                provider_id,
                                ..
                            } => Some((account_id.clone(), provider_id.clone())),
                            AccountMenuEntry::Add { .. } => None,
                        })
                    }
                    _ => None,
                };
                if let Some((account_id, provider_id)) = target {
                    self.open_account_rename_prompt(&account_id, &provider_id);
                }
            }
            KeyCode::Char('d')
                if key.modifiers.is_empty() && key.kind == event::KeyEventKind::Press =>
            {
                let confirm_id = match self.overlay.as_mut() {
                    Some(Overlay::Accounts(m)) => {
                        if let Some((id, _)) = m.confirm_delete.take() {
                            Some(id)
                        } else {
                            if let Some(AccountMenuEntry::Switch { account_id, .. }) =
                                m.entries.get(m.selected)
                            {
                                m.confirm_delete = Some((account_id.clone(), 0));
                            }
                            None
                        }
                    }
                    _ => None,
                };
                if let Some(id) = confirm_id {
                    self.overlay = None;
                    self.activity = Activity::Loading;
                    self.send(
                        sink,
                        Command::rpc(
                            RpcTag::RemoveAccount(id.clone()),
                            RpcRequest::DeleteAccount(pb::AccountRef { account_id: id }),
                        ),
                    );
                }
            }
            KeyCode::Enter => {
                let mut delete_id = None;
                if let Some(Overlay::Accounts(m)) = self.overlay.as_mut() {
                    if let Some((id, idx)) = m.confirm_delete.take() {
                        if idx == 1 {
                            delete_id = Some(id);
                        } else {
                            return;
                        }
                    }
                }
                if let Some(id) = delete_id {
                    self.overlay = None;
                    self.activity = Activity::Loading;
                    self.send(
                        sink,
                        Command::rpc(
                            RpcTag::RemoveAccount(id.clone()),
                            RpcRequest::DeleteAccount(pb::AccountRef { account_id: id }),
                        ),
                    );
                    return;
                }
                let Some(Overlay::Accounts(mut m)) = self.overlay.take() else {
                    return;
                };
                if m.entries.is_empty() {
                    return;
                }
                let idx = m.selected.min(m.entries.len() - 1);
                match m.entries.remove(idx) {
                    AccountMenuEntry::Switch {
                        account_id,
                        provider_id,
                        provider_name,
                        ..
                    } => {
                        self.switch_provider_with_sink(
                            &account_id,
                            &provider_id,
                            &provider_name,
                            Some(sink),
                        );
                    }
                    AccountMenuEntry::Add { provider_id, .. } => {
                        self.open_account_add_provider_picker(&provider_id);
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::tui) fn open_account_login_picker(&mut self) {
        let mut items = Vec::new();
        let mut selected = 0usize;
        let mut matched_selected = false;

        for prov in self.providers() {
            if prov.transport == pb::ProviderTransport::Api as i32 || prov.id.is_empty() {
                continue;
            }
            let provider_id = prov.id.as_str();
            let provider_name = if prov.name.is_empty() {
                provider_id.to_owned()
            } else {
                prov.name.clone()
            };
            let prov_accts: Vec<&pb::AccountStatus> = self
                .accounts()
                .iter()
                .filter(|a| a.provider == provider_id)
                .collect();
            if prov_accts.is_empty() {
                if !matched_selected && provider_id == self.provider_id() {
                    selected = items.len();
                    matched_selected = true;
                }
                items.push(SimpleMenuItem {
                    label: format!("○ {provider_name} ({provider_id}) · setup & sign in"),
                    value: PickerAction::LoginWebProvider {
                        account_id: None,
                        provider_id: provider_id.to_owned(),
                        provider_name,
                    },
                });
            } else {
                for acct in prov_accts {
                    if acct.id.is_empty() {
                        continue;
                    }
                    let account_id = acct.id.as_str();
                    let is_current = account_id == self.session.options.account;
                    if is_current {
                        selected = items.len();
                        matched_selected = true;
                    } else if !matched_selected && provider_id == self.provider_id() {
                        selected = items.len();
                    }
                    let marker = if is_current { "●" } else { "○" };
                    let display = Self::format_account_entry(acct);
                    let state = if acct.state.is_empty() {
                        "unknown"
                    } else {
                        acct.state.as_str()
                    };
                    items.push(SimpleMenuItem {
                        label: format!(
                            "{marker} {provider_name} ({provider_id}) · {display} · {state}"
                        ),
                        value: PickerAction::LoginWebProvider {
                            account_id: Some(account_id.to_owned()),
                            provider_id: provider_id.to_owned(),
                            provider_name: provider_name.clone(),
                        },
                    });
                }
            }
        }

        if items.is_empty() {
            self.log(
                "No web providers available for browser login. Run /provider to configure a provider.",
            );
            return;
        }
        self.composer.completion = None;
        self.clear_mention();
        self.overlay = Some(Overlay::Picker(SimpleMenu::new(
            "Login · choose web provider · ↑↓/jk move · Enter sign in · Esc cancel",
            items,
            selected,
        )));
    }

    pub(in crate::tui) fn login_account_target(&mut self, target: &str, sink: &mut dyn EffectSink) {
        let q = target.trim();
        if let Some((account_id, provider_id)) = self
            .find_account_by_query(q, true)
            .filter(|a| !a.id.is_empty())
            .map(|a| {
                let pid = if a.provider.is_empty() {
                    crate::provider::DEFAULT_PROVIDER_ID.to_owned()
                } else {
                    a.provider.clone()
                };
                (a.id.clone(), pid)
            })
        {
            if self.is_api_provider(&provider_id) {
                self.log(&format!(
                    "Account '{account_id}' uses API provider '{provider_id}' (uses API key, not browser login). Use /provider edit {provider_id}."
                ));
                return;
            }
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            if account_id != self.session.options.account {
                self.switch_provider_with_sink(
                    &account_id,
                    &provider_id,
                    &provider_name,
                    Some(sink),
                );
            }
            self.send(sink, Command::OpenAccountLogin { account_id });
            return;
        }

        if let Some((provider_id, provider_name, is_api)) = self
            .providers()
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(q) || p.name.eq_ignore_ascii_case(q))
            .map(|p| {
                let id = if p.id.is_empty() {
                    q.to_owned()
                } else {
                    p.id.clone()
                };
                let name = if p.name.is_empty() {
                    id.clone()
                } else {
                    p.name.clone()
                };
                (id, name, p.transport == pb::ProviderTransport::Api as i32)
            })
        {
            if is_api {
                self.log(&format!(
                    "Provider '{provider_id}' is an API provider (uses API key, not browser login). Use /provider edit {provider_id}."
                ));
                return;
            }
            if let Some(account_id) = self
                .accounts()
                .iter()
                .find(|a| a.provider == provider_id && !a.id.is_empty())
                .map(|a| a.id.clone())
            {
                if account_id != self.session.options.account {
                    self.switch_provider_with_sink(
                        &account_id,
                        &provider_id,
                        &provider_name,
                        Some(sink),
                    );
                }
                self.send(sink, Command::OpenAccountLogin { account_id });
            } else {
                self.begin_provider_setup(&provider_id, &provider_name, true, sink);
            }
            return;
        }

        if self.accounts().is_empty() && self.providers().is_empty() {
            if !q.contains(['/', '?', '#']) && !q.chars().any(char::is_whitespace) {
                self.send(
                    sink,
                    Command::OpenAccountLogin {
                        account_id: q.to_owned(),
                    },
                );
                return;
            }
            self.log("Account list is still loading; try again in a moment or run /account login.");
            return;
        }

        self.log(&format!(
            "No account or web provider matching '{q}'. Run /account login to choose a web provider."
        ));
    }

    pub(in crate::tui) fn resolve_account_session_target(
        &mut self,
        subcmd: &str,
        target: &str,
    ) -> Option<String> {
        let q = target.trim();
        if q.is_empty() {
            if !self.has_provider() {
                self.log_no_provider_guide(false);
                return None;
            }
            return Some(self.session.options.account.clone());
        }
        if self.accounts().is_empty() {
            if !q.contains(['/', '?', '#']) && !q.chars().any(char::is_whitespace) {
                return Some(q.to_owned());
            }
            self.log("Account list is still loading; try again in a moment or omit TARGET for the active account.");
            return None;
        }
        if let Some(id) = self
            .find_account_by_query(q, true)
            .filter(|a| !a.id.is_empty())
            .map(|a| a.id.clone())
        {
            Some(id)
        } else {
            self.log(&format!(
                "No account matching '{q}'. Usage: /account {subcmd} [TARGET]"
            ));
            None
        }
    }

    pub(in crate::tui) fn apply_account_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let provider_id = self.provider_id().to_owned();
        let provider_name = self.provider_name().to_owned();
        let q = arg.trim();
        if let Some(account_id) = self
            .find_account_by_query(q, false)
            .filter(|a| !a.id.is_empty())
            .map(|a| a.id.clone())
        {
            self.switch_provider_with_sink(&account_id, &provider_id, &provider_name, Some(sink));
        } else if let Some((other_id, other_provider)) = self
            .accounts()
            .iter()
            .find(|a| a.id == q && !a.provider.is_empty())
            .map(|a| (a.id.clone(), a.provider.clone()))
        {
            let name = self.provider_display_name(&other_provider).to_owned();
            self.switch_provider_with_sink(&other_id, &other_provider, &name, Some(sink));
        } else {
            self.log(&format!(
                "No account matching '{arg}' for {provider_name}. Run /account to choose or `/account add`."
            ));
        }
    }

    /// Parses `/account add [ID] [--provider P] [--label L...] [--no-login]`.
    pub(in crate::tui) fn parse_account_add_args(
        &self,
        args: &str,
    ) -> std::result::Result<(String, Option<String>, Option<String>, bool), String> {
        let mut provider = self.provider_id().to_owned();
        let (mut id, mut label, mut login) = (None, Vec::<&str>::new(), true);
        let mut in_label = false;
        let mut it = args.split_whitespace();
        while let Some(tok) = it.next() {
            match tok {
                "--no-login" => {
                    login = false;
                    in_label = false;
                }
                "--provider" => {
                    provider = it.next().ok_or("--provider needs a value")?.to_owned();
                    in_label = false;
                }
                "--label" => {
                    in_label = true;
                    label.clear();
                }
                t if t.starts_with("--") => return Err(format!("Unknown option '{t}'.")),
                t if in_label => label.push(t),
                t if id.is_none() => id = Some(t.to_owned()),
                t => return Err(format!("Unexpected argument '{t}'.")),
            }
        }
        if let Some(id) = &id {
            if id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
            {
                return Err("Account ID may only contain [a-z0-9_-].".into());
            }
        }
        let label = (!label.is_empty()).then(|| label.join(" "));
        Ok((provider, id, label, login))
    }

    pub(in crate::tui) fn add_account(
        &mut self,
        provider_id: &str,
        account_id: Option<String>,
        label: Option<String>,
        login: bool,
        sink: &mut dyn EffectSink,
    ) {
        let Some(provider) = self.provider_info(provider_id) else {
            self.log(&format!("Unknown provider '{provider_id}'. Run /provider."));
            return;
        };
        let is_web = provider.transport != pb::ProviderTransport::Api as i32;
        let provider_name = self.provider_display_name(provider_id).to_owned();
        self.activity = Activity::Loading;
        self.log(&format!(
            "Adding account for {provider_name} ({provider_id})…"
        ));
        self.send(
            sink,
            Command::AddAccount {
                provider_id: provider_id.to_owned(),
                provider_name,
                account_id,
                label,
                open_login: is_web && login,
            },
        );
    }

    pub(in crate::tui) fn rename_account(
        &mut self,
        account_id: &str,
        provider_id: &str,
        label: String,
        sink: &mut dyn EffectSink,
    ) {
        self.activity = Activity::Loading;
        self.send(
            sink,
            Command::rpc(
                RpcTag::RenameAccount {
                    account_id: account_id.to_owned(),
                },
                RpcRequest::UpsertAccount(pb::UpsertAccountRequest {
                    id: Some(account_id.to_owned()),
                    provider: provider_id.to_owned(),
                    label: Some(label),
                    identity: None,
                    credentials: None,
                    set_active: false,
                }),
            ),
        );
    }

    pub(in crate::tui) fn rename_account_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            let current_id = self.session.options.account.clone();
            let current_provider = self.provider_id().to_owned();
            self.open_account_rename_prompt(&current_id, &current_provider);
            return;
        }
        let current_provider = self.provider_id().to_owned();
        let (account_id, provider_id, raw_label) = match trimmed.split_once(char::is_whitespace) {
            Some((first, rest)) if !rest.trim().is_empty() => {
                if let Some((id, prov)) = self
                    .find_account_by_query(first, false)
                    .or_else(|| self.accounts().iter().find(|a| a.id == first))
                    .filter(|a| !a.id.is_empty() && !a.provider.is_empty())
                    .map(|a| (a.id.clone(), a.provider.clone()))
                {
                    (id, prov, rest.trim())
                } else {
                    (
                        self.session.options.account.clone(),
                        current_provider,
                        trimmed,
                    )
                }
            }
            _ => (
                self.session.options.account.clone(),
                current_provider,
                trimmed,
            ),
        };
        let label = if raw_label == "--clear" {
            String::new()
        } else {
            raw_label.to_owned()
        };
        self.rename_account(&account_id, &provider_id, label, sink);
    }

    pub(in crate::tui) fn remove_account_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let current = self.provider_id().to_owned();
        let q = arg.trim();
        let found = self
            .accounts()
            .iter()
            .filter(|a| a.id == q)
            .min_by_key(|a| a.provider != current)
            .map(|a| a.id.clone());
        match found {
            Some(id) => self.send(
                sink,
                Command::rpc(
                    RpcTag::RemoveAccount(id.clone()),
                    RpcRequest::DeleteAccount(pb::AccountRef { account_id: id }),
                ),
            ),
            None => self.log(&format!("No account '{q}'. Run /account to list accounts.")),
        }
    }

    pub(in crate::tui) fn handle_account_added(
        &mut self,
        status: pb::HostStatus,
        account_id: String,
        provider_id: String,
        provider_name: String,
        login_error: Option<String>,
    ) {
        self.set_idle_if_inactive();
        self.apply_status(status);
        self.switch_provider(&account_id, &provider_id, &provider_name);
        self.log(&format!("Account '{account_id}' added."));
        if let Some(err) = login_error {
            self.log_error(&format!(
                "Account '{account_id}' created, but opening login failed: {err}"
            ));
        } else if self.provider_allows_anonymous(&provider_id)
            && self
                .account()
                .is_none_or(|a| a.login.as_ref().is_none_or(|l| l.state.is_empty()))
        {
            self.log(&format!(
                "Ready to use {provider_name} in anonymous mode. If you use a free or paid account, run /account view to sign in, then /model refresh."
            ));
        }
    }

    pub(in crate::tui) fn handle_account_session_refreshed(
        &mut self,
        account_id: String,
        seq: u64,
        result: std::result::Result<pb::AccountSessionStatus, String>,
    ) -> bool {
        let is_current = self
            .active_refresh
            .is_some_and(|(active_seq, _)| active_seq == seq)
            && account_id == self.session.options.account;
        if !is_current {
            return false;
        }
        self.active_refresh = None;
        match result {
            Ok(session) => {
                self.finish_loading_if_idle();
                self.log_account_session(&session);
            }
            Err(error) => self.error(&error),
        }
        true
    }
}
