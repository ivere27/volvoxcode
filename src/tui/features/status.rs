//! Runtime diagnostics, quota, cache, and stateful browser control commands:
//! `/status`, `/usage`, `/cache`, `/browser`.
use super::CommandSpec;
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        alerts::AlertLevel,
        debug_log::DebugLogger,
        dirty::DirtyFlags,
        markdown::Face,
        reducer::{Activity, EffectSink, State},
        worker::{Command, RpcTag},
    },
};

pub(super) const SPEC_STATUS: CommandSpec = CommandSpec {
    name: "/status",
    aliases: &[],
    summary: "Runtime health, clients, jobs, browser connection, model and workspace",
    subcommands: &[],
    run: run_status,
};

pub(super) const SPEC_USAGE: CommandSpec = CommandSpec {
    name: "/usage",
    aliases: &[],
    summary: "Check provider usage (/usage [full|all]); default updates status bar & toast",
    subcommands: &["full", "all"],
    run: run_usage,
};

pub(super) const SPEC_CACHE: CommandSpec = CommandSpec {
    name: "/cache",
    aliases: &[],
    summary: "Storage usage and cleanup; /cache prune [DAYS] [--dry-run] (default: 7)",
    subcommands: &["stats", "prune"],
    run: run_cache,
};

pub(super) const SPEC_BROWSER: CommandSpec = CommandSpec {
    name: "/browser",
    aliases: &[],
    summary: "Control external web pages: open, snapshot, screenshot, click, fill, tabs, close; /browser help",
    subcommands: &[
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
        "view",
        "hide",
        "handoff",
        "hand-back",
        "close",
        "reset",
        "help",
    ],
    run: run_browser,
};

fn run_status(state: &mut State, _arg: &str, sink: &mut dyn EffectSink) -> bool {
    state.log_status(sink);
    false
}

fn run_usage(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let mode = arg.trim().to_ascii_lowercase();
    if mode == "all" {
        let seq = state.next_usage_seq_with_mode(true);
        if state.turn.active.is_none() && state.turn.pending.is_none() {
            state.activity = Activity::Loading;
        }
        state.log("Checking usage across all connected providers…");
        state.send(sink, Command::FetchAllUsage { seq });
        return false;
    }

    let full_transcript = match mode.as_str() {
        "" => false,
        "full" => true,
        _ => {
            state.log("Usage: /usage [full|all]");
            return false;
        }
    };

    if !state.has_provider() {
        if full_transcript {
            state.log_no_provider_guide(false);
        } else {
            state.push_alert(
                AlertLevel::Warning,
                "usage",
                "No provider configured. Run /provider to configure.",
            );
        }
    } else if state.is_api_provider(state.provider_id()) {
        let seq = state.next_usage_seq_with_mode(full_transcript);
        if state.turn.active.is_none() && state.turn.pending.is_none() {
            state.activity = Activity::Loading;
        }
        if full_transcript {
            state.log("Checking provider usage…");
        } else {
            state.dirty |= DirtyFlags::FOOTER;
        }
        let account_id = state.session.options.account.clone();
        state.send(
            sink,
            Command::rpc_usage(
                RpcTag::Usage {
                    account_id: account_id.clone(),
                    seq,
                    full_transcript,
                },
                RpcRequest::GetAccountUsage(pb::AccountRef { account_id }),
            ),
        );
    } else if state.turn.clearing_web_history
        || state.turn.deleting_conversation.is_some()
        || state.login_in_progress()
    {
        if full_transcript {
            state.log("Finish sign-in or cleanup before checking web account usage.");
        } else {
            state.push_alert(
                AlertLevel::Warning,
                "usage",
                "Finish sign-in or cleanup before checking web account usage.",
            );
        }
    } else {
        let seq = state.next_usage_seq_with_mode(full_transcript);
        if state.turn.active.is_none() && state.turn.pending.is_none() {
            state.activity = Activity::Loading;
        }
        if full_transcript {
            state.log("Checking web account usage limits…");
        } else {
            state.dirty |= DirtyFlags::FOOTER;
        }
        let account_id = state.session.options.account.clone();
        state.send(
            sink,
            Command::rpc_usage(
                RpcTag::Usage {
                    account_id: account_id.clone(),
                    seq,
                    full_transcript,
                },
                RpcRequest::GetAccountUsage(pb::AccountRef { account_id }),
            ),
        );
    }
    false
}

fn run_cache(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    match crate::store::cache::Options::parse(&arg.split_whitespace().collect::<Vec<_>>()) {
        Ok(options) => {
            if let Err(error) = options.validate() {
                state.log_error(&format!("Cache: {error}"));
            } else {
                state.log(if options.prune && !options.dry_run {
                    "Cleaning eligible cache files…"
                } else {
                    "Checking cache storage…"
                });
                state.send(
                    sink,
                    Command::rpc_concurrent(
                        RpcTag::Cache(options),
                        RpcRequest::ManageCache(pb::CacheRequest {
                            days: options.days,
                            prune: options.prune,
                            dry_run: options.dry_run,
                        }),
                    ),
                );
            }
        }
        Err(error) => state.log_error(&format!("Usage: /{error}")),
    }
    false
}

fn run_browser(state: &mut State, arg: &str, sink: &mut dyn EffectSink) -> bool {
    let parsed = crate::browser_control::terminal::parse(arg);
    match parsed {
        Ok(args) if args["action"] == "help" => state.log(crate::browser_control::HELP),
        Ok(args)
            if state.busy()
                && !matches!(
                    args["action"].as_str(),
                    Some("view" | "hide" | "handoff" | "hand_back")
                ) =>
        {
            state.log("Interrupt the current task before controlling the browser session.")
        }
        Ok(args) => {
            let concurrent = matches!(
                args["action"].as_str(),
                Some("view" | "hide" | "handoff" | "hand_back")
            );
            let session =
                crate::browser_control::workspace_session(&state.session.options.workspace);
            match crate::browser_control::request(&args, &state.session.options.account, &session) {
                Ok(request) => {
                    let cmd = if concurrent {
                        Command::rpc_concurrent(
                            RpcTag::BrowserControl,
                            RpcRequest::BrowserControl(request),
                        )
                    } else {
                        Command::rpc(RpcTag::BrowserControl, RpcRequest::BrowserControl(request))
                    };
                    state.send(sink, cmd);
                }
                Err(error) => state.log(&error),
            }
        }
        Err(error) => state.log(&error),
    }
    false
}

impl State {
    pub(in crate::tui) fn log_status(&mut self, sink: &mut dyn EffectSink) {
        self.log_heading("Status");
        let model = self.model_label().to_owned();
        let thinking = self.thinking_label().to_owned();
        let theme_name = self.theme.name.to_owned();
        let workspace = self.session.options.workspace.display().to_string();
        let account_display = self.account_display_label();
        let account = if account_display == self.session.options.account {
            self.session.options.account.clone()
        } else {
            format!("{account_display} ({})", self.session.options.account)
        };
        let conversation = self
            .session
            .conversation_id
            .as_deref()
            .unwrap_or("new")
            .to_owned();
        let active_turn = self.turn.active.clone();
        let policy = self.session.options.effective_policy();
        let pace = self
            .session
            .options
            .pace
            .unwrap_or_else(|| crate::gemini::load_human_pace(None));
        let mode_text = if !self.session.options.agent {
            "Chat (direct conversation, no tools)".to_owned()
        } else if self.session.options.yolo {
            "Agent (--yolo · UNRESTRICTED, bypass-all)".to_owned()
        } else {
            format!("Agent ({})", policy.summary())
        };
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Mode",
            &mode_text,
            if self.session.options.agent {
                Face::HIGHLIGHT_BOLD
            } else {
                Face::ACCENT
            },
        );
        let temp_text = if self.session.options.temporary {
            "on (anonymous · no server chat history saved)".to_owned()
        } else {
            "off (normal · saved on provider server)".to_owned()
        };
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Temp chat",
            &temp_text,
            if self.session.options.temporary {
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
        let in_c = self.turn.in_chars.to_string();
        let out_c = self.turn.out_chars.to_string();
        if self.turn.in_tokens > 0 || self.turn.out_tokens > 0 {
            let in_t = self.turn.in_tokens.to_string();
            let out_t = self.turn.out_tokens.to_string();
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
        let status_usage = self.daemon.status.as_ref().and_then(|s| s.usage.as_ref());
        let reused = status_usage
            .map(|u| u.reused_turns.to_string())
            .unwrap_or_else(|| "null".into());
        let submitted = status_usage
            .map(|u| u.submitted_chars.to_string())
            .unwrap_or_else(|| "null".into());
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
        self.send(
            sink,
            Command::rpc(RpcTag::StatusReport, RpcRequest::GetStatus(pb::Empty {})),
        );
        let account_id = self.session.options.account.clone();
        self.send(
            sink,
            Command::rpc(
                RpcTag::WebHistoryStatus {
                    account_id: account_id.clone(),
                    announce: true,
                    report_error: true,
                },
                RpcRequest::GetWebHistoryCleanup(pb::AccountRef { account_id }),
            ),
        );
    }
}
