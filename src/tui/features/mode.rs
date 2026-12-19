//! Mode, temporary chat, pace, debug verbosity, and editable prompts commands.
use super::CommandSpec;
use crate::tui::{
    debug_log::DebugLogger,
    markdown::Face,
    reducer::{EffectSink, State},
    ui::{
        overlay::Overlay,
        simple_menu::{PickerAction, SimpleMenu, SimpleMenuItem},
    },
    worker::Command,
};

pub(super) const SPEC_MODE: CommandSpec = CommandSpec {
    name: "/mode",
    aliases: &[],
    summary: "Switch between Chat mode (default), Agent mode (Y/N review), and --yolo",
    subcommands: &["chat", "agent", "yolo"],
    run: run_mode,
};

pub(super) const SPEC_TEMP: CommandSpec = CommandSpec {
    name: "/temp",
    aliases: &[],
    summary: "Toggle anonymous temporary chat (no history saved on server; persisted)",
    subcommands: &["on", "off"],
    run: run_temp,
};

pub(super) const SPEC_PACE: CommandSpec = CommandSpec {
    name: "/pace",
    aliases: &[],
    summary: "Set anti-bot humanization pace (/pace fast|low|high|os)",
    subcommands: &["fast", "low", "high", "os"],
    run: run_pace,
};

pub(super) const SPEC_PROMPTS: CommandSpec = CommandSpec {
    name: "/prompts",
    aliases: &[],
    summary: "Show or initialize editable prompt/tool description files and AGENTS.md",
    subcommands: &["status", "init"],
    run: run_prompts,
};

pub(super) const SPEC_SNIPPETS: CommandSpec = CommandSpec {
    name: "/snippets",
    aliases: &[],
    summary: "List, reload, create, edit, or delete reusable # snippets",
    subcommands: &["list", "reload", "new", "edit", "delete"],
    run: run_snippets,
};

pub(super) const SPEC_DEBUG: CommandSpec = CommandSpec {
    name: "/debug",
    aliases: &[],
    summary: "Set debug verbosity level (/debug 0|1|2 or /debug off|info|trace)",
    subcommands: &["off", "info", "trace"],
    run: run_debug,
};

fn run_mode(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    match arg {
        "" => {
            let current = if !state.session.options.agent {
                "chat"
            } else if state.session.options.yolo {
                "agent (--yolo)"
            } else {
                "agent"
            };
            let selected = if !state.session.options.agent {
                0
            } else if state.session.options.yolo {
                2
            } else {
                1
            };
            state.overlay = Some(Overlay::Picker(SimpleMenu::new(
                format!("Mode · current: {current}"),
                vec![
                    SimpleMenuItem {
                        label: "Chat · direct conversation (no tools, minimal tokens)".into(),
                        value: PickerAction::Mode {
                            agent: false,
                            yolo: false,
                        },
                    },
                    SimpleMenuItem {
                        label: "Agent · coding tools with Y/N review (respects /permissions)"
                            .into(),
                        value: PickerAction::Mode {
                            agent: true,
                            yolo: false,
                        },
                    },
                    SimpleMenuItem {
                        label: "Agent (--yolo) · all file, shell & sub-agent tools allowed".into(),
                        value: PickerAction::Mode {
                            agent: true,
                            yolo: true,
                        },
                    },
                ],
                selected,
            )));
        }
        "chat" | "normal" | "off" => state.set_agent_mode(false, false, sink),
        "agent" | "on" => state.set_agent_mode(true, false, sink),
        "yolo" => state.set_agent_mode(true, true, sink),
        _ => state.log("Usage: /mode [chat|agent|yolo]"),
    }
    false
}

fn run_temp(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    match arg {
        "" => {
            let current = if state.session.options.temporary {
                "on (anonymous)"
            } else {
                "off (normal)"
            };
            state.overlay = Some(Overlay::Picker(SimpleMenu::new(
                format!("Temp chat · current: {current}"),
                vec![
                    SimpleMenuItem {
                        label: "Normal · save conversations on provider server".into(),
                        value: PickerAction::Temporary(false),
                    },
                    SimpleMenuItem {
                        label: "Temp (anonymous) · no history saved on server (persisted)".into(),
                        value: PickerAction::Temporary(true),
                    },
                ],
                usize::from(state.session.options.temporary),
            )));
        }
        "on" | "temp" | "temporary" | "anon" | "anonymous" | "true" | "1" => {
            state.set_temporary(true)
        }
        "off" | "normal" | "saved" | "false" | "0" => state.set_temporary(false),
        _ => state.log("Usage: /temp [on|off]"),
    }
    false
}

fn run_pace(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    use crate::gemini::HumanPace;
    if arg.is_empty() {
        let current = state
            .session
            .options
            .pace
            .unwrap_or_else(|| crate::gemini::load_human_pace(None));
        state.overlay = Some(Overlay::Picker(SimpleMenu::new(
            format!("Humanization pace · current: {}", current.as_str()),
            vec![
                SimpleMenuItem {
                    label: HumanPace::Fast.description().into(),
                    value: PickerAction::Pace(HumanPace::Fast),
                },
                SimpleMenuItem {
                    label: HumanPace::Low.description().into(),
                    value: PickerAction::Pace(HumanPace::Low),
                },
                SimpleMenuItem {
                    label: HumanPace::High.description().into(),
                    value: PickerAction::Pace(HumanPace::High),
                },
                SimpleMenuItem {
                    label: HumanPace::Os.description().into(),
                    value: PickerAction::Pace(HumanPace::Os),
                },
            ],
            match current {
                HumanPace::Fast => 0,
                HumanPace::Low => 1,
                HumanPace::High => 2,
                HumanPace::Os => 3,
            },
        )));
    } else if let Some(pace) = HumanPace::parse(arg) {
        state.apply_pace(pace, sink);
    } else {
        state.log("Usage: /pace [fast|low|high|os]");
    }
    false
}

fn run_prompts(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    match arg {
        "" | "status" => {
            let status =
                crate::agent::inspect_prompt_status(None, Some(&state.session.options.workspace));
            state.log_heading("Agent Prompts & Instructions");
            state.log_kv(
                "· ",
                Face::ACCENT,
                "Prompts dir",
                &status.prompts_dir.display().to_string(),
                Face::TEXT,
            );
            state.log_kv(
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
            state.log_kv(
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
            state.log_kv(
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
                state.log("  No AGENTS.md instruction files currently loaded.");
            } else {
                for path in status.instruction_files {
                    state.log_kv(
                        "· ",
                        Face::ACCENT,
                        "AGENTS.md",
                        &path.display().to_string(),
                        Face::HIGHLIGHT,
                    );
                }
            }
            state.log("Use `/prompts init` to write default system.md, tools.toml, and subagent.md templates.");
        }
        "init" => {
            let registry = crate::tools::ToolRegistry::coding_defaults();
            match crate::agent::init_prompt_files(None, &registry) {
                Ok((dir, created)) => {
                    if created.is_empty() {
                        state.log(&format!(
                            "Prompt template files already exist in {}; nothing overwritten.",
                            dir.display()
                        ));
                    } else {
                        state.log(&format!(
                            "Created editable prompt files in {}: {}",
                            dir.display(),
                            created.join(", ")
                        ));
                    }
                }
                Err(e) => {
                    state.log_error(&format!("Could not initialize prompt files: {e}"));
                }
            }
        }
        _ => state.log("Usage: /prompts [status|init]"),
    }
    false
}

fn run_snippets(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    let workspace = state.session.options.workspace.clone();
    let next_gen = state
        .composer
        .hash
        .catalog
        .as_ref()
        .map_or(1, |c| c.generation.saturating_add(1));
    let mut parts = arg.splitn(2, char::is_whitespace);
    let sub = parts.next().unwrap_or("").trim();
    let rest = parts.next().unwrap_or("").trim();
    match sub {
        "" | "list" => {
            let catalog = crate::tui::skills::load_catalog(&workspace, next_gen);
            state.composer.hash.catalog = Some(catalog.clone());
            if catalog.entries.is_empty() {
                state.log("No snippets or skills found.");
            } else {
                state.log_heading("Snippets & Skills");
                for e in &catalog.entries {
                    state.log(&format!(
                        "#[{}] [{} / {}] {}",
                        e.name,
                        e.kind.label(),
                        e.source.label(),
                        e.summary
                    ));
                }
            }
        }
        "reload" => {
            let catalog = crate::tui::skills::load_catalog(&workspace, next_gen);
            let count = catalog.entries.len();
            state.composer.hash.catalog = Some(catalog);
            state.log(&format!(
                "Reloaded {} snippet/skill entries (gen {}).",
                count, next_gen
            ));
        }
        "new" => {
            let name = if rest.is_empty() { "snippet" } else { rest };
            let overlay =
                crate::tui::snippet_editor::SnippetEditorOverlay::new_snippet(workspace, name);
            state.overlay = Some(Overlay::SnippetEditor(Box::new(overlay)));
            state.dirty |=
                crate::tui::dirty::DirtyFlags::OVERLAY | crate::tui::dirty::DirtyFlags::HINT;
        }
        "edit" => {
            if rest.is_empty() {
                state.log("Usage: /snippets edit <name>");
                return false;
            }
            let catalog = state
                .composer
                .hash
                .catalog
                .get_or_insert_with(|| crate::tui::skills::load_catalog(&workspace, 1));
            let Some(entry) = catalog.find(rest).cloned() else {
                state.log_error(&format!("Unknown entry: {rest}"));
                return false;
            };
            if entry.kind == crate::tui::skills::EntryKind::Skill {
                state.log(&format!(
                    "Skill '{}' is read-only; override via workspace SKILL.md ({}).",
                    entry.name,
                    entry.path.display()
                ));
                return false;
            }
            let overlay =
                crate::tui::snippet_editor::SnippetEditorOverlay::edit_snippet(workspace, &entry);
            state.overlay = Some(Overlay::SnippetEditor(Box::new(overlay)));
            state.dirty |=
                crate::tui::dirty::DirtyFlags::OVERLAY | crate::tui::dirty::DirtyFlags::HINT;
        }
        "delete" => {
            if rest.is_empty() {
                state.log("Usage: /snippets delete <name>");
                return false;
            }
            let catalog = state
                .composer
                .hash
                .catalog
                .get_or_insert_with(|| crate::tui::skills::load_catalog(&workspace, 1));
            let Some(entry) = catalog.find(rest).cloned() else {
                state.log_error(&format!("Unknown entry: {rest}"));
                return false;
            };
            if entry.kind == crate::tui::skills::EntryKind::Skill {
                state.log_error(&format!(
                    "Cannot delete Skill '{}' via /snippets delete.",
                    entry.name
                ));
                return false;
            }
            match crate::tui::skills::delete_snippet(&workspace, entry.source, &entry.name) {
                Ok(path) => {
                    state.composer.hash.catalog =
                        Some(crate::tui::skills::load_catalog(&workspace, next_gen));
                    state.log(&format!("Deleted snippet: {}", path.display()));
                }
                Err(e) => state.log_error(&e),
            }
        }
        _ => state.log("Usage: /snippets [list|reload|new <name>|edit <name>|delete <name>]"),
    }
    false
}

fn run_debug(state: &mut State, arg: &str, _sink: &mut dyn EffectSink) -> bool {
    if arg.is_empty() {
        state.overlay = Some(Overlay::Picker(SimpleMenu::new(
            format!(
                "Debug level · current: {} ({})",
                state.debug.level,
                DebugLogger::label(state.debug.level)
            ),
            vec![
                SimpleMenuItem {
                    label: "0 · off (normal compact output)".into(),
                    value: PickerAction::Debug(0),
                },
                SimpleMenuItem {
                    label: "1 · info (live phases, browser steps, tool timings)".into(),
                    value: PickerAction::Debug(1),
                },
                SimpleMenuItem {
                    label: "2 · trace (full tool args, output snippets, IDs)".into(),
                    value: PickerAction::Debug(2),
                },
            ],
            usize::from(state.debug.level.min(2)),
        )));
    } else if let Some(level) = DebugLogger::parse_level(arg) {
        state.set_debug_level(level);
    } else {
        state.log("Usage: /debug [0|1|2|off|info|trace]");
    }
    false
}

impl State {
    pub(in crate::tui) fn apply_pace(
        &mut self,
        pace: crate::gemini::HumanPace,
        sink: &mut dyn EffectSink,
    ) {
        self.session.options.pace = Some(pace);
        crate::gemini::set_human_pace(None, pace);
        self.send(sink, Command::Pace(pace));
        self.log(&format!("Humanization pace set to {}", pace.description()));
    }

    pub(in crate::tui) fn saved_temporary_preference(&self) -> bool {
        self.session
            .preferences
            .as_ref()
            .is_some_and(|prefs| prefs.temporary())
    }

    pub(in crate::tui) fn reset_temporary_to_preference(&mut self) {
        if !self.session.options.overrides.contains("temporary") {
            self.session.options.temporary = self.saved_temporary_preference();
        }
    }

    fn restore_standard_agent_permissions(&mut self, reset_if_unsaved: bool) {
        if let Some(data) = &self.session.preferences {
            if let Some(saved_policy) = data.execution_policy() {
                self.session.options.no_shell =
                    !saved_policy.has_pack(crate::core::model::PACK_SHELL);
                self.session.options.policy = saved_policy;
                return;
            }
        }
        if reset_if_unsaved {
            let rules = self.session.options.policy.approval.shell_rules.clone();
            let mut def = crate::agent::sandbox::ExecutionPolicy::default_coding();
            def.approval.shell_rules = rules;
            self.session.options.policy = def;
            self.session.options.no_shell = false;
        }
    }

    pub(in crate::tui) fn set_agent_mode(
        &mut self,
        agent: bool,
        yolo: bool,
        sink: &mut dyn EffectSink,
    ) {
        let previous = self.policy_snapshot();
        let was_yolo = self.session.options.yolo;
        let was_yolo_state = was_yolo || self.session.yolo_toggle_armed;
        self.session.options.overrides.insert("agent".into());
        self.session.options.agent = agent;
        self.session.options.yolo = agent && yolo;
        if !agent {
            if was_yolo && !self.session.yolo_toggle_armed {
                self.restore_standard_agent_permissions(true);
            }
            // Chat mode applies from the next turn; do not clobber an active agent run.
            if self.turn.active.is_none() {
                self.sync_active_session_policy(
                    previous,
                    crate::tui::worker::PolicyRollbackDisk::None,
                    sink,
                );
            }
            self.log("Mode set to Chat: direct conversation without tools for the next turn.");
        } else if yolo {
            self.session.yolo_toggle_armed = true;
            self.session.options.overrides.insert("no_shell".into());
            self.session.options.no_shell = false;
            self.sync_active_session_policy(
                previous,
                crate::tui::worker::PolicyRollbackDisk::None,
                sink,
            );
            if self.turn.active.is_some() {
                self.log(
                    "Mode set to Agent (--yolo): UNRESTRICTED sandbox & bypass-all approvals applied to the active turn.",
                );
            } else {
                self.log(
                    "Mode set to Agent (--yolo): UNRESTRICTED sandbox & bypass-all approvals for the next turn.",
                );
            }
        } else {
            self.session.yolo_toggle_armed = false;
            if was_yolo_state {
                self.restore_standard_agent_permissions(true);
            }
            self.sync_active_session_policy(
                previous,
                crate::tui::worker::PolicyRollbackDisk::None,
                sink,
            );
            self.log(&format!(
                "Mode set to Agent ({}).",
                self.session.options.effective_policy().summary()
            ));
        }
    }

    pub(in crate::tui) fn toggle_agent_mode(&mut self, sink: &mut dyn EffectSink) {
        let previous = self.policy_snapshot();
        self.session.options.overrides.insert("agent".into());
        if self.session.options.agent {
            let was_unarmed_yolo = self.session.options.yolo && !self.session.yolo_toggle_armed;
            self.session.options.agent = false;
            self.session.options.yolo = false;
            if was_unarmed_yolo {
                self.restore_standard_agent_permissions(true);
            }
        } else {
            self.session.options.agent = true;
            self.session.options.yolo = self.session.yolo_toggle_armed;
            if self.session.options.yolo {
                self.session.options.overrides.insert("no_shell".into());
                self.session.options.no_shell = false;
            }
        }
        // Chat mode applies from the next turn; only live-sync when agent mode is active or idle.
        if self.session.options.agent || self.turn.active.is_none() {
            self.sync_active_session_policy(
                previous,
                crate::tui::worker::PolicyRollbackDisk::None,
                sink,
            );
        }
    }

    pub(in crate::tui) fn set_temporary(&mut self, temporary: bool) {
        self.session.options.temporary = temporary;
        let mut save_error = None;
        let persisted = if let Some(data) = &self.session.preferences {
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
        if persisted || self.session.preferences.is_none() || !temporary {
            self.session.options.overrides.remove("temporary");
        } else {
            self.session.options.overrides.insert("temporary".into());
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
            if (self.session.conversation_id.is_some() || self.turn.active.is_some())
                && self.session.conversation_temporary != Some(true)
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
            if self.session.conversation_temporary == Some(true)
                && self.turn.active.is_none()
                && self.session.conversation_id.is_some()
            {
                self.session.conversation_id = None;
                self.session.conversation_temporary = None;
                self.log("  Detached from the temporary conversation; the next turn starts a fresh normal conversation.");
            } else if self.session.conversation_temporary == Some(true)
                && self.turn.active.is_some()
            {
                self.log("  Current temporary turn continues; the next turn starts a fresh normal conversation.");
            }
        }
    }
}
