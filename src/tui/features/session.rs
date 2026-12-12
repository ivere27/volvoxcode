//! Session lifecycle commands: `/help`, `/copy`, `/new`, `/clear`, `/exit` (`/quit`),
//! plus keyboard shortcuts catalog (`SHORTCUT_SECTIONS`).
use super::{CommandSpec, REGISTRY};
use crate::tui::reducer::{Activity, EffectSink, State};

pub(in crate::tui) struct ShortcutSection {
    pub title: &'static str,
    pub subtitle: Option<&'static str>,
    pub highlight_key: bool,
    pub items: &'static [(&'static str, &'static str)],
}

pub(in crate::tui) const SHORTCUT_SECTIONS: &[ShortcutSection] = &[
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
            ("!", "Toggle alerts panel (empty input)"),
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

pub(in crate::tui) const SHORTCUT_QUICK_COMMANDS: ShortcutSection = ShortcutSection {
    title: "Quick Commands",
    subtitle: Some("/help for full list"),
    highlight_key: false,
    items: &[
        ("/mode /model", "Switch mode, model, /temp, /permissions"),
        ("/resume /new", "Reopen, /clear, or /copy last reply"),
        ("/inspector", "Layout, /thoughts, /status, /usage, /theme"),
    ],
};

pub(super) const SPEC_HELP: CommandSpec = CommandSpec {
    name: "/help",
    aliases: &[],
    summary: "Keyboard shortcuts and commands",
    subcommands: &[],
    run: run_help,
};

pub(super) const SPEC_COPY: CommandSpec = CommandSpec {
    name: "/copy",
    aliases: &[],
    summary: "Copy the last assistant response, including Markdown",
    subcommands: &[],
    run: run_copy,
};

pub(super) const SPEC_NEW: CommandSpec = CommandSpec {
    name: "/new",
    aliases: &[],
    summary: "Start a fresh conversation",
    subcommands: &[],
    run: run_new,
};

pub(super) const SPEC_CLEAR: CommandSpec = CommandSpec {
    name: "/clear",
    aliases: &[],
    summary: "Clear the screen and start fresh",
    subcommands: &[],
    run: run_clear,
};

pub(super) const SPEC_EXIT: CommandSpec = CommandSpec {
    name: "/exit",
    aliases: &["/quit"],
    summary: "Exit and stop this application's running work",
    subcommands: &[],
    run: run_exit,
};

fn run_help(state: &mut State, _arg: &str, _sink: &mut dyn EffectSink) -> bool {
    state.log_help();
    false
}

fn run_copy(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    if arg.is_empty() {
        state.copy_last_response(sink);
    } else {
        state.log("Usage: /copy");
    }
    false
}

fn run_new(state: &mut State, _arg: &str, _sink: &mut dyn EffectSink) -> bool {
    start_fresh_conversation(state, false);
    false
}

fn run_clear(state: &mut State, _arg: &str, _sink: &mut dyn EffectSink) -> bool {
    start_fresh_conversation(state, true);
    false
}

fn run_exit(state: &mut State, _arg: &str, _sink: &mut dyn EffectSink) -> bool {
    if state.turn.pending.is_none() {
        return true;
    }
    state.session.exit_requested = true;
    state.log("Finishing submission before stopping…");
    false
}

fn start_fresh_conversation(state: &mut State, clear_screen: bool) {
    if state.busy() {
        state.log("Interrupt with Esc before starting a new conversation.");
        return;
    }
    state.session.conversation_id = None;
    state.session.conversation_temporary = None;
    state.reset_temporary_to_preference();
    state.composer.files.clear();
    state.activity = Activity::Idle;
    state.reset_conversation_state();
    if clear_screen {
        state.transcript.clear();
        state.tool_blocks.clear();
    } else {
        state.seal_active_tool_block(true);
    }
    state.log("New conversation. Saved conversations are available in /resume.");
}

impl State {
    pub(in crate::tui) fn log_help(&mut self) {
        self.log_heading("Commands");
        for spec in REGISTRY {
            self.log_command(&format!("{:<14}", spec.name), spec.summary);
        }
        self.log_heading("Input & Shortcuts");
        for section in SHORTCUT_SECTIONS {
            for (key, description) in section.items {
                self.log_shortcut(&format!("{key:<15}"), description);
            }
        }
        self.log("Character counts are measured; exact Gemini token usage is unavailable.");
    }
}
