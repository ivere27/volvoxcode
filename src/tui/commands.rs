//! Slash commands, completion, interactive menus, and submission handling.
use super::{
    debug_log::DebugLogger,
    editor::Editor,
    layout::{
        AfterTurnPolicy, InspectorConfig, InspectorMode, INSPECTOR_MAX_WIDTH_PCT,
        INSPECTOR_MIN_WIDTH_PCT,
    },
    markdown::Face,
    model_picker::{self, ModelChoice},
    reducer::{EffectSink, State},
    theme,
    transcript::clip,
    worker::{Command, Update},
};
use crossterm::event::{self, KeyCode, KeyModifiers};
use serde_json::Value;
use std::time::Instant;

pub(super) const COMMANDS: &[(&str, &str)] = &[
    ("/help", "Keyboard shortcuts and commands"),
    (
        "/mode",
        "Switch between Chat mode (default), Agent mode (Y/N review), and --yolo",
    ),
    (
        "/temp",
        "Toggle anonymous temporary chat (no history saved on server; persisted)",
    ),
    (
        "/copy",
        "Copy the last assistant response, including Markdown",
    ),
    (
        "/provider",
        "Configure or select AI providers (/provider [add|edit|test|remove])",
    ),
    (
        "/account",
        "Manage accounts & web sessions (login|view|hide|refresh|status|add|rename|remove|clear-history)",
    ),
    ("/model", "Choose the model for the next turn"),
    (
        "/usage",
        "Check provider token usage, balances, and web account quota limits",
    ),
    (
        "/cache",
        "Storage usage and cleanup; /cache prune [DAYS] [--dry-run] (default: 7)",
    ),
    (
        "/status",
        "Runtime health, clients, jobs, browser connection, model and workspace",
    ),
    ("/theme", "Choose a terminal color palette"),
    (
        "/inspector",
        "Configure Tool Inspector layout (inline|side|off, width, after-turn, follow)",
    ),
    (
        "/thoughts",
        "Browse, search, analyze, and configure CoT thoughts (all|search|stats|retention|display|prune)",
    ),
    (
        "/browser",
        "Control external web pages: open, snapshot, screenshot, click, fill, tabs, close; /browser help",
    ),
    ("/resume", "Reopen or delete saved conversations"),
    (
        "/workspace",
        "Switch active workspace (coding project, notebook, or personal; alias: /ws)",
    ),
    ("/new", "Start a fresh conversation"),
    ("/clear", "Clear the screen and start fresh"),
    (
        "/permissions",
        "Configure tool permissions and shell rules (rules|allow|deny|rm-allow|rm-deny)",
    ),
    (
        "/sandbox",
        "Open sandbox picker or switch preset (status|help|default|auto|read-only|strict|net off|allowlist|public)",
    ),
    (
        "/pace",
        "Set anti-bot humanization pace (/pace fast|low|high|os)",
    ),
    (
        "/prompts",
        "Show or initialize editable prompt/tool description files and AGENTS.md",
    ),
    (
        "/debug",
        "Set debug verbosity level (/debug 0|1|2 or /debug off|info|trace)",
    ),
    ("/exit", "Exit and stop this application's running work"),
];

pub(super) struct ShortcutSection {
    pub title: &'static str,
    pub subtitle: Option<&'static str>,
    pub highlight_key: bool,
    pub items: &'static [(&'static str, &'static str)],
}

pub(super) const SHORTCUT_SECTIONS: &[ShortcutSection] = &[
    ShortcutSection {
        title: "Composer & Editing",
        subtitle: None,
        highlight_key: true,
        items: &[
            ("Enter", "Send message or steer active turn"),
            ("Alt/Shift+Enter", "Insert newline (Ctrl+J also works)"),
            ("↑ / ↓", "Move line, or recall prompt history"),
            ("Ctrl+A / E", "Line start / end (Home / End)"),
            ("Ctrl/Alt+←/→", "Word/path move (Alt+B / Alt+F)"),
            ("Ctrl+U / K", "Delete to line start / end"),
            ("Ctrl+W", "Delete word (Ctrl/Alt+Bksp block)"),
            ("Ctrl+V", "Paste clipboard (folds >1,000c)"),
            ("Alt+E", "Expand folded paste block at cursor"),
        ],
    },
    ShortcutSection {
        title: "Mentions & Completion",
        subtitle: None,
        highlight_key: true,
        items: &[
            ("Tab", "Complete /command or @[path] mention"),
            ("@[path]", "Attach file (supports spaces & [])"),
            ("@[git:diff+]", "Unstaged git diff (+ AST context)"),
            ("@[git:staged+]", "Staged git diff (+ AST context)"),
            ("@[git:<ref>+]", "Commit patch (+ AST context)"),
        ],
    },
    ShortcutSection {
        title: "Modes & Session",
        subtitle: None,
        highlight_key: true,
        items: &[
            ("Shift+Tab", "Toggle Chat / Agent (or --yolo)"),
            ("Y / A / N", "Approve / always / reject tool (empty input)"),
            ("Esc", "Close popup/sel or interrupt turn"),
            ("Ctrl+C", "Interrupt, clear draft, or 2× exit"),
            ("Ctrl+D", "Exit when empty / delete forward"),
            ("?", "Toggle shortcuts panel (empty input)"),
        ],
    },
    ShortcutSection {
        title: "Scroll & Tool Inspector",
        subtitle: None,
        highlight_key: true,
        items: &[
            ("Wheel / PgUp·Dn", "Scroll pane; drag to select & copy"),
            ("← / → (empty)", "Prev / next tool (→ resumes Follow)"),
            ("Ctrl+O", "Fullscreen Inspector / Thought zoom"),
            ("Alt+I / Alt+L", "Toggle Inspector / live Follow feed"),
            ("Alt+T", "Toggle latest Thought summary/expanded"),
            ("Alt+Shift+T", "Toggle global Thoughts expanded/minimal"),
            ("Alt+↑ / ↓", "Scroll Inspector (Alt+PgUp / PgDn)"),
        ],
    },
];

pub(super) const SHORTCUT_QUICK_COMMANDS: ShortcutSection = ShortcutSection {
    title: "Quick Commands",
    subtitle: Some("/help for full list"),
    highlight_key: false,
    items: &[
        ("/mode /model", "Switch mode, model, /temp, /permissions"),
        ("/resume /new", "Reopen, /clear, or /copy last reply"),
        ("/inspector", "Layout, /thoughts, /status, /usage, /theme"),
    ],
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PermissionKind {
    Read,
    Edit,
    Shell,
    Browser,
    Subagent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InspectorField {
    Mode,
    Width,
    AfterTurn,
    Follow,
}

pub(super) enum Selection {
    Provider {
        account_id: String,
        provider_id: String,
        provider_name: String,
    },
    Account {
        account_id: String,
        provider_id: String,
        provider_name: String,
    },
    SetupProvider {
        provider_id: String,
        provider_name: String,
    },
    LoginWebProvider {
        account_id: Option<String>,
        provider_id: String,
        provider_name: String,
    },
    #[allow(dead_code)]
    AddAccount {
        provider_id: String,
        provider_name: String,
    },
    AddAccountProvider {
        provider_id: String,
        provider_name: String,
    },
    DeleteAccount(String),
    AddApiProvider,
    Model(ModelChoice),
    Theme(theme::Theme),
    Inspector {
        field: InspectorField,
        config: InspectorConfig,
    },
    Resume(String),
    DeleteConversation(String),
    CancelDelete,
    Mode {
        agent: bool,
        yolo: bool,
    },
    Temporary(bool),
    Permission {
        kind: PermissionKind,
        policy: Box<crate::agent::sandbox::ExecutionPolicy>,
    },
    SandboxPreset(Box<crate::agent::sandbox::ExecutionPolicy>),
    #[allow(dead_code)]
    Shell(bool),
    Pace(crate::gemini::HumanPace),
    Debug(u8),
    Workspace {
        id: String,
        name: String,
        root_path: Option<String>,
        profile_id: String,
    },
    UserQuestionOption {
        interaction_id: String,
        option_id: String,
        label: String,
    },
}

pub(super) struct Choice {
    pub label: String,
    pub value: Selection,
}

pub(super) struct Menu {
    pub title: String,
    pub choices: Vec<Choice>,
    pub selected: usize,
}

pub(super) struct HistoryClearConfirmation {
    pub account: String,
    pub provider: String,
    pub typed: String,
}

/// Single-line UTF-8 text input with cursor movement for TUI prompts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct LineInput {
    pub text: String,
    /// Byte offset into `text`, always on a UTF-8 char boundary.
    pub cursor: usize,
}

impl LineInput {
    pub(super) fn new(text: String) -> Self {
        let cursor = text.len();
        Self { text, cursor }
    }

    pub(super) fn as_str(&self) -> &str {
        &self.text
    }

    pub(super) fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
    }

    pub(super) fn insert_char(&mut self, ch: char, max_chars: usize) {
        if !ch.is_control() && self.text.chars().count() < max_chars {
            self.text.insert(self.cursor, ch);
            self.cursor += ch.len_utf8();
        }
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.remove(idx);
            self.cursor = idx;
        }
    }

    pub(super) fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub(super) fn move_left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = idx;
        }
    }

    pub(super) fn move_right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub(super) fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub(super) fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub(super) fn cursor_width(&self) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.text[..self.cursor].width()
    }
}

pub(super) struct AccountRenamePrompt {
    pub account_id: String,
    pub provider_id: String,
    pub label: LineInput,
}

impl AccountRenamePrompt {
    pub(super) fn push_char(&mut self, ch: char) {
        self.label.insert_char(ch, 64);
    }
}

pub(super) struct AccountAddPrompt {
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

    pub(super) fn push_char(&mut self, ch: char) {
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
}

const SUBCOMMANDS: &[(&str, &[&str])] = &[
    (
        "/account",
        &[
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
    ),
    (
        "/browser",
        &[
            "open",
            "tabs",
            "use",
            "snapshot",
            "screenshot",
            "navigate",
            "back",
            "forward",
            "reload",
            "click",
            "fill",
            "type",
            "press",
            "click-point",
            "wheel",
            "select",
            "scroll",
            "wait",
            "close",
            "reset",
            "help",
        ],
    ),
    ("/mode", &["chat", "agent", "yolo"]),
    ("/temp", &["on", "off"]),
    ("/provider", &["add", "edit", "test", "remove"]),
    ("/model", &["refresh", "default"]),
    (
        "/thoughts",
        &[
            "all",
            "search",
            "stats",
            "display",
            "retention",
            "preview",
            "prune",
            "config",
        ],
    ),
    ("/prompts", &["status", "init"]),
    (
        "/permissions",
        &[
            "readonly", "strict", "default", "all", "rules", "allow", "deny", "rm-allow", "rm-deny",
        ],
    ),
    (
        "/sandbox",
        &["status", "default", "read-only", "strict", "net"],
    ),
    (
        "/inspector",
        &[
            "inline", "side", "off", "fit", "collapse", "keep", "follow", "manual",
        ],
    ),
    ("/pace", &["fast", "low", "high", "os"]),
    ("/cache", &["stats", "prune"]),
    ("/debug", &["off", "info", "trace"]),
];

pub(super) struct Completion {
    pub start: usize,
    pub end: usize,
    pub values: Vec<String>,
}

pub(super) struct CompletionCycle {
    pub start: usize,
    pub end: usize,
    pub values: Vec<String>,
    pub index: usize,
    pub expected_text: String,
    pub expected_cursor: usize,
}

pub(super) fn complete(editor: &Editor, _workspace: &std::path::Path) -> Option<Completion> {
    if editor.is_literal_before_cursor() {
        return None;
    }
    let prefix = &editor.text[..editor.cursor];
    if !prefix.starts_with('/') {
        return None;
    }
    if !prefix.contains(char::is_whitespace) {
        return Some(Completion {
            start: 0,
            end: editor.cursor,
            values: COMMANDS
                .iter()
                .filter(|(s, _)| s.starts_with(prefix))
                .map(|(s, _)| format!("{s} "))
                .collect(),
        });
    }
    if let Some(ws) = prefix.find(char::is_whitespace) {
        let cmd = &prefix[..ws];
        let after_ws = &prefix[ws..];
        let trimmed_len = after_ws.len() - after_ws.trim_start().len();
        let sub_start = ws + trimmed_len;
        let sub_prefix = &prefix[sub_start..];
        if !sub_prefix.contains(char::is_whitespace) && !sub_prefix.starts_with('@') {
            if let Some((_, subs)) = SUBCOMMANDS.iter().find(|(c, _)| *c == cmd) {
                let values: Vec<String> = subs
                    .iter()
                    .filter(|s| s.starts_with(sub_prefix))
                    .map(|s| format!("{s} "))
                    .collect();
                if !values.is_empty() {
                    return Some(Completion {
                        start: sub_start,
                        end: editor.cursor,
                        values,
                    });
                }
            }
        }
    }
    None
}

impl State {
    pub(super) fn tab_complete_command(&mut self) {
        if let Some(cycle) = &mut self.completion_cycle {
            if self.editor.text == cycle.expected_text
                && self.editor.cursor == cycle.expected_cursor
                && !cycle.values.is_empty()
            {
                cycle.index = (cycle.index + 1) % cycle.values.len();
                let value = cycle.values[cycle.index].clone();
                self.editor.replace(cycle.start..cycle.end, &value);
                cycle.end = self.editor.cursor;
                cycle.expected_text = self.editor.text.clone();
                cycle.expected_cursor = self.editor.cursor;
                return;
            }
        }
        self.completion_cycle = None;
        if let Some(c) = complete(&self.editor, &self.options.workspace) {
            if let Some(value) = c.values.first().cloned() {
                self.editor.replace(c.start..c.end, &value);
                if c.values.len() > 1 {
                    self.completion_cycle = Some(CompletionCycle {
                        start: c.start,
                        end: self.editor.cursor,
                        values: c.values,
                        index: 0,
                        expected_text: self.editor.text.clone(),
                        expected_cursor: self.editor.cursor,
                    });
                }
            }
        }
    }

    pub(super) fn open_history_clear(&mut self) {
        if self.busy() {
            self.log("Finish the current task before deleting web chat history.");
            return;
        }
        self.history_clear_confirmation = Some(HistoryClearConfirmation {
            account: self.options.account.clone(),
            provider: self.provider_name().trim_end_matches(" Web").to_owned(),
            typed: String::new(),
        });
        self.completion = None;
        self.clear_mention();
    }

    pub(super) fn open_account_add_provider_picker(&mut self, default_provider: &str) {
        let providers: Vec<(String, String)> = self.status["providers"]
            .as_array()
            .map(|ps| {
                ps.iter()
                    .filter_map(|p| {
                        let id = p["id"].as_str()?;
                        let name = p["name"].as_str().unwrap_or(id);
                        Some((id.to_owned(), name.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if providers.is_empty() {
            self.log("No providers available. Run /provider.");
            return;
        }
        let selected = providers
            .iter()
            .position(|(id, _)| id == default_provider)
            .unwrap_or(0);
        let choices = providers
            .into_iter()
            .map(|(provider_id, provider_name)| Choice {
                label: format!("{provider_name} ({provider_id})"),
                value: Selection::AddAccountProvider {
                    provider_id,
                    provider_name,
                },
            })
            .collect();
        self.completion = None;
        self.clear_mention();
        self.menu = Some(Menu {
            title: "Add account · choose provider · ↑↓/jk move · Enter select · Esc cancel".into(),
            choices,
            selected,
        });
    }

    pub(super) fn open_account_add_prompt(&mut self, provider_id: &str, provider_name: &str) {
        self.menu = None;
        self.completion = None;
        self.clear_mention();
        self.account_add_prompt = Some(AccountAddPrompt {
            provider_id: provider_id.to_owned(),
            provider_name: provider_name.to_owned(),
            id: LineInput::default(),
            label: LineInput::default(),
            field: 0,
        });
    }

    pub(super) fn open_account_rename_prompt(&mut self, account_id: &str, provider_id: &str) {
        let current_label = self.status["accounts"]
            .as_array()
            .and_then(|accts| accts.iter().find(|a| a["id"].as_str() == Some(account_id)))
            .and_then(|a| a["label"].as_str())
            .unwrap_or("")
            .to_owned();
        self.menu = None;
        self.completion = None;
        self.clear_mention();
        self.account_rename_prompt = Some(AccountRenamePrompt {
            account_id: account_id.to_owned(),
            provider_id: provider_id.to_owned(),
            label: LineInput::new(current_label),
        });
    }

    pub(super) fn account_rename_paste(&mut self, text: &str) {
        if let Some(p) = self.account_rename_prompt.as_mut() {
            for ch in text.chars() {
                p.push_char(ch);
            }
        }
    }

    pub(super) fn account_rename_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(p) = self.account_rename_prompt.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.account_rename_prompt = None,
            KeyCode::Char('c' | 'd') if ctrl => self.account_rename_prompt = None,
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
                self.account_rename_prompt = None;
                if self.busy() {
                    self.log("Interrupt the current task before managing accounts.");
                    return;
                }
                self.rename_account(&account_id, &provider_id, label, sink);
            }
            _ => {}
        }
    }

    pub(super) fn account_add_paste(&mut self, text: &str) {
        if let Some(p) = self.account_add_prompt.as_mut() {
            for ch in text.chars() {
                p.push_char(ch);
            }
        }
    }

    pub(super) fn account_add_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(p) = self.account_add_prompt.as_mut() else {
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.account_add_prompt = None,
            KeyCode::Char('c' | 'd') if ctrl => self.account_add_prompt = None,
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
                self.account_add_prompt = None;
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

    pub(super) fn history_clear_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(confirmation) = self.history_clear_confirmation.as_mut() else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.history_clear_confirmation = None,
            KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.history_clear_confirmation = None;
            }
            KeyCode::Backspace => {
                confirmation.typed.pop();
            }
            KeyCode::Char(ch)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                    && !ch.is_control()
                    && confirmation.typed.len() < 32 =>
            {
                confirmation.typed.push(ch);
            }
            KeyCode::Enter if confirmation.typed.is_empty() => {
                self.history_clear_confirmation = None;
            }
            KeyCode::Enter if confirmation.typed == "DELETE" && key.modifiers.is_empty() => {
                let account = confirmation.account.clone();
                self.history_clear_confirmation = None;
                if self.busy() {
                    self.log("Finish the current task before deleting web chat history.");
                    return;
                }
                self.menu = None;
                self.resume_menu = None;
                self.resume_notice = None;
                self.clearing_web_history = true;
                self.phase = "loading".into();
                if let Err(error) = sink.send_command(Command::ClearWebHistory(account)) {
                    self.update(Update::WebHistoryError(
                        format!("could not queue history cleanup: {error}"),
                        true,
                    ));
                }
            }
            _ => {}
        }
    }

    pub(super) fn open_models(&mut self) {
        let mut choices = Vec::new();
        let mut selected = 0;
        let mut matched_current = false;
        if let Some(models) = self.catalog["models"].as_array() {
            for model in models.iter().filter(|m| m["locked"] != true) {
                let Some(id) = model["mode_id"].as_str() else {
                    continue;
                };
                let is_current = self.options.model.as_deref() == Some(id)
                    || (self.options.model.is_none() && model["selected"] == true);
                if is_current {
                    selected = choices.len();
                    matched_current = true;
                }
                let levels = self.catalog["model_thinking"]
                    .get(id)
                    .unwrap_or(&Value::Null);
                choices.push(Choice {
                    label: model_picker::title(model),
                    value: Selection::Model(
                        ModelChoice::new(Some(id.into()), levels, self.options.thinking.as_deref())
                            .with_current(is_current),
                    ),
                });
            }
        }
        let default_is_current = !matched_current && self.options.model.is_none();
        if default_is_current {
            selected = choices.len();
        }
        let default_label = if self.is_api_provider(self.provider_id()) {
            match self.provider_default_model(self.provider_id()) {
                Some(model) => format!("Provider default ({model})"),
                None => "Provider default".into(),
            }
        } else {
            "Web default".into()
        };
        choices.push(Choice {
            label: default_label,
            value: Selection::Model(
                ModelChoice::new(
                    None,
                    &self.catalog["thinking"],
                    self.options.thinking.as_deref(),
                )
                .with_current(default_is_current),
            ),
        });
        self.menu = Some(Menu {
            title: "Model · ↑↓ model · ←→ thinking · Enter apply · Esc cancel".into(),
            choices,
            selected,
        });
    }

    pub(super) fn open_providers(&mut self) {
        self.open_providers_focused(None);
    }

    pub(super) fn open_providers_focused(&mut self, focus_provider_id: Option<&str>) {
        let mut choices = Vec::new();
        let mut selected = 0;
        let mut matched_focus = false;
        let mut configured_providers = std::collections::HashSet::new();
        if let Some(accounts) = self.status["accounts"].as_array() {
            for acct in accounts {
                let Some(account_id) = acct["id"].as_str() else {
                    continue;
                };
                let provider_id = acct["provider"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID);
                configured_providers.insert(provider_id.to_owned());
                let provider_name = self.provider_display_name(provider_id).to_owned();
                let state_str = if self.is_provider_registered(provider_id) {
                    acct["state"].as_str().unwrap_or("unknown")
                } else {
                    "unregistered"
                };
                if let Some(target_pid) = focus_provider_id {
                    if !matched_focus && provider_id == target_pid {
                        selected = choices.len();
                        matched_focus = true;
                    }
                } else if account_id == self.options.account {
                    selected = choices.len();
                }
                let display = Self::format_account_entry(acct);
                choices.push(Choice {
                    label: format!(
                        "{provider_name} ({provider_id}) · account {display} · {state_str}"
                    ),
                    value: Selection::Provider {
                        account_id: account_id.to_owned(),
                        provider_id: provider_id.to_owned(),
                        provider_name,
                    },
                });
            }
        }
        if let Some(providers) = self.status["providers"].as_array() {
            for prov in providers {
                let Some(provider_id) = prov["id"].as_str() else {
                    continue;
                };
                if configured_providers.contains(provider_id) {
                    continue;
                }
                let provider_name = prov["name"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(provider_id)
                    .to_owned();
                if let Some(target_pid) = focus_provider_id {
                    if !matched_focus && provider_id == target_pid {
                        selected = choices.len();
                        matched_focus = true;
                    }
                }
                choices.push(Choice {
                    label: format!("{provider_name} ({provider_id}) · setup & sign in"),
                    value: Selection::SetupProvider {
                        provider_id: provider_id.to_owned(),
                        provider_name,
                    },
                });
            }
        }
        choices.push(Choice {
            label: "+ Add API Provider…".into(),
            value: Selection::AddApiProvider,
        });
        self.menu = Some(Menu {
            title: "Provider & account · Enter switch · e edit · t test · d remove · Esc close"
                .into(),
            choices,
            selected,
        });
    }

    pub(super) fn open_add_provider_form(&mut self) {
        if self.busy() {
            self.log("Interrupt the current task before adding a provider.");
            return;
        }
        self.menu = None;
        self.completion = None;
        self.clear_mention();
        self.provider_form = Some(super::provider_form::ProviderFormState::new_add());
    }

    pub(super) fn open_edit_provider_form(&mut self, provider_id: &str) {
        if self.busy() {
            self.log("Interrupt the current task before editing a provider.");
            return;
        }
        let Some(prov) = self.status["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(provider_id)))
            .cloned()
        else {
            self.log(&format!("Unknown provider '{provider_id}'."));
            return;
        };
        if prov["transport"].as_str() != Some("api") {
            self.log(&format!(
                "Provider '{provider_id}' is a web provider; only API providers can be edited here."
            ));
            return;
        }
        let acct = self.status["accounts"]
            .as_array()
            .and_then(|accts| {
                accts
                    .iter()
                    .find(|a| a["provider"].as_str() == Some(provider_id))
            })
            .cloned();
        self.menu = None;
        self.completion = None;
        self.clear_mention();
        self.provider_form = Some(super::provider_form::ProviderFormState::from_existing(
            &prov,
            acct.as_ref(),
        ));
    }

    pub(super) fn provider_menu_action(&mut self, action: char, sink: &mut dyn EffectSink) -> bool {
        let selected_provider_id = self.menu.as_ref().and_then(|menu| {
            menu.choices
                .get(menu.selected)
                .and_then(|choice| match &choice.value {
                    Selection::Provider { provider_id, .. }
                    | Selection::SetupProvider { provider_id, .. } => Some(provider_id.clone()),
                    _ => None,
                })
        });
        let Some(provider_id) = selected_provider_id else {
            return false;
        };
        match action {
            'e' => {
                self.open_edit_provider_form(&provider_id);
                true
            }
            't' => {
                self.menu = None;
                self.phase = "loading".into();
                self.log(&format!("Testing provider '{provider_id}'…"));
                self.send(sink, Command::TestProvider(provider_id));
                true
            }
            'd' => {
                let is_api = self.status["providers"]
                    .as_array()
                    .and_then(|ps| {
                        ps.iter()
                            .find(|p| p["id"].as_str() == Some(provider_id.as_str()))
                    })
                    .is_some_and(|p| p["transport"].as_str() == Some("api"));
                if !is_api {
                    self.log(&format!(
                        "Built-in web provider '{provider_id}' cannot be removed from here."
                    ));
                    return true;
                }
                self.menu = None;
                self.phase = "loading".into();
                self.send(sink, Command::RemoveProvider(provider_id));
                true
            }
            _ => false,
        }
    }

    pub(super) fn provider_form_key(&mut self, key: event::KeyEvent, sink: &mut dyn EffectSink) {
        if key.kind != event::KeyEventKind::Press {
            return;
        }
        let Some(form) = self.provider_form.as_mut() else {
            return;
        };
        let action = form.handle_key(key);
        self.dispatch_provider_form_action(action, sink);
    }

    pub(super) fn provider_form_paste(&mut self, text: &str, sink: &mut dyn EffectSink) {
        let Some(form) = self.provider_form.as_mut() else {
            return;
        };
        let action = form.handle_paste(text);
        self.dispatch_provider_form_action(action, sink);
    }

    fn dispatch_provider_form_action(
        &mut self,
        action: super::provider_form::FormAction,
        sink: &mut dyn EffectSink,
    ) {
        use super::provider_form::FormAction;
        match action {
            FormAction::None => {}
            FormAction::Cancel => {
                self.provider_form = None;
                self.open_providers();
            }
            FormAction::Probe {
                seq,
                request,
                fallback_v1_url,
            } => {
                self.send(
                    sink,
                    Command::ProbeProviderCandidate {
                        seq,
                        request,
                        fallback_v1_url,
                    },
                );
            }
            FormAction::Save(payload) => {
                self.send(
                    sink,
                    Command::SaveProvider {
                        provider_id: payload.provider_id,
                        upsert_provider: payload.upsert_provider,
                        extra_account: payload.extra_account,
                    },
                );
            }
        }
    }

    pub(super) fn apply_provider_arg(&mut self, arg: &str, sink: Option<&mut dyn EffectSink>) {
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let chosen = accounts
            .iter()
            .find(|a| a["id"].as_str() == Some(arg))
            .or_else(|| {
                let mut matching = accounts
                    .iter()
                    .filter(|a| a["provider"].as_str() == Some(arg));
                matching
                    .clone()
                    .find(|a| a["state"].as_str() == Some("ready"))
                    .or_else(|| matching.next())
            });
        if let Some(account_id) = chosen.and_then(|acct| {
            acct["id"].as_str().map(|id| {
                let provider_id = acct["provider"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID)
                    .to_owned();
                (id.to_owned(), provider_id)
            })
        }) {
            let (account_id, provider_id) = account_id;
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            self.switch_provider_with_sink(&account_id, &provider_id, &provider_name, sink);
            return;
        }
        if let Some((provider_id, provider_name)) =
            self.status["providers"].as_array().and_then(|ps| {
                ps.iter()
                    .find(|p| {
                        p["id"].as_str() == Some(arg)
                            || p["name"]
                                .as_str()
                                .is_some_and(|n| n.eq_ignore_ascii_case(arg))
                    })
                    .and_then(|p| {
                        let id = p["id"].as_str()?.to_owned();
                        let name = p["name"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(&id)
                            .to_owned();
                        Some((id, name))
                    })
            })
        {
            if let Some(sink) = sink {
                self.begin_provider_setup(&provider_id, &provider_name, false, sink);
            } else {
                self.menu = Some(Menu {
                    title: "Setup provider".into(),
                    choices: vec![Choice {
                        label: format!("{provider_name} ({provider_id}) · setup & sign in"),
                        value: Selection::SetupProvider {
                            provider_id,
                            provider_name,
                        },
                    }],
                    selected: 0,
                });
            }
        } else {
            self.log(&format!(
                "Unknown provider or account '{arg}'. Run /provider to choose or set up a provider."
            ));
        }
    }

    pub(super) fn open_accounts(&mut self) {
        let provider_id = self.provider_id().to_owned();
        let provider_name = self.provider_name().to_owned();
        let mut choices = Vec::new();
        let mut selected = 0;
        if let Some(accounts) = self.status["accounts"].as_array() {
            for acct in accounts
                .iter()
                .filter(|a| a["provider"].as_str() == Some(provider_id.as_str()))
            {
                let Some(account_id) = acct["id"].as_str() else {
                    continue;
                };
                let current = account_id == self.options.account;
                if current {
                    selected = choices.len();
                }
                let marker = if current { "●" } else { "○" };
                let display = Self::format_account_entry(acct);
                let state = acct["state"].as_str().unwrap_or("unknown");
                choices.push(Choice {
                    label: format!("{marker} {display} · {state}"),
                    value: Selection::Account {
                        account_id: account_id.to_owned(),
                        provider_id: provider_id.clone(),
                        provider_name: provider_name.clone(),
                    },
                });
            }
        }
        choices.push(Choice {
            label: "+ Add account…".into(),
            value: Selection::AddAccount {
                provider_id: provider_id.clone(),
                provider_name: provider_name.clone(),
            },
        });
        self.menu = Some(Menu {
            title: format!(
                "Accounts · {provider_name} · Enter switch · e rename · d remove · Esc close"
            ),
            choices,
            selected,
        });
    }

    pub(super) fn open_account_login_picker(&mut self) {
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let providers = self.status["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut choices = Vec::new();
        let mut selected = 0usize;
        let mut matched_selected = false;

        for prov in providers {
            if prov["transport"].as_str() == Some("api") {
                continue;
            }
            let Some(provider_id) = prov["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let provider_name = prov["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(provider_id)
                .to_owned();
            let prov_accts: Vec<&Value> = accounts
                .iter()
                .filter(|a| a["provider"].as_str() == Some(provider_id))
                .collect();
            if prov_accts.is_empty() {
                if !matched_selected && provider_id == self.provider_id() {
                    selected = choices.len();
                    matched_selected = true;
                }
                choices.push(Choice {
                    label: format!("○ {provider_name} ({provider_id}) · setup & sign in"),
                    value: Selection::LoginWebProvider {
                        account_id: None,
                        provider_id: provider_id.to_owned(),
                        provider_name,
                    },
                });
            } else {
                for acct in prov_accts {
                    let Some(account_id) = acct["id"].as_str().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let is_current = account_id == self.options.account;
                    if is_current {
                        selected = choices.len();
                        matched_selected = true;
                    } else if !matched_selected && provider_id == self.provider_id() {
                        selected = choices.len();
                    }
                    let marker = if is_current { "●" } else { "○" };
                    let display = Self::format_account_entry(acct);
                    let state = acct["state"].as_str().unwrap_or("unknown");
                    choices.push(Choice {
                        label: format!(
                            "{marker} {provider_name} ({provider_id}) · {display} · {state}"
                        ),
                        value: Selection::LoginWebProvider {
                            account_id: Some(account_id.to_owned()),
                            provider_id: provider_id.to_owned(),
                            provider_name: provider_name.clone(),
                        },
                    });
                }
            }
        }

        if choices.is_empty() {
            self.log(
                "No web providers available for browser login. Run /provider to configure a provider.",
            );
            return;
        }
        self.completion = None;
        self.clear_mention();
        self.menu = Some(Menu {
            title: "Login · choose web provider · ↑↓/jk move · Enter sign in · Esc cancel".into(),
            choices,
            selected,
        });
    }

    fn login_account_target(&mut self, target: &str, sink: &mut dyn EffectSink) {
        let q = target.trim();
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let providers = self.status["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let current_provider = self.provider_id().to_owned();
        let provider_accts: Vec<&Value> = accounts
            .iter()
            .filter(|a| a["provider"].as_str() == Some(current_provider.as_str()))
            .collect();
        let matched_account = provider_accts
            .iter()
            .copied()
            .find(|a| a["id"].as_str() == Some(q))
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["identity"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["label"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                let prefix_matches: Vec<&Value> = provider_accts
                    .iter()
                    .copied()
                    .filter(|a| {
                        a["identity"]
                            .as_str()
                            .and_then(|e| e.split('@').next())
                            .is_some_and(|local| local.eq_ignore_ascii_case(q))
                    })
                    .collect();
                (prefix_matches.len() == 1).then(|| prefix_matches[0])
            })
            .or_else(|| accounts.iter().find(|a| a["id"].as_str() == Some(q)))
            .or_else(|| {
                accounts.iter().find(|a| {
                    a["identity"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                accounts.iter().find(|a| {
                    a["label"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            });

        if let Some(acct) = matched_account {
            if let Some(account_id) = acct["id"].as_str().map(str::to_owned) {
                let provider_id = acct["provider"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID)
                    .to_owned();
                if self.is_api_provider(&provider_id) {
                    self.log(&format!(
                        "Account '{account_id}' uses API provider '{provider_id}' (uses API key, not browser login). Use /provider edit {provider_id}."
                    ));
                    return;
                }
                let provider_name = self.provider_display_name(&provider_id).to_owned();
                if account_id != self.options.account {
                    self.switch_provider_with_sink(
                        &account_id,
                        &provider_id,
                        &provider_name,
                        Some(sink),
                    );
                }
                self.send(
                    sink,
                    Command::AccountSession {
                        account_id,
                        action: "login".into(),
                    },
                );
                return;
            }
        }

        if let Some(prov) = providers.iter().find(|p| {
            p["id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(q))
                || p["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(q))
        }) {
            let provider_id = prov["id"].as_str().unwrap_or(q).to_owned();
            let provider_name = prov["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&provider_id)
                .to_owned();
            if prov["transport"].as_str() == Some("api") {
                self.log(&format!(
                    "Provider '{provider_id}' is an API provider (uses API key, not browser login). Use /provider edit {provider_id}."
                ));
                return;
            }
            if let Some(account_id) = accounts
                .iter()
                .find(|a| a["provider"].as_str() == Some(provider_id.as_str()))
                .and_then(|a| a["id"].as_str())
                .map(str::to_owned)
            {
                if account_id != self.options.account {
                    self.switch_provider_with_sink(
                        &account_id,
                        &provider_id,
                        &provider_name,
                        Some(sink),
                    );
                }
                self.send(
                    sink,
                    Command::AccountSession {
                        account_id,
                        action: "login".into(),
                    },
                );
            } else {
                self.begin_provider_setup(&provider_id, &provider_name, true, sink);
            }
            return;
        }

        if accounts.is_empty() && providers.is_empty() {
            if !q.contains(['/', '?', '#']) && !q.chars().any(char::is_whitespace) {
                self.send(
                    sink,
                    Command::AccountSession {
                        account_id: q.to_owned(),
                        action: "login".into(),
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

    fn resolve_account_session_target(&mut self, subcmd: &str, target: &str) -> Option<String> {
        let q = target.trim();
        if q.is_empty() {
            if !self.has_provider() {
                self.log_no_provider_guide(false);
                return None;
            }
            return Some(self.options.account.clone());
        }
        let provider_id = self.provider_id().to_owned();
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if accounts.is_empty() {
            if !q.contains(['/', '?', '#']) && !q.chars().any(char::is_whitespace) {
                return Some(q.to_owned());
            }
            self.log("Account list is still loading; try again in a moment or omit TARGET for the active account.");
            return None;
        }
        let provider_accts: Vec<&Value> = accounts
            .iter()
            .filter(|a| a["provider"].as_str() == Some(provider_id.as_str()))
            .collect();
        let matched = provider_accts
            .iter()
            .copied()
            .find(|a| a["id"].as_str() == Some(q))
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["identity"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["label"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                let prefix_matches: Vec<&Value> = provider_accts
                    .iter()
                    .copied()
                    .filter(|a| {
                        a["identity"]
                            .as_str()
                            .and_then(|e| e.split('@').next())
                            .is_some_and(|local| local.eq_ignore_ascii_case(q))
                    })
                    .collect();
                (prefix_matches.len() == 1).then(|| prefix_matches[0])
            })
            .or_else(|| accounts.iter().find(|a| a["id"].as_str() == Some(q)))
            .or_else(|| {
                accounts.iter().find(|a| {
                    a["identity"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                accounts.iter().find(|a| {
                    a["label"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            });
        if let Some(id) = matched.and_then(|a| a["id"].as_str()) {
            Some(id.to_owned())
        } else {
            self.log(&format!(
                "No account matching '{q}'. Usage: /account {subcmd} [TARGET]"
            ));
            None
        }
    }

    pub(super) fn apply_account_arg(&mut self, arg: &str, sink: Option<&mut dyn EffectSink>) {
        let provider_id = self.provider_id().to_owned();
        let provider_name = self.provider_name().to_owned();
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let q = arg.trim();
        let provider_accts: Vec<&Value> = accounts
            .iter()
            .filter(|a| a["provider"].as_str() == Some(provider_id.as_str()))
            .collect();
        let matched = provider_accts
            .iter()
            .copied()
            .find(|a| a["id"].as_str() == Some(q))
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["identity"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a["label"]
                        .as_str()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                let prefix_matches: Vec<&Value> = provider_accts
                    .iter()
                    .copied()
                    .filter(|a| {
                        a["identity"]
                            .as_str()
                            .and_then(|e| e.split('@').next())
                            .is_some_and(|local| local.eq_ignore_ascii_case(q))
                    })
                    .collect();
                (prefix_matches.len() == 1).then(|| prefix_matches[0])
            });
        if let Some(account_id) = matched.and_then(|a| a["id"].as_str()).map(str::to_owned) {
            self.switch_provider_with_sink(&account_id, &provider_id, &provider_name, sink);
        } else if let Some(other) = accounts
            .iter()
            .find(|a| a["id"].as_str() == Some(q))
            .and_then(|a| Some((a["id"].as_str()?, a["provider"].as_str()?)))
            .map(|(id, p)| (id.to_owned(), p.to_owned()))
        {
            let name = self.provider_display_name(&other.1).to_owned();
            self.switch_provider_with_sink(&other.0, &other.1, &name, sink);
        } else {
            self.log(&format!(
                "No account matching '{arg}' for {provider_name}. Run /account to choose or `/account add`."
            ));
        }
    }

    /// Parses `/account add [ID] [--provider P] [--label L...] [--no-login]`.
    pub(super) fn parse_account_add_args(
        &self,
        args: &str,
    ) -> Result<(String, Option<String>, Option<String>, bool), String> {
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

    pub(super) fn add_account(
        &mut self,
        provider_id: &str,
        account_id: Option<String>,
        label: Option<String>,
        login: bool,
        sink: &mut dyn EffectSink,
    ) {
        let Some(provider) = self.status["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(provider_id)))
        else {
            self.log(&format!("Unknown provider '{provider_id}'. Run /provider."));
            return;
        };
        let is_web = provider["transport"].as_str() != Some("api");
        let provider_name = self.provider_display_name(provider_id).to_owned();
        self.phase = "loading".into();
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

    pub(super) fn rename_account(
        &mut self,
        account_id: &str,
        provider_id: &str,
        label: String,
        sink: &mut dyn EffectSink,
    ) {
        self.phase = "loading".into();
        self.send(
            sink,
            Command::RenameAccount {
                account_id: account_id.to_owned(),
                provider_id: provider_id.to_owned(),
                label,
            },
        );
    }

    pub(super) fn rename_account_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            let current_id = self.options.account.clone();
            let current_provider = self.provider_id().to_owned();
            self.open_account_rename_prompt(&current_id, &current_provider);
            return;
        }
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let current_provider = self.provider_id().to_owned();
        let find_target = |q: &str| -> Option<(String, String)> {
            let provider_accts: Vec<&Value> = accounts
                .iter()
                .filter(|a| a["provider"].as_str() == Some(current_provider.as_str()))
                .collect();
            let matched = provider_accts
                .iter()
                .copied()
                .find(|a| a["id"].as_str() == Some(q))
                .or_else(|| {
                    provider_accts.iter().copied().find(|a| {
                        a["identity"]
                            .as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case(q))
                    })
                })
                .or_else(|| {
                    provider_accts.iter().copied().find(|a| {
                        a["label"]
                            .as_str()
                            .is_some_and(|v| v.eq_ignore_ascii_case(q))
                    })
                })
                .or_else(|| accounts.iter().find(|a| a["id"].as_str() == Some(q)));
            matched.and_then(|a| {
                Some((
                    a["id"].as_str()?.to_owned(),
                    a["provider"].as_str()?.to_owned(),
                ))
            })
        };
        let (account_id, provider_id, raw_label) = match trimmed.split_once(char::is_whitespace) {
            Some((first, rest)) if !rest.trim().is_empty() => {
                if let Some((id, prov)) = find_target(first) {
                    (id, prov, rest.trim())
                } else {
                    (self.options.account.clone(), current_provider, trimmed)
                }
            }
            _ => (self.options.account.clone(), current_provider, trimmed),
        };
        let label = if raw_label == "--clear" {
            String::new()
        } else {
            raw_label.to_owned()
        };
        self.rename_account(&account_id, &provider_id, label, sink);
    }

    pub(super) fn remove_account_arg(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        let current = self.provider_id().to_owned();
        let accounts = self.status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let q = arg.trim();
        let found = accounts
            .iter()
            .filter(|a| a["id"].as_str() == Some(q))
            .min_by_key(|a| a["provider"].as_str() != Some(current.as_str()))
            .and_then(|a| a["id"].as_str())
            .map(str::to_owned);
        match found {
            Some(id) => self.send(sink, Command::RemoveAccount(id)),
            None => self.log(&format!("No account '{q}'. Run /account to list accounts.")),
        }
    }

    pub(super) fn account_menu_action(&mut self, action: char, sink: &mut dyn EffectSink) -> bool {
        if action == 'e' {
            let target = self
                .menu
                .as_ref()
                .and_then(|m| m.choices.get(m.selected))
                .and_then(|c| match &c.value {
                    Selection::Account {
                        account_id,
                        provider_id,
                        ..
                    } => Some((account_id.clone(), provider_id.clone())),
                    _ => None,
                });
            let Some((account_id, provider_id)) = target else {
                return false;
            };
            self.open_account_rename_prompt(&account_id, &provider_id);
            return true;
        }
        if action != 'd' {
            return false;
        }
        let Some(menu) = self.menu.as_mut() else {
            return false;
        };
        if let Some(i) = menu
            .choices
            .iter()
            .position(|c| matches!(c.value, Selection::DeleteAccount(_)))
        {
            menu.selected = i;
            self.select(sink);
            return true;
        }
        let Some(Selection::Account { account_id, .. }) =
            menu.choices.get(menu.selected).map(|c| &c.value)
        else {
            return false;
        };
        let id = account_id.clone();
        self.menu = Some(Menu {
            title: "Delete account? · d confirm · Esc cancel".into(),
            choices: vec![
                Choice {
                    label: "Cancel".into(),
                    value: Selection::CancelDelete,
                },
                Choice {
                    label: format!("Delete account {id} (removes managed Chrome profile)"),
                    value: Selection::DeleteAccount(id),
                },
            ],
            selected: 0,
        });
        true
    }

    pub(super) fn provider_allows_anonymous(&self, provider_id: &str) -> bool {
        self.status["providers"]
            .as_array()
            .and_then(|arr| arr.iter().find(|p| p["id"].as_str() == Some(provider_id)))
            .is_some_and(|p| p["allow_anonymous"] == true)
    }

    pub(super) fn begin_provider_setup(
        &mut self,
        provider_id: &str,
        provider_name: &str,
        force_login: bool,
        sink: &mut dyn EffectSink,
    ) {
        if self.busy() {
            self.log("Interrupt the current task before switching provider or account.");
            return;
        }
        let open_login = force_login || !self.provider_allows_anonymous(provider_id);
        self.phase = "loading".into();
        if open_login {
            self.log(&format!(
                "Creating account for {provider_name} ({provider_id}) and opening Chrome sign-in…"
            ));
        } else {
            self.log(&format!(
                "Setting up {provider_name} ({provider_id}) for free anonymous use…"
            ));
        }
        self.send(
            sink,
            Command::SetupProvider {
                provider_id: provider_id.to_owned(),
                provider_name: provider_name.to_owned(),
                open_login,
            },
        );
    }

    pub(super) fn choose_theme(&mut self, theme: theme::Theme) {
        let theme_id = theme.id.clone();
        let theme_name = theme.name.clone();
        self.theme = theme;
        if let Some(data) = &self.preferences {
            if let Err(e) = data.set_theme(&theme_id) {
                self.log_error(&format!("Theme could not be saved: {e}"));
            }
        }
        let plain = format!("Theme: {theme_name}");
        self.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                (plain.clone(), Face::HIGHLIGHT_BOLD),
            ],
        );
    }

    pub(super) fn save_model_preference(&mut self) {
        if let Some(data) = &self.preferences {
            if let Err(e) = data.set_model_selection(
                &self.options.account,
                self.options.model.as_deref(),
                self.options.thinking.as_deref(),
            ) {
                self.log(&format!("Model selection could not be saved: {e}"));
            }
        }
    }

    pub(super) fn load_model_preference(&mut self) {
        let Some(data) = &self.preferences else {
            return;
        };
        let pref = data.model_selection(&self.options.account);
        let model_overridden = self.options.overrides.contains("model");
        if !model_overridden {
            self.options.model = pref.model.clone();
        }
        if !self.options.overrides.contains("thinking")
            && (!model_overridden || self.options.model == pref.model)
        {
            self.options.thinking = pref.thinking;
        }
        if !self.options.overrides.contains("temporary") {
            self.options.temporary = data.temporary();
        }
        let saved_policy = data.execution_policy();
        if self.options.yolo {
            let shell_rules = saved_policy
                .map(|p| p.approval.shell_rules)
                .unwrap_or_else(|| self.options.policy.approval.shell_rules.clone());
            let mut yolo = crate::agent::sandbox::ExecutionPolicy::yolo();
            yolo.approval.shell_rules = shell_rules;
            self.options.policy = yolo;
            self.options.no_shell = false;
        } else if !self.options.overrides.contains("policy") {
            if let Some(mut pol) = saved_policy {
                if self.options.overrides.contains("no_shell") {
                    pol.set_pack(crate::core::model::PACK_SHELL, !self.options.no_shell);
                }
                self.options.no_shell = !pol.has_pack(crate::core::model::PACK_SHELL);
                self.options.policy = pol;
            }
        } else if self.options.policy.approval.shell_rules.is_empty() {
            if let Some(pol) = saved_policy {
                self.options.policy.approval.shell_rules = pol.approval.shell_rules;
            }
        }
    }

    pub(super) fn saved_temporary_preference(&self) -> bool {
        self.preferences
            .as_ref()
            .is_some_and(|prefs| prefs.temporary())
    }

    pub(super) fn reset_temporary_to_preference(&mut self) {
        if !self.options.overrides.contains("temporary") {
            self.options.temporary = self.saved_temporary_preference();
        }
    }

    fn log_help(&mut self) {
        self.log_heading("Commands");
        for (command, description) in COMMANDS {
            self.log_command(&format!("{command:<14}"), description);
        }
        self.log_heading("Input & Shortcuts");
        for section in SHORTCUT_SECTIONS {
            for (key, description) in section.items {
                self.log_shortcut(&format!("{key:<15}"), description);
            }
        }
        self.log("Character counts are measured; exact Gemini token usage is unavailable.");
    }

    fn log_status(&mut self, sink: &mut dyn EffectSink) {
        self.log_heading("Status");
        let model = self.model_label().to_owned();
        let thinking = self.thinking_label().to_owned();
        let theme_name = self.theme.name.to_owned();
        let workspace = self.options.workspace.display().to_string();
        let account_display = self.account_display_label();
        let account = if account_display == self.options.account {
            self.options.account.clone()
        } else {
            format!("{account_display} ({})", self.options.account)
        };
        let conversation = self.conversation_id.as_deref().unwrap_or("new").to_owned();
        let active_turn = self.active.clone();
        let policy = self.options.effective_policy();
        let pace = self
            .options
            .pace
            .unwrap_or_else(|| crate::gemini::load_human_pace(None));
        let mode_text = if !self.options.agent {
            "Chat (direct conversation, no tools)".to_owned()
        } else if self.options.yolo {
            "Agent (--yolo · UNRESTRICTED, bypass-all)".to_owned()
        } else {
            format!("Agent ({})", policy.summary())
        };
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Mode",
            &mode_text,
            if self.options.agent {
                Face::HIGHLIGHT_BOLD
            } else {
                Face::ACCENT
            },
        );
        let temp_text = if self.options.temporary {
            "on (anonymous · no server chat history saved)".to_owned()
        } else {
            "off (normal · saved on provider server)".to_owned()
        };
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Temp chat",
            &temp_text,
            if self.options.temporary {
                Face::CODE_BOLD
            } else {
                Face::MUTED
            },
        );
        self.log_kv("· ", Face::ACCENT, "Model", &model, Face::ACCENT_BOLD);
        self.log_kv("· ", Face::ACCENT, "Thinking", &thinking, Face::HIGHLIGHT);
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Pace",
            pace.description(),
            Face::HIGHLIGHT,
        );
        self.log_kv("· ", Face::ACCENT, "Theme", &theme_name, Face::ACCENT);
        let inspector_summary = self.layout.inspector.summary();
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Inspector",
            &inspector_summary,
            Face::ACCENT,
        );
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Debug",
            &format!(
                "{} ({})",
                self.debug.level,
                DebugLogger::label(self.debug.level)
            ),
            if self.debug.level > 0 {
                Face::ACCENT_BOLD
            } else {
                Face::MUTED
            },
        );
        if let Some(path) = self.debug.path.clone() {
            self.log_kv(
                "· ",
                Face::ACCENT,
                "Debug log",
                &path.display().to_string(),
                Face::MUTED,
            );
        }
        self.log_kv("· ", Face::ACCENT, "Directory", &workspace, Face::TEXT);
        if self.has_provider() {
            let provider_label = format!("{} ({})", self.provider_name(), self.provider_id());
            self.log_kv(
                "· ",
                Face::ACCENT,
                "Provider",
                &provider_label,
                Face::ACCENT,
            );
            self.log_kv("· ", Face::ACCENT, "Account", &account, Face::TEXT);
        } else {
            self.log_kv(
                "· ",
                Face::ACCENT,
                "Provider",
                "none (run /provider to configure)",
                Face::DANGER_BOLD,
            );
        }
        // Keep "Conversation: <id>" contiguous for PTY expectations.
        self.log_spans(
            &format!("Conversation: {conversation}"),
            vec![
                ("· ".into(), Face::ACCENT),
                (format!("Conversation: {conversation}"), Face::HIGHLIGHT),
            ],
        );
        if let Some(turn_id) = active_turn {
            self.log_kv("· ", Face::ACCENT, "Active turn", &turn_id, Face::MUTED);
        }
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Policy",
            &policy.summary(),
            if policy.has_pack(crate::core::model::PACK_SHELL)
                || policy.has_pack(crate::core::model::PACK_FS_EDIT)
            {
                Face::HIGHLIGHT_BOLD
            } else {
                Face::ACCENT
            },
        );
        let in_c = self.in_chars.to_string();
        let out_c = self.out_chars.to_string();
        if self.in_tokens > 0 || self.out_tokens > 0 {
            let in_t = self.in_tokens.to_string();
            let out_t = self.out_tokens.to_string();
            self.log_spans(
                &format!("This turn: {in_c} input / {out_c} output chars ({in_t}/{out_t} tokens)"),
                vec![
                    ("  This turn: ".into(), Face::MUTED),
                    (in_c, Face::HIGHLIGHT),
                    (" input / ".into(), Face::MUTED),
                    (out_c, Face::HIGHLIGHT),
                    (" output chars (".into(), Face::MUTED),
                    (in_t, Face::HIGHLIGHT),
                    ("/".into(), Face::MUTED),
                    (out_t, Face::HIGHLIGHT),
                    (" tokens)".into(), Face::MUTED),
                ],
            );
        } else {
            self.log_spans(
                &format!(
                    "This turn: {in_c} input / {out_c} output characters; exact tokens unavailable"
                ),
                vec![
                    ("  This turn: ".into(), Face::MUTED),
                    (in_c, Face::HIGHLIGHT),
                    (" input / ".into(), Face::MUTED),
                    (out_c, Face::HIGHLIGHT),
                    (
                        " output characters; exact tokens unavailable".into(),
                        Face::MUTED,
                    ),
                ],
            );
        }
        let reused = self.status["usage"]["reused_turns"].to_string();
        let submitted = self.status["usage"]["submitted_chars"].to_string();
        self.log_spans(
            &format!("Service: {reused} reused turns, {submitted} submitted characters"),
            vec![
                ("  Service: ".into(), Face::MUTED),
                (reused, Face::HIGHLIGHT),
                (" reused turns, ".into(), Face::MUTED),
                (submitted, Face::HIGHLIGHT),
                (" submitted characters".into(), Face::MUTED),
            ],
        );
        self.log("Checking runtime health…");
        self.send(sink, Command::Status);
        self.send(
            sink,
            Command::WebHistoryStatus(self.options.account.clone(), true),
        );
    }

    pub(super) fn open_inspector_menu(&mut self, config: InspectorConfig, selected: usize) {
        if self.inspector_preview_origin.is_none() {
            self.inspector_preview_origin = Some(self.layout.inspector);
        }
        let cfg = config.normalized();
        let choices = vec![
            Choice {
                label: format!("Mode         ‹ {} ›", cfg.mode.label()),
                value: Selection::Inspector {
                    field: InspectorField::Mode,
                    config: cfg,
                },
            },
            Choice {
                label: format!("Width        ‹ {}% ›", cfg.width_pct),
                value: Selection::Inspector {
                    field: InspectorField::Width,
                    config: cfg,
                },
            },
            Choice {
                label: format!("After-turn   ‹ {} ›", cfg.after_turn.label()),
                value: Selection::Inspector {
                    field: InspectorField::AfterTurn,
                    config: cfg,
                },
            },
            Choice {
                label: format!(
                    "Auto-follow  ‹ {} ›",
                    if cfg.follow { "Follow" } else { "Manual" }
                ),
                value: Selection::Inspector {
                    field: InspectorField::Follow,
                    config: cfg,
                },
            },
        ];
        self.menu = Some(Menu {
            title: "Inspector · ↑↓ move · ←→/Space change · Enter save · Esc cancel".into(),
            choices,
            selected: selected.min(3),
        });
    }

    pub(super) fn shift_inspector_menu_item(&mut self, forward: bool) -> bool {
        let Some(menu) = self.menu.as_ref() else {
            return false;
        };
        let selected = menu.selected;
        let Some(Choice {
            value: Selection::Inspector { field, mut config },
            ..
        }) = menu.choices.get(selected)
        else {
            return false;
        };
        match field {
            InspectorField::Mode => config.mode = config.mode.cycle(forward),
            InspectorField::Width => {
                config.width_pct = if forward {
                    config
                        .width_pct
                        .saturating_add(5)
                        .min(INSPECTOR_MAX_WIDTH_PCT)
                } else {
                    config
                        .width_pct
                        .saturating_sub(5)
                        .max(INSPECTOR_MIN_WIDTH_PCT)
                };
            }
            InspectorField::AfterTurn => config.after_turn = config.after_turn.cycle(forward),
            InspectorField::Follow => config.follow = !config.follow,
        }
        let cfg = config.normalized();
        self.layout.inspector = cfg;
        self.tool_blocks.apply_after_turn_policy(cfg.after_turn);
        self.tool_blocks.bump_layout_rev();
        self.open_inspector_menu(cfg, selected);
        true
    }

    pub(super) fn apply_inspector_config(&mut self, config: InspectorConfig, announce: bool) {
        let prev = self.layout.inspector;
        let cfg = config.normalized();
        self.layout.inspector = cfg;
        if cfg.mode != InspectorMode::Off {
            self.inspector_last_active_mode = cfg.mode;
        }
        if cfg.after_turn != prev.after_turn {
            self.tool_blocks.apply_after_turn_policy(cfg.after_turn);
        }
        if cfg.follow != prev.follow {
            self.tool_blocks.apply_follow_default(cfg.follow);
        }
        self.tool_blocks.bump_layout_rev();
        if let Some(data) = &self.preferences {
            if let Err(e) = data.set_inspector_config(&cfg) {
                self.log_error(&format!("Inspector setting could not be saved: {e}"));
            }
        }
        if announce {
            let summary = cfg.summary();
            let plain = format!("Inspector: {summary}");
            self.log_spans(
                &plain,
                vec![
                    ("· ".into(), Face::ACCENT),
                    ("Inspector: ".into(), Face::MUTED),
                    (summary, Face::HIGHLIGHT_BOLD),
                ],
            );
        }
    }

    fn is_pack_effectively_auto_approved(
        policy: &crate::agent::sandbox::ExecutionPolicy,
        pack: &str,
    ) -> bool {
        use crate::agent::sandbox::ApprovalMode;
        use crate::core::model::{
            PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_INTERACT, PACK_KNOWLEDGE,
            PACK_SHELL,
        };
        if policy.is_yolo() || policy.approval.mode == ApprovalMode::BypassAll {
            return true;
        }
        if policy.is_pack_auto_approved(pack) {
            return true;
        }
        policy.approval.mode == ApprovalMode::AutoInSandbox
            && matches!(
                pack,
                PACK_FS_READ
                    | PACK_FS_EDIT
                    | PACK_SHELL
                    | PACK_BROWSER
                    | PACK_DELEGATE
                    | PACK_INTERACT
                    | PACK_KNOWLEDGE
            )
    }

    fn materialize_auto_in_sandbox_to_ask_all(policy: &mut crate::agent::sandbox::ExecutionPolicy) {
        use crate::agent::sandbox::ApprovalMode;
        use crate::core::model::{
            PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_INTERACT, PACK_KNOWLEDGE,
            PACK_SHELL,
        };
        if policy.approval.mode != ApprovalMode::AutoInSandbox {
            return;
        }
        for pack in [
            PACK_FS_READ,
            PACK_FS_EDIT,
            PACK_SHELL,
            PACK_BROWSER,
            PACK_DELEGATE,
            PACK_INTERACT,
            PACK_KNOWLEDGE,
        ] {
            if policy.has_pack(pack) || pack == PACK_INTERACT {
                policy.set_pack_auto_approved(pack, true);
            }
        }
        policy.approval.mode = ApprovalMode::AskAll;
    }

    pub(super) fn open_permissions(
        &mut self,
        policy: crate::agent::sandbox::ExecutionPolicy,
        selected: usize,
    ) {
        use crate::core::model::{
            PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_SHELL,
        };
        let use_mark = |on: bool| if on { "[x]" } else { "[ ]" };
        let auto_mark = |on: bool, auto: bool| {
            if !on {
                "[-]"
            } else if auto {
                "[x]"
            } else {
                "[ ]"
            }
        };
        let items = [
            (
                PermissionKind::Read,
                policy.has_pack(PACK_FS_READ),
                Self::is_pack_effectively_auto_approved(&policy, PACK_FS_READ),
                "read      File search, read & AST (find_files, grep_search, read_file, code_outline)",
            ),
            (
                PermissionKind::Edit,
                policy.has_pack(PACK_FS_EDIT),
                Self::is_pack_effectively_auto_approved(&policy, PACK_FS_EDIT),
                "edit      File modify & create (edit_file, write_file)",
            ),
            (
                PermissionKind::Shell,
                policy.has_pack(PACK_SHELL),
                Self::is_pack_effectively_auto_approved(&policy, PACK_SHELL),
                "shell     Shell & processes (run_shell, start_process, …)",
            ),
            (
                PermissionKind::Browser,
                policy.has_pack(PACK_BROWSER),
                Self::is_pack_effectively_auto_approved(&policy, PACK_BROWSER),
                "browser   Web fetch & Chrome control (web_fetch, browser_control, …)",
            ),
            (
                PermissionKind::Subagent,
                policy.has_pack(PACK_DELEGATE),
                Self::is_pack_effectively_auto_approved(&policy, PACK_DELEGATE),
                "subagent  Parallel worker sub-agents (spawn_agent)",
            ),
        ];
        let choices = items
            .into_iter()
            .map(|(kind, on, auto, desc)| Choice {
                label: format!(
                    "{} use  {} auto   {desc}",
                    use_mark(on),
                    auto_mark(on, auto)
                ),
                value: Selection::Permission {
                    kind,
                    policy: Box::new(policy.clone()),
                },
            })
            .collect();
        let rules_suffix = if policy.approval.shell_rules.is_empty() {
            String::new()
        } else {
            format!(
                " · shell rules: {} allow / {} deny",
                policy.approval.shell_rules.allow.len(),
                policy.approval.shell_rules.deny.len()
            )
        };
        self.menu = Some(Menu {
            title: format!(
                "Permissions{rules_suffix} · ↑↓/jk move · Space use · a/←→ auto · Enter save · Esc cancel"
            ),
            choices,
            selected: selected.min(4),
        });
    }

    fn pack_for_permission_kind(kind: PermissionKind) -> &'static str {
        use crate::core::model::{
            PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_SHELL,
        };
        match kind {
            PermissionKind::Read => PACK_FS_READ,
            PermissionKind::Edit => PACK_FS_EDIT,
            PermissionKind::Shell => PACK_SHELL,
            PermissionKind::Browser => PACK_BROWSER,
            PermissionKind::Subagent => PACK_DELEGATE,
        }
    }

    pub(super) fn toggle_permission_use(&mut self) -> bool {
        let Some(menu) = self.menu.as_ref() else {
            return false;
        };
        let selected = menu.selected;
        let Some(Choice {
            value: Selection::Permission { kind, policy },
            ..
        }) = menu.choices.get(selected)
        else {
            return false;
        };
        let pack = Self::pack_for_permission_kind(*kind);
        let mut policy = (**policy).clone();
        let cur = policy.has_pack(pack);
        policy.set_pack(pack, !cur);
        self.open_permissions(policy, selected);
        true
    }

    pub(super) fn toggle_permission_auto(&mut self) -> bool {
        let Some(menu) = self.menu.as_ref() else {
            return false;
        };
        let selected = menu.selected;
        let Some(Choice {
            value: Selection::Permission { kind, policy },
            ..
        }) = menu.choices.get(selected)
        else {
            return false;
        };
        let pack = Self::pack_for_permission_kind(*kind);
        let mut policy = (**policy).clone();
        Self::materialize_auto_in_sandbox_to_ask_all(&mut policy);
        if !policy.has_pack(pack) {
            policy.set_pack(pack, true);
            policy.set_pack_auto_approved(pack, true);
        } else {
            let cur = policy.is_pack_auto_approved(pack);
            policy.set_pack_auto_approved(pack, !cur);
        }
        self.open_permissions(policy, selected);
        true
    }

    pub(super) fn open_sandbox_menu(&mut self) {
        use crate::agent::sandbox::{
            ApprovalMode, ExecutionPolicy, NetworkMode, ReadBoundary, SandboxMode,
        };
        let caps = crate::agent::sandbox::probe_host_sandbox();
        let driver = crate::rpc::pb::SandboxDriverKind::try_from(caps.active_driver)
            .map(|d| format!("{d:?}"))
            .unwrap_or_else(|_| "Unknown".into());
        let driver_state = if caps.available {
            if caps.degraded {
                "degraded"
            } else {
                "ok"
            }
        } else {
            "unavailable"
        };

        let current = self.options.effective_policy();
        let existing_rules = self.options.policy.approval.shell_rules.clone();

        let mut default_pol = ExecutionPolicy::default_coding();
        default_pol.approval.shell_rules = existing_rules.clone();

        let mut auto_pol = ExecutionPolicy::default_coding();
        auto_pol.approval.mode = ApprovalMode::AutoInSandbox;
        auto_pol.approval.shell_rules = existing_rules.clone();

        let mut ro_pol = ExecutionPolicy::read_only();
        ro_pol.approval.shell_rules = existing_rules.clone();

        let mut strict_pol = ExecutionPolicy::strict();
        strict_pol.approval.shell_rules = existing_rules.clone();

        let mut net_off_pol = current.clone();
        net_off_pol.sandbox.network.shell_mode = NetworkMode::Off;

        let mut net_allowlist_pol = current.clone();
        net_allowlist_pol.sandbox.network.shell_mode = NetworkMode::Allowlist;

        let mut net_public_pol = current.clone();
        net_public_pol.sandbox.network.shell_mode = NetworkMode::AllowPublic;

        let is_ro = current.sandbox.mode == SandboxMode::ReadOnly;
        let is_strict = !is_ro
            && current.sandbox.filesystem.read_boundary == ReadBoundary::WorkspaceOnly
            && !current.sandbox.allow_escalation;
        let is_auto = !is_ro && !is_strict && current.approval.mode == ApprovalMode::AutoInSandbox;
        let is_default = !is_ro && !is_strict && current.approval.mode == ApprovalMode::AskAll;

        let mark = |active: bool| if active { "●" } else { " " };
        let entries = [
            (
                is_default,
                "default          Workspace write · host read · shell net off · Y/N for edit & shell",
                default_pol,
            ),
            (
                is_auto,
                "auto-in-sandbox  Workspace write · host read · shell net off · auto-approve in sandbox",
                auto_pol,
            ),
            (
                is_ro,
                "read-only        No file writes · host read · shell net off · safe inspection",
                ro_pol,
            ),
            (
                is_strict,
                "strict           Workspace write · workspace-only read · no escalation · Y/N",
                strict_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::Off,
                "shell net: off       Keep preset · block shell outbound network (LLM & web_fetch still work)",
                net_off_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::Allowlist,
                "shell net: allowlist Keep preset · allow shell network only to allowed domains via proxy",
                net_allowlist_pol,
            ),
            (
                current.sandbox.network.shell_mode == NetworkMode::AllowPublic,
                "shell net: public    Keep preset · allow public internet in shell (private/LAN IPs blocked)",
                net_public_pol,
            ),
        ];

        let selected = entries
            .iter()
            .take(4)
            .position(|(active, _, _)| *active)
            .unwrap_or(0);
        let choices = entries
            .into_iter()
            .map(|(active, desc, pol)| Choice {
                label: format!("{} {desc}", mark(active)),
                value: Selection::SandboxPreset(Box::new(pol)),
            })
            .collect();

        self.menu = Some(Menu {
            title: format!(
                "Sandbox · {driver} ({driver_state}) · {} · ↑↓/jk move · Enter apply · Esc cancel",
                current.summary()
            ),
            choices,
            selected,
        });
    }

    pub(super) fn apply_policy(&mut self, policy: crate::agent::sandbox::ExecutionPolicy) {
        self.options.overrides.insert("policy".into());
        self.options.overrides.insert("no_shell".into());
        self.options.no_shell = !policy.has_pack(crate::core::model::PACK_SHELL);
        if !policy.is_yolo() {
            self.options.yolo = false;
            self.yolo_toggle_armed = false;
        }
        let summary = policy.summary();
        self.options.policy = policy.clone();
        if let Some(data) = &self.preferences {
            if let Err(e) = data.set_execution_policy(policy) {
                self.log_error(&format!("Policy setting could not be saved: {e}"));
            }
        }
        self.log(&format!("Execution policy saved: {summary}."));
    }

    fn restore_standard_agent_permissions(&mut self, reset_if_unsaved: bool) {
        if let Some(data) = &self.preferences {
            if let Some(saved_policy) = data.execution_policy() {
                self.options.no_shell = !saved_policy.has_pack(crate::core::model::PACK_SHELL);
                self.options.policy = saved_policy;
                return;
            }
        }
        if reset_if_unsaved {
            let rules = self.options.policy.approval.shell_rules.clone();
            let mut def = crate::agent::sandbox::ExecutionPolicy::default_coding();
            def.approval.shell_rules = rules;
            self.options.policy = def;
            self.options.no_shell = false;
        }
    }

    pub(super) fn set_agent_mode(&mut self, agent: bool, yolo: bool) {
        let was_yolo = self.options.yolo;
        let was_yolo_state = was_yolo || self.yolo_toggle_armed;
        self.options.overrides.insert("agent".into());
        self.options.agent = agent;
        self.options.yolo = agent && yolo;
        if !agent {
            if was_yolo && !self.yolo_toggle_armed {
                self.restore_standard_agent_permissions(true);
            }
            self.log("Mode set to Chat: direct conversation without tools for the next turn.");
        } else if yolo {
            self.yolo_toggle_armed = true;
            self.options.overrides.insert("no_shell".into());
            self.options.no_shell = false;
            self.log(
                "Mode set to Agent (--yolo): UNRESTRICTED sandbox & bypass-all approvals for the next turn.",
            );
        } else {
            self.yolo_toggle_armed = false;
            if was_yolo_state {
                self.restore_standard_agent_permissions(true);
            }
            self.log(&format!(
                "Mode set to Agent ({}).",
                self.options.effective_policy().summary()
            ));
        }
    }

    pub(super) fn toggle_agent_mode(&mut self) {
        self.options.overrides.insert("agent".into());
        if self.options.agent {
            let was_unarmed_yolo = self.options.yolo && !self.yolo_toggle_armed;
            self.options.agent = false;
            self.options.yolo = false;
            if was_unarmed_yolo {
                self.restore_standard_agent_permissions(true);
            }
        } else {
            self.options.agent = true;
            self.options.yolo = self.yolo_toggle_armed;
            if self.options.yolo {
                self.options.overrides.insert("no_shell".into());
                self.options.no_shell = false;
            }
        }
    }

    pub(super) fn set_temporary(&mut self, temporary: bool) {
        self.options.temporary = temporary;
        let mut save_error = None;
        let persisted = if let Some(data) = &self.preferences {
            match data.set_temporary(temporary) {
                Ok(()) => true,
                Err(e) => {
                    save_error = Some(e.to_string());
                    false
                }
            }
        } else {
            false
        };
        if let Some(err) = save_error {
            self.log_error(&format!("Temporary mode setting could not be saved: {err}"));
        }
        if persisted || self.preferences.is_none() || !temporary {
            self.options.overrides.remove("temporary");
        } else {
            self.options.overrides.insert("temporary".into());
        }
        let persisted_suffix = if persisted {
            "; persisted for future sessions"
        } else {
            ""
        };
        if temporary {
            let detail = format!(" (anonymous · no server history saved{persisted_suffix})");
            self.log_spans(
                &format!("Temp chat: ON{detail}"),
                vec![
                    ("· ".into(), Face::ACCENT),
                    ("Temp chat: ".into(), Face::MUTED),
                    ("ON".into(), Face::CODE_BOLD),
                    (detail, Face::MUTED),
                ],
            );
            if (self.conversation_id.is_some() || self.active.is_some())
                && self.conversation_temporary != Some(true)
            {
                self.log("  Next turn opens a new temporary chat with local context instead of continuing the server chat.");
            }
            self.warn_if_temporary_unsupported();
        } else {
            let detail = format!(" (normal · chats saved on provider server{persisted_suffix})");
            self.log_spans(
                &format!("Temp chat: OFF{detail}"),
                vec![
                    ("· ".into(), Face::ACCENT),
                    ("Temp chat: ".into(), Face::MUTED),
                    ("OFF".into(), Face::HIGHLIGHT_BOLD),
                    (detail, Face::MUTED),
                ],
            );
            if self.conversation_temporary == Some(true)
                && self.active.is_none()
                && self.conversation_id.is_some()
            {
                self.conversation_id = None;
                self.conversation_temporary = None;
                self.log("  Detached from the temporary conversation; the next turn starts a fresh normal conversation.");
            } else if self.conversation_temporary == Some(true) && self.active.is_some() {
                self.log("  Current temporary turn continues; the next turn starts a fresh normal conversation.");
            }
        }
    }

    pub(super) fn submit(&mut self, sink: &mut dyn EffectSink) -> bool {
        let draft = self.editor.draft();
        let input = draft.text.trim();
        if input.is_empty() {
            return false;
        }
        let command_start = draft.text.len() - draft.text.trim_start().len();
        if input.starts_with('/') && !draft.is_block_at(command_start) {
            if !matches!(input, "/exit" | "/quit") {
                self.remember_draft(&draft);
            }
            let (command, arg) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
            let arg = arg.trim();
            self.editor.set(String::new());
            self.completion = None;
            self.completion_cycle = None;
            self.clear_mention();
            match command {
                "/exit" | "/quit" => {
                    if self.pending.is_none() {
                        return true;
                    }
                    self.exit_requested = true;
                    self.log("Finishing submission before stopping…");
                }
                "/help" => self.log_help(),
                "/mode" => match arg {
                    "" => {
                        let current = if !self.options.agent {
                            "chat"
                        } else if self.options.yolo {
                            "agent (--yolo)"
                        } else {
                            "agent"
                        };
                        let selected = if !self.options.agent {
                            0
                        } else if self.options.yolo {
                            2
                        } else {
                            1
                        };
                        self.menu = Some(Menu {
                            title: format!("Mode · current: {current}"),
                            choices: vec![
                                Choice {
                                    label: "Chat · direct conversation (no tools, minimal tokens)"
                                        .into(),
                                    value: Selection::Mode {
                                        agent: false,
                                        yolo: false,
                                    },
                                },
                                Choice {
                                    label: "Agent · coding tools with Y/N review (respects /permissions)".into(),
                                    value: Selection::Mode {
                                        agent: true,
                                        yolo: false,
                                    },
                                },
                                Choice {
                                    label:
                                        "Agent (--yolo) · all file, shell & sub-agent tools allowed"
                                            .into(),
                                    value: Selection::Mode {
                                        agent: true,
                                        yolo: true,
                                    },
                                },
                            ],
                            selected,
                        });
                    }
                    "chat" | "normal" | "off" => self.set_agent_mode(false, false),
                    "agent" | "on" => self.set_agent_mode(true, false),
                    "yolo" => self.set_agent_mode(true, true),
                    _ => self.log("Usage: /mode [chat|agent|yolo]"),
                },
                "/temp" => match arg {
                    "" => {
                        let current = if self.options.temporary {
                            "on (anonymous)"
                        } else {
                            "off (normal)"
                        };
                        self.menu = Some(Menu {
                            title: format!("Temp chat · current: {current}"),
                            choices: vec![
                                Choice {
                                    label: "Normal · save conversations on provider server".into(),
                                    value: Selection::Temporary(false),
                                },
                                Choice {
                                    label:
                                        "Temp (anonymous) · no history saved on server (persisted)"
                                            .into(),
                                    value: Selection::Temporary(true),
                                },
                            ],
                            selected: usize::from(self.options.temporary),
                        });
                    }
                    "on" | "temp" | "temporary" | "anon" | "anonymous" | "true" | "1" => {
                        self.set_temporary(true)
                    }
                    "off" | "normal" | "saved" | "false" | "0" => self.set_temporary(false),
                    _ => self.log("Usage: /temp [on|off]"),
                },
                "/copy" => {
                    if arg.is_empty() {
                        self.copy_last_response(sink);
                    } else {
                        self.log("Usage: /copy");
                    }
                }
                "/status" => self.log_status(sink),
                "/cache" => {
                    match crate::store::cache::Options::parse(
                        &arg.split_whitespace().collect::<Vec<_>>(),
                    ) {
                        Ok(options) => {
                            self.log(if options.prune && !options.dry_run {
                                "Cleaning eligible cache files…"
                            } else {
                                "Checking cache storage…"
                            });
                            self.send(sink, Command::Cache(options));
                        }
                        Err(error) => self.log_error(&format!("Usage: /{error}")),
                    }
                }
                "/thoughts" | "/cot" => {
                    self.handle_thoughts_command(arg, sink);
                }
                "/usage" => {
                    if !arg.is_empty() {
                        self.log("Usage: /usage");
                    } else if !self.has_provider() {
                        self.log_no_provider_guide(false);
                    } else if self.is_api_provider(self.provider_id()) {
                        if self.active.is_none() && self.pending.is_none() {
                            self.phase = "loading".into();
                        }
                        self.log("Checking provider usage…");
                        self.send(sink, Command::Usage(self.options.account.clone()));
                    } else if self.clearing_web_history
                        || self.deleting_conversation.is_some()
                        || self.login_in_progress()
                    {
                        self.log("Finish sign-in or cleanup before checking web account usage.");
                    } else {
                        if self.active.is_none() && self.pending.is_none() {
                            self.phase = "loading".into();
                        }
                        self.log("Checking web account usage limits…");
                        self.send(sink, Command::Usage(self.options.account.clone()));
                    }
                }
                "/provider" => {
                    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
                        Some((s, r)) => (s, r.trim()),
                        None => (arg, ""),
                    };
                    if self.busy() {
                        self.log(
                            "Interrupt the current task before switching provider or account.",
                        );
                    } else if subcmd == "add" && rest.is_empty() {
                        self.open_add_provider_form();
                    } else if matches!(subcmd, "edit" | "set") {
                        if rest.is_empty() && !self.has_provider() {
                            self.log_no_provider_guide(false);
                        } else {
                            let pid = if rest.is_empty() {
                                self.provider_id().to_owned()
                            } else {
                                rest.to_owned()
                            };
                            self.open_edit_provider_form(&pid);
                        }
                    } else if subcmd == "test" {
                        if rest.is_empty() && !self.has_provider() {
                            self.log_no_provider_guide(false);
                        } else {
                            let pid = if rest.is_empty() {
                                self.provider_id().to_owned()
                            } else {
                                rest.to_owned()
                            };
                            self.phase = "loading".into();
                            self.log(&format!("Testing provider '{pid}'…"));
                            self.send(sink, Command::TestProvider(pid));
                        }
                    } else if matches!(subcmd, "remove" | "delete") {
                        if rest.is_empty() {
                            self.log("Usage: /provider remove <ID>");
                        } else {
                            self.phase = "loading".into();
                            self.send(sink, Command::RemoveProvider(rest.to_owned()));
                        }
                    } else if self.status["accounts"].as_array().is_none_or(Vec::is_empty) {
                        self.phase = "loading".into();
                        let target = (!arg.is_empty()).then(|| arg.to_owned());
                        self.send(sink, Command::Providers(target));
                    } else if arg.is_empty() {
                        self.open_providers();
                    } else {
                        self.apply_provider_arg(arg, Some(sink));
                    }
                }
                "/account" => {
                    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
                        Some((s, r)) => (s, r.trim()),
                        None => (arg, ""),
                    };
                    match subcmd {
                        "status" | "view" | "hide" => {
                            if let Some(account_id) =
                                self.resolve_account_session_target(subcmd, rest)
                            {
                                self.send(
                                    sink,
                                    Command::AccountSession {
                                        account_id,
                                        action: subcmd.into(),
                                    },
                                );
                            }
                        }
                        "login" => {
                            if self.busy() {
                                self.log(
                                    "Interrupt the current task before changing account session state.",
                                );
                            } else if rest.is_empty() {
                                if self.status["providers"]
                                    .as_array()
                                    .is_none_or(Vec::is_empty)
                                {
                                    self.phase = "loading".into();
                                    self.send(sink, Command::LoginPicker);
                                } else {
                                    self.open_account_login_picker();
                                }
                            } else {
                                self.login_account_target(rest, sink);
                            }
                        }
                        "refresh" => {
                            if self.busy() {
                                self.log(
                                    "Interrupt the current task before changing account session state.",
                                );
                            } else if let Some(account_id) =
                                self.resolve_account_session_target(subcmd, rest)
                            {
                                if self.active.is_none() {
                                    self.phase = "loading".into();
                                }
                                let seq = self
                                    .next_refresh_seq(super::worker::RefreshKind::AccountSession);
                                self.send(sink, Command::RefreshAccountSession { account_id, seq });
                            }
                        }
                        "clear-history" => {
                            if !rest.is_empty() {
                                self.log("Usage: /account clear-history");
                            } else {
                                self.open_history_clear();
                            }
                        }
                        "help" => {
                            self.log(
                                "Usage: /account [TARGET | login|view|hide|refresh|status|add|rename|remove|clear-history]",
                            );
                        }
                        _ if self.busy() => {
                            self.log(
                                "Interrupt the current task before switching or managing accounts.",
                            );
                        }
                        "add" => match self.parse_account_add_args(rest) {
                            Ok((provider, id, label, login)) => {
                                self.add_account(&provider, id, label, login, sink)
                            }
                            Err(e) => self.log(&e),
                        },
                        "rename" => self.rename_account_arg(rest, sink),
                        "remove" | "delete" => {
                            if rest.is_empty() {
                                self.log("Usage: /account remove <ID>");
                            } else {
                                self.remove_account_arg(rest, sink);
                            }
                        }
                        "" => {
                            if self.status["accounts"].as_array().is_none_or(Vec::is_empty) {
                                self.phase = "loading".into();
                                self.send(sink, Command::Accounts(None));
                            } else {
                                self.open_accounts();
                            }
                        }
                        _ => {
                            if self.status["accounts"].as_array().is_none_or(Vec::is_empty) {
                                self.phase = "loading".into();
                                self.send(sink, Command::Accounts(Some(arg.to_owned())));
                            } else {
                                self.apply_account_arg(arg, Some(sink));
                            }
                        }
                    }
                }
                "/model" => {
                    if !self.has_provider() {
                        self.log_no_provider_guide(false);
                    } else if arg.is_empty() || arg == "refresh" {
                        let refresh = arg == "refresh";
                        if refresh && self.busy() {
                            self.log("Finish the current task before refreshing model choices.");
                        } else {
                            if self.active.is_none() {
                                self.phase = "loading".into();
                            }
                            let seq = self.next_refresh_seq(super::worker::RefreshKind::Models);
                            if refresh {
                                self.log("Refreshing model choices…");
                            }
                            self.send(
                                sink,
                                Command::Models {
                                    account: self.options.account.clone(),
                                    refresh,
                                    seq,
                                },
                            );
                        }
                    } else {
                        self.options.overrides.insert("model".into());
                        self.options.overrides.insert("thinking".into());
                        self.options.thinking = None;
                        self.options.model = if arg == "default" {
                            None
                        } else {
                            Some(arg.into())
                        };
                        if self.active.is_none() {
                            self.active_model = None;
                        }
                        self.save_model_preference();
                        self.log("Model selection saved for the next turn.");
                    }
                }
                "/theme" => {
                    let root = self.preferences.as_ref().and_then(|p| p.root());
                    let catalog = theme::load_catalog(root);
                    for warning in &catalog.warnings {
                        self.log_warning(&format!("Theme file skipped ({warning})"));
                    }
                    if arg.is_empty() {
                        let selected = catalog
                            .themes
                            .iter()
                            .position(|t| t.id == self.theme.id)
                            .unwrap_or(0);
                        let choices = catalog
                            .themes
                            .into_iter()
                            .map(|t| Choice {
                                label: t.name.clone(),
                                value: Selection::Theme(t),
                            })
                            .collect();
                        self.theme_preview_origin = Some(self.theme.clone());
                        self.menu = Some(Menu {
                            title: "Theme".into(),
                            choices,
                            selected,
                        });
                    } else if arg.eq_ignore_ascii_case("reload") {
                        self.theme_preview_origin = None;
                        let reloaded = catalog
                            .find(&self.theme.id)
                            .unwrap_or_else(|| catalog.default_theme());
                        self.theme = reloaded;
                        let source_note = if catalog.loaded_files.is_empty() {
                            "built-in defaults".to_owned()
                        } else {
                            format!("{} file(s)", catalog.loaded_files.len())
                        };
                        let plain = format!("Theme reloaded: {} ({source_note})", self.theme.name);
                        self.log_spans(
                            &plain,
                            vec![
                                ("· ".into(), Face::ACCENT),
                                (plain.clone(), Face::HIGHLIGHT_BOLD),
                            ],
                        );
                    } else if let Some(theme) = catalog.find(arg) {
                        self.theme_preview_origin = None;
                        self.choose_theme(theme);
                    } else {
                        self.log("Unknown theme. Use /theme to select a palette or /theme reload.");
                    }
                }
                "/inspector" => {
                    if arg.is_empty() {
                        let cfg = self.layout.inspector;
                        self.open_inspector_menu(cfg, 0);
                    } else {
                        let mut cfg = self.layout.inspector;
                        let mut valid = true;
                        let mut explicit_follow = false;
                        for token in arg.split_whitespace() {
                            match token.to_ascii_lowercase().as_str() {
                                "inline" => cfg.mode = InspectorMode::Inline,
                                "side" => cfg.mode = InspectorMode::Side,
                                "off" => cfg.mode = InspectorMode::Off,
                                "fit" => cfg.after_turn = AfterTurnPolicy::Fit,
                                "collapse" => cfg.after_turn = AfterTurnPolicy::Collapse,
                                "keep" => cfg.after_turn = AfterTurnPolicy::Keep,
                                "follow" | "auto" => {
                                    cfg.follow = true;
                                    explicit_follow = true;
                                }
                                "manual" => {
                                    cfg.follow = false;
                                    explicit_follow = true;
                                }
                                other => {
                                    if let Ok(pct) = other.trim_end_matches('%').parse::<u8>() {
                                        if (INSPECTOR_MIN_WIDTH_PCT..=INSPECTOR_MAX_WIDTH_PCT)
                                            .contains(&pct)
                                        {
                                            cfg.width_pct = pct;
                                        } else {
                                            valid = false;
                                            break;
                                        }
                                    } else {
                                        valid = false;
                                        break;
                                    }
                                }
                            }
                        }
                        if valid {
                            self.inspector_preview_origin = None;
                            self.apply_inspector_config(cfg, true);
                            if explicit_follow {
                                self.tool_blocks.apply_follow_default(cfg.follow);
                            }
                        } else {
                            self.log("Usage: /inspector [inline|side|off | 35..=70 | fit|collapse|keep | follow|manual]");
                        }
                    }
                }
                "/browser" => {
                    let parsed = crate::browser_control::terminal::parse(arg);
                    match parsed {
                        Ok(args) if args["action"] == "help" => {
                            self.log(crate::browser_control::HELP)
                        }
                        Ok(_) if self.busy() => self.log(
                            "Interrupt the current task before controlling the browser session.",
                        ),
                        Ok(args) => {
                            let session =
                                crate::browser_control::workspace_session(&self.options.workspace);
                            match crate::browser_control::request(
                                &args,
                                &self.options.account,
                                &session,
                            ) {
                                Ok(request) => self.send(sink, Command::BrowserControl(request)),
                                Err(error) => self.log(&error),
                            }
                        }
                        Err(error) => self.log(&error),
                    }
                }
                "/workspace" | "/ws" => {
                    if self.busy() {
                        self.log("Interrupt with Esc before switching workspaces.");
                    } else {
                        self.phase = "loading".into();
                        self.send(sink, Command::ListWorkspaces);
                    }
                }
                "/resume" => {
                    if self.busy() {
                        self.log("Interrupt with Esc before resuming another conversation.");
                    } else {
                        self.phase = "loading".into();
                        let command = if arg.is_empty() {
                            Command::List(
                                self.options.workspace.clone(),
                                self.options.account.clone(),
                            )
                        } else {
                            Command::Load(arg.into(), self.options.clone())
                        };
                        self.send(sink, command);
                    }
                }
                "/new" | "/clear" => {
                    if self.busy() {
                        self.log("Interrupt with Esc before starting a new conversation.");
                        return false;
                    }
                    self.conversation_id = None;
                    self.conversation_temporary = None;
                    self.pending_temporary = None;
                    self.reset_temporary_to_preference();
                    self.files.clear();
                    self.in_chars = 0;
                    self.out_chars = 0;
                    self.in_tokens = 0;
                    self.out_tokens = 0;
                    self.active_model = None;
                    self.phase = "ready".into();
                    self.copy_response.clear();
                    self.subagents.clear();
                    self.tool_approvals.clear();
                    self.answered_approvals.clear();
                    self.inspector_zoom = false;
                    self.inspector_zoom_scroll = 0;
                    self.reset_scroll();
                    self.clear_selection();
                    self.clear_painted_regions();
                    if command == "/clear" {
                        self.transcript.clear();
                        self.tool_blocks.clear();
                    } else {
                        self.seal_active_tool_block(true);
                    }
                    self.log("New conversation. Saved conversations are available in /resume.");
                }
                "/sandbox" => {
                    use crate::agent::sandbox::{ApprovalMode, ExecutionPolicy, NetworkMode};
                    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
                        Some((s, r)) => (s, r.trim()),
                        None => (arg, ""),
                    };
                    match subcmd {
                        "" => {
                            self.open_sandbox_menu();
                        }
                        "help" => {
                            self.log_heading("Sandbox Help");
                            self.log("/sandbox                 Open interactive sandbox & shell-network picker");
                            self.log("/sandbox status          Show OS driver capabilities and active policy");
                            self.log("/sandbox default         Workspace write, shell net off, Y/N for edit & shell");
                            self.log("/sandbox auto            Workspace write, shell net off, auto-approve inside sandbox");
                            self.log(
                                "/sandbox read-only       No file writes, safe codebase inspection",
                            );
                            self.log("/sandbox strict          Workspace-only read, no web_fetch, no escalation, Y/N");
                            self.log("/sandbox net off         Block outbound network inside shell commands only (LLM & web_fetch still work)");
                            self.log("/sandbox net allowlist   Allow shell network only to allowlisted domains via host proxy");
                            self.log("/sandbox net public      Allow public internet in shell while blocking private/loopback/metadata IPs");
                        }
                        "status" => {
                            let caps = crate::agent::sandbox::probe_host_sandbox();
                            let driver =
                                crate::rpc::pb::SandboxDriverKind::try_from(caps.active_driver)
                                    .map(|d| format!("{d:?}"))
                                    .unwrap_or_else(|_| "Unknown".into());
                            let pol = self.options.effective_policy();
                            self.log_heading("Sandbox");
                            self.log(&format!(
                                "Driver: {driver} (available={}, degraded={}, net_iso={}, proxy={})",
                                caps.available,
                                caps.degraded,
                                caps.supports_network_isolation,
                                caps.supports_domain_proxy
                            ));
                            self.log(&format!("Active policy: {}", pol.summary()));
                            if !pol.sandbox.filesystem.extra_write_paths.is_empty() {
                                self.log(&format!(
                                    "Extra write dirs: {}",
                                    pol.sandbox.filesystem.extra_write_paths.join(", ")
                                ));
                            }
                            if !pol.sandbox.network.allow_domains.is_empty() {
                                self.log(&format!(
                                    "Allow domains: {}",
                                    pol.sandbox.network.allow_domains.join(", ")
                                ));
                            }
                            if let Some(reason) = caps.unavailable_reason {
                                self.log(&format!("Unavailable reason: {reason}"));
                            }
                            if let Some(hint) = caps.remediation_hint {
                                self.log(&format!("Hint: {hint}"));
                            }
                        }
                        "default" => {
                            let mut pol = ExecutionPolicy::default_coding();
                            pol.approval.shell_rules =
                                self.options.policy.approval.shell_rules.clone();
                            self.apply_policy(pol);
                        }
                        "auto" | "auto-in-sandbox" => {
                            let mut pol = ExecutionPolicy::default_coding();
                            pol.approval.mode = ApprovalMode::AutoInSandbox;
                            pol.approval.shell_rules =
                                self.options.policy.approval.shell_rules.clone();
                            self.apply_policy(pol);
                        }
                        "read-only" | "readonly" => {
                            let mut pol = ExecutionPolicy::read_only();
                            pol.approval.shell_rules =
                                self.options.policy.approval.shell_rules.clone();
                            self.apply_policy(pol);
                        }
                        "strict" => {
                            let mut pol = ExecutionPolicy::strict();
                            pol.approval.shell_rules =
                                self.options.policy.approval.shell_rules.clone();
                            self.apply_policy(pol);
                        }
                        "net" => {
                            let mut pol = self.options.effective_policy();
                            match rest {
                                "off" => {
                                    pol.sandbox.network.shell_mode = NetworkMode::Off;
                                    self.apply_policy(pol);
                                }
                                "allowlist" => {
                                    pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
                                    self.apply_policy(pol);
                                }
                                "public" | "allow-public" => {
                                    pol.sandbox.network.shell_mode = NetworkMode::AllowPublic;
                                    self.apply_policy(pol);
                                }
                                _ => {
                                    self.log("Usage: /sandbox net off|allowlist|public");
                                }
                            }
                        }
                        _ => {
                            self.log("Usage: /sandbox [status|help|default|auto|read-only|strict|net off|net allowlist|net public]");
                        }
                    }
                }
                "/permissions" => {
                    use crate::agent::sandbox::ExecutionPolicy;
                    use crate::core::model::{
                        PACK_BROWSER, PACK_DELEGATE, PACK_FS_EDIT, PACK_FS_READ, PACK_SHELL,
                    };
                    let (subcmd, rest) = match arg.split_once(char::is_whitespace) {
                        Some((s, r)) => (s, r.trim()),
                        None => (arg, ""),
                    };
                    if arg.is_empty() {
                        let current = self.options.effective_policy();
                        self.open_permissions(current, 0);
                    } else if subcmd == "rules" && rest.is_empty() {
                        let rules = &self.options.policy.approval.shell_rules;
                        let allow = if rules.allow.is_empty() {
                            "(none)".to_owned()
                        } else {
                            rules.allow.join(", ")
                        };
                        let deny = if rules.deny.is_empty() {
                            "(none)".to_owned()
                        } else {
                            rules.deny.join(", ")
                        };
                        self.log(&format!("Shell rules — allow: {allow} | deny: {deny}"));
                    } else if subcmd == "allow" {
                        if rest.is_empty() {
                            self.log("Usage: /permissions allow <pattern>");
                        } else if !self
                            .options
                            .policy
                            .approval
                            .shell_rules
                            .allow
                            .iter()
                            .any(|p| p == rest)
                        {
                            self.options
                                .policy
                                .approval
                                .shell_rules
                                .allow
                                .push(rest.to_owned());
                            if let Some(data) = &self.preferences {
                                if let Err(e) = data.set_shell_rules(
                                    self.options.policy.approval.shell_rules.clone(),
                                ) {
                                    self.log_error(&format!(
                                        "Shell allow rule could not be saved: {e}"
                                    ));
                                }
                            }
                            self.log(&format!("Added shell allow rule: {rest}"));
                        } else {
                            self.log(&format!("Shell allow rule already exists: {rest}"));
                        }
                    } else if subcmd == "deny" {
                        if rest.is_empty() {
                            self.log("Usage: /permissions deny <pattern>");
                        } else if !self
                            .options
                            .policy
                            .approval
                            .shell_rules
                            .deny
                            .iter()
                            .any(|p| p == rest)
                        {
                            self.options
                                .policy
                                .approval
                                .shell_rules
                                .deny
                                .push(rest.to_owned());
                            if let Some(data) = &self.preferences {
                                if let Err(e) = data.set_shell_rules(
                                    self.options.policy.approval.shell_rules.clone(),
                                ) {
                                    self.log_error(&format!(
                                        "Shell deny rule could not be saved: {e}"
                                    ));
                                }
                            }
                            self.log(&format!("Added shell deny rule: {rest}"));
                        } else {
                            self.log(&format!("Shell deny rule already exists: {rest}"));
                        }
                    } else if subcmd == "rm-allow" {
                        if rest.is_empty() {
                            self.log("Usage: /permissions rm-allow <pattern>");
                        } else {
                            let before = self.options.policy.approval.shell_rules.allow.len();
                            self.options
                                .policy
                                .approval
                                .shell_rules
                                .allow
                                .retain(|p| p != rest);
                            if self.options.policy.approval.shell_rules.allow.len() < before {
                                if let Some(data) = &self.preferences {
                                    if let Err(e) = data.set_shell_rules(
                                        self.options.policy.approval.shell_rules.clone(),
                                    ) {
                                        self.log_error(&format!(
                                            "Shell allow rule could not be saved: {e}"
                                        ));
                                    }
                                }
                                self.log(&format!("Removed shell allow rule: {rest}"));
                            } else {
                                self.log(&format!("Shell allow rule not found: {rest}"));
                            }
                        }
                    } else if subcmd == "rm-deny" {
                        if rest.is_empty() {
                            self.log("Usage: /permissions rm-deny <pattern>");
                        } else {
                            let before = self.options.policy.approval.shell_rules.deny.len();
                            self.options
                                .policy
                                .approval
                                .shell_rules
                                .deny
                                .retain(|p| p != rest);
                            if self.options.policy.approval.shell_rules.deny.len() < before {
                                if let Some(data) = &self.preferences {
                                    if let Err(e) = data.set_shell_rules(
                                        self.options.policy.approval.shell_rules.clone(),
                                    ) {
                                        self.log_error(&format!(
                                            "Shell deny rule could not be saved: {e}"
                                        ));
                                    }
                                }
                                self.log(&format!("Removed shell deny rule: {rest}"));
                            } else {
                                self.log(&format!("Shell deny rule not found: {rest}"));
                            }
                        }
                    } else {
                        let existing_rules = self.options.policy.approval.shell_rules.clone();
                        match arg {
                            "readonly" | "read-only" | "read" | "safe" => {
                                let mut pol = ExecutionPolicy::read_only();
                                pol.approval.shell_rules = existing_rules;
                                self.apply_policy(pol);
                            }
                            "strict" => {
                                let mut pol = ExecutionPolicy::strict();
                                pol.approval.shell_rules = existing_rules;
                                self.apply_policy(pol);
                            }
                            "default" | "all" | "full" => {
                                let mut pol = ExecutionPolicy::default_coding();
                                pol.approval.shell_rules = existing_rules;
                                self.apply_policy(pol);
                            }
                            _ => {
                                let mut pol = self.options.effective_policy();
                                let mut ok = true;
                                for token in arg.split_whitespace() {
                                    let (enable, name) = if let Some(n) = token.strip_prefix('+') {
                                        (true, n)
                                    } else if let Some(n) = token.strip_prefix('-') {
                                        (false, n)
                                    } else {
                                        (true, token)
                                    };
                                    if let Some(auto_name) = name.strip_prefix("auto:") {
                                        Self::materialize_auto_in_sandbox_to_ask_all(&mut pol);
                                        match auto_name {
                                            "read" | "ast" => {
                                                pol.set_pack_auto_approved(PACK_FS_READ, enable)
                                            }
                                            "edit" | "write" => {
                                                pol.set_pack_auto_approved(PACK_FS_EDIT, enable)
                                            }
                                            "shell" => {
                                                pol.set_pack_auto_approved(PACK_SHELL, enable)
                                            }
                                            "browser" | "web" => {
                                                pol.set_pack_auto_approved(PACK_BROWSER, enable)
                                            }
                                            "subagent" | "subagents" => {
                                                pol.set_pack_auto_approved(PACK_DELEGATE, enable)
                                            }
                                            _ => {
                                                ok = false;
                                                break;
                                            }
                                        }
                                    } else {
                                        match name {
                                            "read" | "ast" => pol.set_pack(PACK_FS_READ, enable),
                                            "edit" | "write" => pol.set_pack(PACK_FS_EDIT, enable),
                                            "shell" => pol.set_pack(PACK_SHELL, enable),
                                            "browser" | "web" => pol.set_pack(PACK_BROWSER, enable),
                                            "subagent" | "subagents" => {
                                                pol.set_pack(PACK_DELEGATE, enable)
                                            }
                                            _ => {
                                                ok = false;
                                                break;
                                            }
                                        }
                                    }
                                }
                                if ok {
                                    self.apply_policy(pol);
                                } else {
                                    self.log("Usage: /permissions [readonly|strict|default|all | rules | allow <pat> | deny <pat> | rm-allow <pat> | rm-deny <pat> | +/-read +/-edit +/-shell +/-browser +/-subagent | +/-auto:<cap>]");
                                }
                            }
                        }
                    }
                }
                "/pace" => {
                    use crate::gemini::HumanPace;
                    if arg.is_empty() {
                        let current = self
                            .options
                            .pace
                            .unwrap_or_else(|| crate::gemini::load_human_pace(None));
                        self.menu = Some(Menu {
                            title: format!("Humanization pace · current: {}", current.as_str()),
                            choices: vec![
                                Choice {
                                    label: HumanPace::Fast.description().into(),
                                    value: Selection::Pace(HumanPace::Fast),
                                },
                                Choice {
                                    label: HumanPace::Low.description().into(),
                                    value: Selection::Pace(HumanPace::Low),
                                },
                                Choice {
                                    label: HumanPace::High.description().into(),
                                    value: Selection::Pace(HumanPace::High),
                                },
                                Choice {
                                    label: HumanPace::Os.description().into(),
                                    value: Selection::Pace(HumanPace::Os),
                                },
                            ],
                            selected: match current {
                                HumanPace::Fast => 0,
                                HumanPace::Low => 1,
                                HumanPace::High => 2,
                                HumanPace::Os => 3,
                            },
                        });
                    } else if let Some(pace) = HumanPace::parse(arg) {
                        self.options.pace = Some(pace);
                        crate::gemini::set_human_pace(None, pace);
                        self.send(sink, Command::Pace(pace));
                        self.log(&format!("Humanization pace set to {}", pace.description()));
                    } else {
                        self.log("Usage: /pace [fast|low|high|os]");
                    }
                }
                "/prompts" => match arg {
                    "" | "status" => {
                        let status = crate::agent::inspect_prompt_status(
                            None,
                            Some(&self.options.workspace),
                        );
                        self.log_heading("Agent Prompts & Instructions");
                        self.log_kv(
                            "· ",
                            Face::ACCENT,
                            "Prompts dir",
                            &status.prompts_dir.display().to_string(),
                            Face::TEXT,
                        );
                        self.log_kv(
                            "· ",
                            Face::ACCENT,
                            "system.md",
                            &format!(
                                "{} ({})",
                                status.system_file.display(),
                                if status.system_active {
                                    "active"
                                } else {
                                    "default"
                                }
                            ),
                            if status.system_active {
                                Face::HIGHLIGHT_BOLD
                            } else {
                                Face::MUTED
                            },
                        );
                        self.log_kv(
                            "· ",
                            Face::ACCENT,
                            "tools.toml",
                            &format!(
                                "{} ({} tool override(s))",
                                status.tools_toml_file.display(),
                                status.override_tool_count
                            ),
                            if status.override_tool_count > 0 {
                                Face::HIGHLIGHT_BOLD
                            } else {
                                Face::MUTED
                            },
                        );
                        self.log_kv(
                            "· ",
                            Face::ACCENT,
                            "subagent.md",
                            &format!(
                                "{} ({})",
                                status.subagent_file.display(),
                                if status.subagent_active {
                                    "active"
                                } else {
                                    "default"
                                }
                            ),
                            if status.subagent_active {
                                Face::HIGHLIGHT_BOLD
                            } else {
                                Face::MUTED
                            },
                        );
                        if status.instruction_files.is_empty() {
                            self.log("  No AGENTS.md instruction files currently loaded.");
                        } else {
                            for path in status.instruction_files {
                                self.log_kv(
                                    "· ",
                                    Face::ACCENT,
                                    "AGENTS.md",
                                    &path.display().to_string(),
                                    Face::HIGHLIGHT,
                                );
                            }
                        }
                        self.log("Use `/prompts init` to write default system.md, tools.toml, and subagent.md templates.");
                    }
                    "init" => {
                        let registry = crate::agent::ToolRegistry::with_builtin_coding_tools();
                        match crate::agent::init_prompt_files(None, &registry) {
                            Ok((dir, created)) => {
                                if created.is_empty() {
                                    self.log(&format!(
                                            "Prompt template files already exist in {}; nothing overwritten.",
                                            dir.display()
                                        ));
                                } else {
                                    self.log(&format!(
                                        "Created editable prompt files in {}: {}",
                                        dir.display(),
                                        created.join(", ")
                                    ));
                                }
                            }
                            Err(e) => {
                                self.log_error(&format!("Could not initialize prompt files: {e}"))
                            }
                        }
                    }
                    _ => self.log("Usage: /prompts [status|init]"),
                },
                "/debug" => {
                    if arg.is_empty() {
                        self.menu = Some(Menu {
                            title: format!(
                                "Debug level · current: {} ({})",
                                self.debug.level,
                                DebugLogger::label(self.debug.level)
                            ),
                            choices: vec![
                                Choice {
                                    label: "0 · off (normal compact output)".into(),
                                    value: Selection::Debug(0),
                                },
                                Choice {
                                    label: "1 · info (live phases, browser steps, tool timings)"
                                        .into(),
                                    value: Selection::Debug(1),
                                },
                                Choice {
                                    label: "2 · trace (full tool args, output snippets, IDs)"
                                        .into(),
                                    value: Selection::Debug(2),
                                },
                            ],
                            selected: usize::from(self.debug.level.min(2)),
                        });
                    } else if let Some(level) = DebugLogger::parse_level(arg) {
                        self.set_debug_level(level);
                    } else {
                        self.log("Usage: /debug [0|1|2|off|info|trace]");
                    }
                }
                _ => self
                    .log_error("Unknown command. Type /help or press Tab to complete a command."),
            }
            return false;
        }
        if self.pending.is_some() || self.phase == "loading" {
            self.log("Waiting for the current submission. Your draft is kept.");
            return false;
        }
        if self.active.is_none() && !self.has_provider() {
            self.log_no_provider_guide(true);
            return false;
        }
        if self.active.is_none() && self.human_required() {
            if self.login_in_progress() {
                self.log("Waiting for sign-in and model setup. Your draft is kept.");
            } else {
                let auth_required = self
                    .account()
                    .is_some_and(|account| account["state"] == "auth_required");
                self.log_human_action_guide(auth_required, None, true);
            }
            return false;
        }
        let prepared = match crate::input::prepare_with_literals(
            &draft.text,
            &self.options.workspace,
            &self.files,
            &draft.literal_ranges(),
        ) {
            Ok(p) => p,
            Err(e) => {
                self.error(&e.to_string());
                return false;
            }
        };
        let mut history_draft = draft.clone();
        history_draft.apply_promotions(&prepared.promotions);
        self.log_prompt(&history_draft.display_text());
        for warning in &prepared.warnings {
            self.log_warning(warning);
        }
        for display in &prepared.resolved_mentions {
            if let Some(recent) =
                super::mentions::recent_mention_from_resolved(&self.options.workspace, display)
            {
                self.remember_mention(recent);
            }
        }
        self.remember_draft(&history_draft);
        self.reset_scroll();
        self.clear_selection();
        self.pending = Some((history_draft, std::mem::take(&mut self.files)));
        self.editor.set(String::new());
        self.completion = None;
        self.clear_mention();
        let command = if let Some(id) = &self.active {
            Command::Steer {
                id: id.clone(),
                message: prepared.text,
                files: prepared.files,
                temp_files: prepared.temp_files,
                account: self.options.account.clone(),
            }
        } else {
            self.phase = if prepared.files.is_empty() {
                "starting"
            } else {
                "uploading"
            }
            .into();
            self.started = Instant::now();
            if !self.options.temporary && self.conversation_temporary == Some(true) {
                self.conversation_id = None;
                self.conversation_temporary = None;
            }
            let request = self
                .options
                .agent_request(prepared.text, self.conversation_id.clone());
            self.pending_temporary = Some(request.is_temporary());
            Command::Start(request, prepared.files, prepared.temp_files)
        };
        self.send(sink, command);
        false
    }

    pub(super) fn confirm_conversation_delete(&mut self) {
        if self.busy() {
            return;
        }
        let Some(choice) = self.menu.as_ref().and_then(|m| m.choices.get(m.selected)) else {
            return;
        };
        let Selection::Resume(id) = &choice.value else {
            return;
        };
        let id = id.clone();
        let label = clip(&choice.label, 72);
        self.resume_notice = None;
        self.resume_menu = self.menu.take();
        self.menu = Some(Menu {
            title: "Delete conversation? · d confirm · Esc cancel".into(),
            choices: vec![
                Choice {
                    label: "Cancel".into(),
                    value: Selection::CancelDelete,
                },
                Choice {
                    label: format!("Delete: {label}"),
                    value: Selection::DeleteConversation(id),
                },
            ],
            selected: 0,
        });
    }

    pub(super) fn delete_conversation_key(&mut self, sink: &mut dyn EffectSink) {
        if self.resume_menu.is_some() {
            if let Some(menu) = self.menu.as_mut() {
                if let Some(index) = menu
                    .choices
                    .iter()
                    .position(|choice| matches!(choice.value, Selection::DeleteConversation(_)))
                {
                    menu.selected = index;
                    self.select(sink);
                }
            }
        } else {
            self.confirm_conversation_delete();
        }
    }

    pub(super) fn clear_resume_web_history(&mut self) {
        if self.resume_menu.is_none()
            && self.menu.as_ref().is_some_and(|menu| {
                matches!(
                    menu.choices.first().map(|choice| &choice.value),
                    Some(Selection::Resume(_))
                )
            })
        {
            self.open_history_clear();
        }
    }

    pub(super) fn move_menu(&mut self, up: bool) {
        let preview_theme = if let Some(menu) = &mut self.menu {
            menu.selected = if up {
                menu.selected.saturating_sub(1)
            } else {
                menu.selected
                    .saturating_add(1)
                    .min(menu.choices.len().saturating_sub(1))
            };
            match menu.choices.get(menu.selected).map(|c| &c.value) {
                Some(Selection::Theme(theme)) => Some(theme.clone()),
                _ => None,
            }
        } else {
            None
        };
        if let Some(theme) = preview_theme {
            self.theme = theme;
        }
    }

    pub(super) fn close_menu(&mut self) {
        if let Some(original) = self.theme_preview_origin.take() {
            self.theme = original;
        }
        if let Some(original) = self.inspector_preview_origin.take() {
            self.layout.inspector = original;
            self.tool_blocks
                .apply_after_turn_policy(original.after_turn);
            self.tool_blocks.bump_layout_rev();
        }
        self.menu = self.resume_menu.take();
    }

    pub(super) fn select(&mut self, sink: &mut dyn EffectSink) {
        self.theme_preview_origin = None;
        self.inspector_preview_origin = None;
        let Some(mut menu) = self.menu.take() else {
            return;
        };
        if menu.choices.is_empty() {
            return;
        }
        match menu.choices.remove(menu.selected).value {
            Selection::Provider {
                account_id,
                provider_id,
                provider_name,
            }
            | Selection::Account {
                account_id,
                provider_id,
                provider_name,
            } => {
                self.switch_provider_with_sink(
                    &account_id,
                    &provider_id,
                    &provider_name,
                    Some(sink),
                );
            }
            Selection::SetupProvider {
                provider_id,
                provider_name,
            } => {
                self.begin_provider_setup(&provider_id, &provider_name, false, sink);
            }
            Selection::LoginWebProvider {
                account_id,
                provider_id,
                provider_name,
            } => {
                if let Some(account_id) = account_id {
                    if account_id != self.options.account {
                        self.switch_provider_with_sink(
                            &account_id,
                            &provider_id,
                            &provider_name,
                            Some(sink),
                        );
                    }
                    self.send(
                        sink,
                        Command::AccountSession {
                            account_id,
                            action: "login".into(),
                        },
                    );
                } else {
                    self.begin_provider_setup(&provider_id, &provider_name, true, sink);
                }
            }
            Selection::AddAccount { provider_id, .. } => {
                self.open_account_add_provider_picker(&provider_id);
            }
            Selection::AddAccountProvider {
                provider_id,
                provider_name,
            } => {
                self.open_account_add_prompt(&provider_id, &provider_name);
            }
            Selection::DeleteAccount(id) => {
                self.phase = "loading".into();
                self.send(sink, Command::RemoveAccount(id));
            }
            Selection::AddApiProvider => {
                self.open_add_provider_form();
            }
            Selection::Model(model) => {
                self.options.overrides.insert("model".into());
                self.options.overrides.insert("thinking".into());
                self.options.thinking = model.level().id.clone();
                self.options.model = model.id;
                if self.active.is_none() {
                    self.active_model = None;
                }
                self.save_model_preference();
                let model_name = self.model_label().to_owned();
                let thinking_name = self.thinking_label().to_owned();
                let plain = format!("Next turn: {model_name} · thinking {thinking_name}");
                self.log_spans(
                    &plain,
                    vec![
                        ("· ".into(), Face::ACCENT),
                        ("Next turn: ".into(), Face::MUTED),
                        (model_name, Face::ACCENT_BOLD),
                        (" · thinking ".into(), Face::MUTED),
                        (thinking_name, Face::HIGHLIGHT_BOLD),
                    ],
                );
            }
            Selection::Theme(theme) => self.choose_theme(theme),
            Selection::Inspector { config, .. } => self.apply_inspector_config(config, true),
            Selection::Mode { agent, yolo } => self.set_agent_mode(agent, yolo),
            Selection::Temporary(temporary) => self.set_temporary(temporary),
            Selection::Permission { policy, .. } => self.apply_policy(*policy),
            Selection::SandboxPreset(policy) => self.apply_policy(*policy),
            Selection::Shell(allow) => {
                let mut policy = self.options.effective_policy();
                policy.set_pack(crate::core::model::PACK_SHELL, allow);
                self.apply_policy(policy);
            }
            Selection::Pace(pace) => {
                self.options.pace = Some(pace);
                crate::gemini::set_human_pace(None, pace);
                self.send(sink, Command::Pace(pace));
                self.log(&format!("Humanization pace set to {}", pace.description()));
            }
            Selection::Debug(level) => self.set_debug_level(level),
            Selection::Workspace {
                id,
                name,
                root_path,
                profile_id,
            } => {
                self.active_workspace_id = Some(id.clone());
                self.active_workspace_name = Some(name.clone());
                if let Some(root) = root_path.as_deref().filter(|p| !p.trim().is_empty()) {
                    self.options.workspace = std::path::PathBuf::from(root);
                }
                self.conversation_id = None;
                self.phase = "ready".into();
                self.send(sink, Command::SelectWorkspace(Some(id)));
                let path_hint = root_path
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .map(|p| format!(" · {p}"))
                    .unwrap_or_default();
                self.log(&format!(
                    "Switched workspace → {name} ({profile_id}){path_hint}"
                ));
            }
            Selection::UserQuestionOption {
                interaction_id,
                option_id,
                label,
            } => {
                self.send(
                    sink,
                    Command::RespondUserQuestion {
                        interaction_id,
                        selected_option_ids: vec![option_id],
                        free_text: None,
                    },
                );
                self.log(&format!("Answered: {label}"));
            }
            Selection::Resume(id) => {
                self.phase = "loading".into();
                self.send(sink, Command::Load(id, self.options.clone()));
            }
            Selection::CancelDelete => self.close_menu(),
            Selection::DeleteConversation(id) => {
                self.menu = self.resume_menu.take();
                self.phase = "loading".into();
                self.deleting_conversation = Some(id.clone());
                if let Err(error) =
                    sink.send_command(Command::DeleteConversation(id, self.options.clone()))
                {
                    self.update(Update::ConversationDeleteError(format!(
                        "could not queue deletion: {error}"
                    )));
                }
            }
        }
    }

    pub(super) fn handle_thoughts_command(&mut self, arg: &str, sink: &mut dyn EffectSink) {
        use super::thoughts_view::ThoughtsViewState;
        use crate::domain::{ListThoughtsFilter, ThoughtsDisplayMode};

        let trimmed = arg.trim();
        let mut parts = trimmed.split_whitespace();
        let sub = parts.next().unwrap_or("");
        let rest = trimmed.strip_prefix(sub).map(str::trim).unwrap_or("");

        match sub {
            "" => {
                let mut filter = ListThoughtsFilter {
                    limit: 50,
                    ..Default::default()
                };
                let scope_label = if let Some(conv) = self.conversation_id.clone() {
                    filter.conversation_id = Some(conv);
                    "current conversation".to_owned()
                } else if let Some(ws_id) = self.active_workspace_id.clone() {
                    filter.workspace = Some(ws_id);
                    "workspace".to_owned()
                } else {
                    filter.workspace = Some(self.options.workspace.to_string_lossy().into_owned());
                    "workspace".to_owned()
                };
                self.thoughts_view = Some(ThoughtsViewState::new_browser(
                    scope_label,
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "all" => {
                let filter = ListThoughtsFilter {
                    limit: 50,
                    ..Default::default()
                };
                self.thoughts_view = Some(ThoughtsViewState::new_browser(
                    "all workspaces".to_owned(),
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "search" => {
                if rest.is_empty() {
                    self.log_error("Usage: /thoughts search <query>");
                    return;
                }
                let filter = ListThoughtsFilter {
                    query: Some(rest.to_owned()),
                    limit: 50,
                    ..Default::default()
                };
                self.thoughts_view = Some(ThoughtsViewState::new_browser(
                    format!("search: {rest}"),
                    filter.clone(),
                    self.thoughts_config.retention_days,
                ));
                self.clear_selection();
                self.send(sink, Command::ListThoughts(filter));
            }
            "stats" => {
                let days = match rest {
                    "" | "30d" => Some(30),
                    "7d" => Some(7),
                    "all" | "0" => None,
                    other => {
                        let clean = other.trim_end_matches('d');
                        match clean.parse::<u32>() {
                            Ok(0) => None,
                            Ok(n) => Some(n),
                            Err(_) => {
                                self.log_error("Usage: /thoughts stats [7d|30d|all|<days>]");
                                return;
                            }
                        }
                    }
                };
                let scope_label = match days {
                    Some(d) => format!("last {d}d"),
                    None => "all time".to_owned(),
                };
                let filter = ListThoughtsFilter {
                    days,
                    limit: 50,
                    ..Default::default()
                };
                self.thoughts_view = Some(ThoughtsViewState::new_stats(
                    scope_label,
                    filter,
                    self.thoughts_config.retention_days,
                ));
                self.clear_selection();
                self.send(
                    sink,
                    Command::ThoughtStats {
                        workspace: None,
                        days,
                    },
                );
            }
            "retention" => {
                if rest.is_empty() {
                    let cur = if self.thoughts_config.retention_days == 0 {
                        "unlimited".into()
                    } else {
                        format!("{} days", self.thoughts_config.retention_days)
                    };
                    self.log(&format!(
                        "Raw CoT retention: {cur}. Usage: /thoughts retention <1..=3650|unlimited>"
                    ));
                    return;
                }
                let days = if rest.eq_ignore_ascii_case("unlimited") || rest == "0" {
                    0
                } else {
                    match rest.trim_end_matches('d').parse::<u32>() {
                        Ok(n) if (1..=3650).contains(&n) => n,
                        _ => {
                            self.log_error(
                                "Usage: /thoughts retention <1..=3650|unlimited> (stats are always kept)",
                            );
                            return;
                        }
                    }
                };
                self.thoughts_config.retention_days = days;
                if let Some(prefs) = self.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                let label = if days == 0 {
                    "unlimited (auto-prune disabled)".into()
                } else {
                    format!("{days} day(s)")
                };
                self.log(&format!(
                    "Raw CoT retention set to {label}. Quantitative stats remain permanently."
                ));
            }
            "display" => {
                if rest.is_empty() {
                    self.log(&format!(
                        "Thoughts display mode: {}. Usage: /thoughts display minimal|preview|expanded|off",
                        self.thoughts_config.display.as_str()
                    ));
                    return;
                }
                let Some(mode) = ThoughtsDisplayMode::parse(rest) else {
                    self.log_error("Usage: /thoughts display minimal|preview|expanded|off");
                    return;
                };
                self.thoughts_config.display = mode;
                if let Some(prefs) = self.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                self.tool_blocks.bump_layout_rev();
                self.log(&format!("Thoughts display mode set to {}.", mode.as_str()));
            }
            "preview" => {
                let Ok(n) = rest.parse::<u8>() else {
                    self.log_error("Usage: /thoughts preview <2..=12>");
                    return;
                };
                if !(2..=12).contains(&n) {
                    self.log_error("Usage: /thoughts preview <2..=12>");
                    return;
                }
                self.thoughts_config.live_preview_lines = n;
                if let Some(prefs) = self.preferences.as_ref() {
                    let _ = prefs.set_thoughts_config(&self.thoughts_config);
                }
                self.tool_blocks.bump_layout_rev();
                self.log(&format!("Thoughts live preview lines set to {n}."));
            }
            "prune" => {
                let mut days: Option<u32> = None;
                let mut dry_run = false;
                for tok in rest.split_whitespace() {
                    if tok == "--dry-run" {
                        dry_run = true;
                    } else if let Ok(n) = tok.trim_end_matches('d').parse::<u32>() {
                        if n == 0 {
                            self.log_error("Usage: /thoughts prune [DAYS>=1] [--dry-run]");
                            return;
                        }
                        days = Some(n);
                    } else {
                        self.log_error("Usage: /thoughts prune [DAYS] [--dry-run]");
                        return;
                    }
                }
                self.log(if dry_run {
                    "Checking eligible raw CoT blocks…"
                } else {
                    "Pruning expired raw CoT blocks (stats preserved)…"
                });
                self.send(sink, Command::PruneThoughts { days, dry_run });
            }
            "config" => {
                let ret = if self.thoughts_config.retention_days == 0 {
                    "unlimited".into()
                } else {
                    format!("{}d", self.thoughts_config.retention_days)
                };
                self.log(&format!(
                    "Thoughts config: display={} · preview_lines={} · retention={} · /temp=stats-only",
                    self.thoughts_config.display.as_str(),
                    self.thoughts_config.live_preview_lines,
                    ret
                ));
            }
            _ => {
                self.log_error(
                    "Usage: /thoughts [all | search <q> | stats [7d|30d|all] | retention <N|unlimited> | display <minimal|preview|expanded|off> | preview <2..=12> | prune [DAYS] [--dry-run] | config]",
                );
            }
        }
    }
}
