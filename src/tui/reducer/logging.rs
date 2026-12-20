use super::State;
use crate::{
    rpc::pb,
    tui::{
        debug_log::DebugLogger,
        markdown::Face,
        transcript::{inline_notice_parts, Entry},
    },
};
use std::path::PathBuf;

impl State {
    fn max_transcript_bytes(&self) -> usize {
        if self.debug.level >= 2 {
            1024 * 1024
        } else {
            128 * 1024
        }
    }

    pub(in crate::tui) fn seal_active_tool_block(&mut self, cancel_incomplete: bool) {
        if let Some((block_id, plain)) = self
            .tool_blocks
            .seal_active_block(self.layout.inspector.after_turn, cancel_incomplete)
        {
            self.push_entry_raw(&plain, Entry::ToolBlock(block_id));
        }
    }

    pub(in crate::tui) fn push_entry_raw(&mut self, plain: &str, entry: Entry) {
        let max_bytes = self.max_transcript_bytes();
        let evicted = self.transcript.push(plain, entry, max_bytes);
        if !evicted.is_empty() {
            self.tool_blocks.remove_blocks(&evicted);
        }
    }

    pub(in crate::tui) fn push_entry(&mut self, plain: &str, entry: Entry) {
        // Ordering invariant: seal any active tool block immediately before pushing
        // any non-tool entry so prose, prompts, and summaries stay in chronological order.
        if !matches!(entry, Entry::ToolBlock(_)) {
            self.seal_active_tool_block(false);
        }
        self.push_entry_raw(plain, entry);
    }

    pub(in crate::tui) fn log(&mut self, text: &str) {
        self.push_entry(text, Entry::Notice(text.into()));
    }

    pub(in crate::tui) fn log_markdown(&mut self, text: &str) {
        if self.debug.level > 0 {
            self.write_debug_log("assistant_markdown", text.trim_start_matches('\n'));
        }
        self.push_entry(text, Entry::Markdown(text.into()));
    }

    pub(in crate::tui) fn log_heading(&mut self, text: &str) {
        self.push_entry(text, Entry::Heading(text.into()));
    }

    pub(in crate::tui) fn log_command(&mut self, key: &str, description: &str) {
        let plain = format!("{key} {description}");
        self.push_entry(
            &plain,
            Entry::Command {
                key: key.into(),
                description: format!(" {description}"),
                highlight_key: false,
            },
        );
    }

    pub(in crate::tui) fn log_shortcut(&mut self, key: &str, description: &str) {
        let plain = format!("{key} {description}");
        self.push_entry(
            &plain,
            Entry::Command {
                key: key.into(),
                description: format!(" {description}"),
                highlight_key: true,
            },
        );
    }

    pub(in crate::tui) fn log_spans(&mut self, plain: &str, parts: Vec<(String, Face)>) {
        self.push_entry(plain, Entry::Spans(parts));
    }

    pub(in crate::tui) fn format_workspace_home(workspace: &std::path::Path) -> String {
        if let Some(home) = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
            .map(PathBuf::from)
        {
            if let Ok(rel) = workspace.strip_prefix(&home) {
                return if rel.as_os_str().is_empty() {
                    "~".into()
                } else {
                    format!("~/{}", rel.display())
                };
            }
        }
        workspace.display().to_string()
    }

    pub(in crate::tui) fn log_startup_banner(&mut self) {
        let notice = crate::tui::notices::pick_startup_notice();
        self.log_startup_banner_with_notice(notice.as_ref());
    }

    pub(in crate::tui) fn log_startup_banner_with_notice(
        &mut self,
        notice: Option<&crate::tui::notices::NoticeEntry>,
    ) {
        let version = crate::build_info::display_version();
        let commit = crate::build_info::commit_head();
        let version_label = crate::build_info::format_tui_title(&version, commit.as_deref());
        let has_provider = self.has_provider();
        let account_label = if has_provider {
            format!(
                "{} · {}",
                self.provider_name(),
                self.account_display_label()
            )
        } else {
            "No provider configured".into()
        };
        let account_face = if has_provider {
            Face::MUTED
        } else {
            Face::DANGER_BOLD
        };
        let model_label = if has_provider {
            format!("{} ({})", self.model_label(), self.thinking_label())
        } else {
            "Run /provider to add a provider".into()
        };
        let model_face = if has_provider {
            Face::TEXT
        } else {
            Face::MUTED
        };
        let workspace_label = Self::format_workspace_home(&self.session.options.workspace);

        let mut info0 = vec![(format!("volvoxcode {version}"), Face::BOLD)];
        if let Some(head) = commit {
            info0.push((format!(" ({head})"), Face::MUTED));
        }
        let info_rows: [(String, Vec<(String, Face)>); 4] = [
            (version_label, info0),
            (account_label.clone(), vec![(account_label, account_face)]),
            (model_label.clone(), vec![(model_label, model_face)]),
            (
                workspace_label.clone(),
                vec![(workspace_label, Face::MUTED)],
            ),
        ];

        let total_rows = crate::tui::logo::LOGO_ROWS.len().max(info_rows.len());
        let empty_logo_pad = " ".repeat(crate::tui::logo::LOGO_WIDTH);

        self.log_spans("", Vec::new());
        for idx in 0..total_rows {
            let mut spans = vec![("   ".into(), Face::TEXT)];
            if let Some(logo_row) = crate::tui::logo::LOGO_ROWS.get(idx) {
                for seg in *logo_row {
                    let face = match (seg.style.rgb, seg.style.bold) {
                        (Some((r, g, b)), true) => Face::rgb_bold(r, g, b),
                        (Some((r, g, b)), false) => Face::rgb(r, g, b),
                        (None, true) => Face::BOLD,
                        (None, false) => Face::TEXT,
                    };
                    spans.push((seg.text.into(), face));
                }
            } else {
                spans.push((empty_logo_pad.clone(), Face::TEXT));
            }
            if let Some((plain, info_spans)) = info_rows.get(idx) {
                spans.push(("     ".into(), Face::TEXT));
                spans.extend(info_spans.iter().cloned());
                self.log_spans(plain, spans);
            } else {
                self.log_spans("", spans);
            }
        }
        if !has_provider {
            self.log_spans("", Vec::new());
            self.log_no_provider_guide(false);
        } else if let Some(entry) = notice {
            let lines = crate::tui::notices::format_notice_lines(entry);
            if !lines.is_empty() {
                self.log_spans("", Vec::new());
                for line in lines {
                    self.log_spans(&line.plain, line.spans);
                }
            }
        }
        self.log_spans("", Vec::new());
    }

    pub(in crate::tui) fn log_kv(
        &mut self,
        prefix: &str,
        prefix_face: Face,
        key: &str,
        value: &str,
        value_face: Face,
    ) {
        let plain = format!("{key}: {value}");
        let mut parts = Vec::new();
        if !prefix.is_empty() {
            parts.push((prefix.to_owned(), prefix_face));
        }
        parts.push((format!("{key}: "), Face::MUTED));
        parts.push((value.to_owned(), value_face));
        self.log_spans(&plain, parts);
    }

    pub(in crate::tui) fn log_prompt_with_literals(
        &mut self,
        text: &str,
        literal_ranges: Vec<std::ops::Range<usize>>,
    ) {
        if self.debug.level > 0 {
            self.write_debug_log("user_prompt", text);
        }
        self.push_entry(
            &format!("\n› {text}"),
            Entry::Prompt {
                text: format!("\n{text}"),
                literal_ranges,
            },
        );
    }

    pub(in crate::tui) fn log_error(&mut self, text: &str) {
        if self.debug.level > 0 {
            self.write_debug_log("error", text);
        }
        self.push_entry(text, Entry::Error(text.into()));
    }

    pub(in crate::tui) fn log_warning(&mut self, text: &str) {
        if self.debug.level > 0 {
            self.write_debug_log("warning", text);
        }
        let plain = format!("  Warning: {text}");
        self.log_spans(
            &plain,
            vec![
                ("  Warning: ".into(), Face::HEADING),
                (text.to_owned(), Face::MUTED),
            ],
        );
    }

    pub(in crate::tui) fn log_hint(&mut self, text: &str) {
        if self.debug.level > 0 {
            self.write_debug_log("info", text);
        }
        let plain = format!("  Hint: {text}");
        self.log_spans(
            &plain,
            vec![
                ("  Hint: ".into(), Face::ACCENT),
                (text.to_owned(), Face::MUTED),
            ],
        );
    }

    pub(in crate::tui) fn write_debug_log(&mut self, tag: &str, body: &str) {
        if let Some(err) = self.debug.write(
            self.turn.started,
            &self.session.options.workspace,
            &self.session.options.account,
            tag,
            body,
        ) {
            self.push_entry_raw(&err, Entry::Error(err.clone()));
        }
    }

    pub(in crate::tui) fn log_debug(&mut self, tag: &str, detail: &str) {
        self.write_debug_log(tag, detail);
        let plain = format!("  ⚙ [{tag}] {detail}");
        self.push_entry_raw(
            &plain,
            Entry::Spans(vec![
                ("  ⚙ ".into(), Face::ACCENT),
                (format!("[{tag}] "), Face::ACCENT),
                (detail.to_owned(), Face::MUTED),
            ]),
        );
    }

    pub(in crate::tui) fn log_debug_block(&mut self, tag: &str, header: &str, body: &str) {
        if header.is_empty() {
            self.write_debug_log(tag, body);
        } else {
            self.write_debug_log(tag, &format!("{header}\n{body}"));
        }
        let mut parts = vec![
            ("  ⚙ ".into(), Face::ACCENT),
            (format!("[{tag}] "), Face::ACCENT),
        ];
        if !header.is_empty() {
            parts.push((header.to_owned(), Face::MUTED));
        }
        for line in body.split('\n') {
            parts.push(("\n  │ ".into(), Face::MUTED));
            if !line.is_empty() {
                parts.push((line.to_owned(), Face::TEXT));
            }
        }
        let plain = if header.is_empty() {
            format!("  ⚙ [{tag}]\n{body}")
        } else {
            format!("  ⚙ [{tag}] {header}\n{body}")
        };
        self.push_entry_raw(&plain, Entry::Spans(parts));
    }

    pub(in crate::tui) fn set_debug_level(&mut self, level: u8) {
        let level = level.min(2);
        self.debug.level = level;
        if let Some(data) = &self.session.preferences {
            if let Err(e) = data.set_debug_level(level) {
                self.log_error(&format!("Debug setting could not be saved: {e}"));
            }
        }
        let closed_path = if level == 0 {
            self.debug.close(self.turn.started)
        } else {
            if let Some(err) = self.debug.ensure_file(
                &self.session.options.workspace,
                &self.session.options.account,
            ) {
                self.push_entry(&err, Entry::Error(err.clone()));
            }
            self.write_debug_log(
                "debug_level",
                &format!("changed to {level} ({})", DebugLogger::label(level)),
            );
            None
        };
        let label = DebugLogger::label(level);
        let plain = format!("Debug level: {level} ({label})");
        self.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                ("Debug level: ".into(), Face::MUTED),
                (format!("{level} ({label})"), Face::HIGHLIGHT_BOLD),
            ],
        );
        if level > 0 {
            if let Some(path) = &self.debug.path {
                let p = path.display().to_string();
                self.log_kv("· ", Face::ACCENT, "Debug log", &p, Face::MUTED);
            }
        } else if let Some(path) = closed_path {
            let p = path.display().to_string();
            self.log_kv("· ", Face::ACCENT, "Debug log saved", &p, Face::MUTED);
        }
    }

    pub(in crate::tui) fn init_debug_session(&mut self) {
        if self.debug.level == 0 {
            return;
        }
        if let Some(err) = self.debug.ensure_file(
            &self.session.options.workspace,
            &self.session.options.account,
        ) {
            self.push_entry(&err, Entry::Error(err.clone()));
        }
        let label = DebugLogger::label(self.debug.level);
        let path_str = self
            .debug
            .path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let plain = if path_str.is_empty() {
            format!("Debug level: {} ({label})", self.debug.level)
        } else {
            format!(
                "Debug level: {} ({label}) · Debug log: {path_str}",
                self.debug.level
            )
        };
        let mut parts = vec![
            ("· ".into(), Face::ACCENT),
            ("Debug level: ".into(), Face::MUTED),
            (
                format!("{} ({label})", self.debug.level),
                Face::HIGHLIGHT_BOLD,
            ),
        ];
        if !path_str.is_empty() {
            parts.push((" · Debug log: ".into(), Face::MUTED));
            parts.push((path_str, Face::MUTED));
        }
        self.log_spans(&plain, parts);
    }

    pub(in crate::tui) fn log_daemon_rows(&mut self, details: &str) {
        for line in details.lines() {
            if let Some(rest) = line.strip_prefix("Local daemon: ") {
                let face = if rest == "responding" {
                    Face::HIGHLIGHT_BOLD
                } else {
                    Face::DANGER_BOLD
                };
                self.log_kv("  ", Face::MUTED, "Local daemon", rest, face);
            } else if let Some(rest) = line.strip_prefix("Daemon: ") {
                if let Some((loc, status)) = rest.rsplit_once(" · ") {
                    let sface = if status == "connected" {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::DANGER_BOLD
                    };
                    self.log_spans(
                        line,
                        vec![
                            ("  Daemon: ".into(), Face::MUTED),
                            (loc.into(), Face::TEXT),
                            (" · ".into(), Face::MUTED),
                            (status.into(), sface),
                        ],
                    );
                    continue;
                }
                self.log_kv("  ", Face::MUTED, "Daemon", rest, Face::DANGER_BOLD);
            } else if let Some(rest) = line.strip_prefix("Runtime: ") {
                let face = if rest == "local" {
                    Face::HIGHLIGHT
                } else {
                    Face::DANGER_BOLD
                };
                self.log_kv("  ", Face::MUTED, "Runtime", rest, face);
            } else if let Some(rest) = line.strip_prefix("Daemon transport: ") {
                self.log_kv("  ", Face::MUTED, "Daemon transport", rest, Face::ACCENT);
            } else if let Some(rest) = line.strip_prefix("Connection error: ") {
                self.log_kv(
                    "  ",
                    Face::MUTED,
                    "Connection error",
                    rest,
                    Face::DANGER_BOLD,
                );
            } else {
                let mut parts = vec![("  ".into(), Face::MUTED)];
                parts.extend(inline_notice_parts(line, Face::MUTED));
                self.log_spans(line, parts);
            }
        }
    }

    pub(in crate::tui) fn log_status_rows(&mut self, primary: bool, text: &str) {
        let prefix = if primary { "· " } else { "  " };
        let prefix_face = if primary { Face::ACCENT } else { Face::MUTED };
        for line in text.lines() {
            if let Some((key, value)) = line.split_once(": ") {
                let value_face = if key.contains("issue") {
                    Face::DANGER
                } else if primary {
                    Face::ACCENT
                } else {
                    Face::TEXT
                };
                self.log_kv(prefix, prefix_face, key, value, value_face);
            } else {
                self.push_entry(
                    line,
                    Entry::StatusRow {
                        primary,
                        text: line.into(),
                    },
                );
            }
        }
    }

    pub(in crate::tui) fn log_no_provider_guide(&mut self, draft_kept: bool) {
        let headline = "No provider configured";
        let badge = if draft_kept { " · Draft kept" } else { "" };
        self.log_spans(
            &format!("! {headline}{badge}"),
            vec![
                ("! ".into(), Face::DANGER_BOLD),
                (headline.into(), Face::DANGER_BOLD),
                (badge.into(), Face::HIGHLIGHT_BOLD),
            ],
        );
        self.log_spans(
            "  Run /provider to add an API provider or sign in to a web provider.",
            vec![
                ("  Run ".into(), Face::TEXT),
                ("/provider".into(), Face::ACCENT_BOLD),
                (
                    " to add an API provider or sign in to a web provider.".into(),
                    Face::TEXT,
                ),
            ],
        );
        if !draft_kept {
            self.log_spans(
                "  Type /help for all commands and shortcuts.",
                vec![
                    ("  Type ".into(), Face::MUTED),
                    ("/help".into(), Face::ACCENT),
                    (" for all commands and shortcuts.".into(), Face::MUTED),
                ],
            );
        }
    }

    pub(in crate::tui) fn log_human_action_guide(
        &mut self,
        auth_required: bool,
        headless: Option<bool>,
        draft_kept: bool,
    ) {
        let sign_in_target = if self.provider_id() == crate::provider::DEFAULT_PROVIDER_ID {
            "Google".to_owned()
        } else {
            self.provider_name().to_owned()
        };
        let headline = if auth_required {
            format!("{sign_in_target} sign-in required")
        } else {
            "Human verification (CAPTCHA) required".into()
        };
        let badge = if draft_kept {
            " · Draft kept"
        } else {
            " · Account paused"
        };
        self.log_spans(
            &format!("! {headline}{badge}"),
            vec![
                ("! ".into(), Face::DANGER_BOLD),
                (headline, Face::DANGER_BOLD),
                (badge.into(), Face::HIGHLIGHT_BOLD),
            ],
        );
        if auth_required {
            if headless == Some(false) {
                let step_plain = format!(
                    "  1. Visible browser window stays open — sign in to {sign_in_target} (or run /account login)."
                );
                let step_prefix = format!(
                    "Visible browser window stays open — sign in to {sign_in_target} (or run "
                );
                self.log_spans(
                    &step_plain,
                    vec![
                        ("  1. ".into(), Face::HIGHLIGHT_BOLD),
                        (step_prefix, Face::TEXT),
                        ("/account login".into(), Face::ACCENT_BOLD),
                        (").".into(), Face::TEXT),
                    ],
                );
            } else {
                self.log_spans(
                    "  1. Run /account login to choose a web provider and sign in (or /account view).",
                    vec![
                        ("  1. ".into(), Face::HIGHLIGHT_BOLD),
                        ("Run ".into(), Face::TEXT),
                        ("/account login".into(), Face::ACCENT_BOLD),
                        (" to choose a web provider and sign in (or ".into(), Face::TEXT),
                        ("/account view".into(), Face::ACCENT_BOLD),
                        (").".into(), Face::TEXT),
                    ],
                );
            }
            self.log_spans(
                "  2. Model choices load automatically after sign-in (or run /account refresh).",
                vec![
                    ("  2. ".into(), Face::HIGHLIGHT_BOLD),
                    (
                        "Model choices load automatically after sign-in (or run ".into(),
                        Face::TEXT,
                    ),
                    ("/account refresh".into(), Face::ACCENT_BOLD),
                    (").".into(), Face::TEXT),
                ],
            );
        } else {
            if headless == Some(false) {
                self.log_spans(
                    "  1. Visible browser window stays open — complete the verification / CAPTCHA yourself.",
                    vec![
                        ("  1. ".into(), Face::HIGHLIGHT_BOLD),
                        (
                            "Visible browser window stays open — complete the verification / CAPTCHA yourself."
                                .into(),
                            Face::TEXT,
                        ),
                    ],
                );
            } else {
                self.log_spans(
                    "  1. Run /account view to open the session browser and solve the CAPTCHA.",
                    vec![
                        ("  1. ".into(), Face::HIGHLIGHT_BOLD),
                        ("Run ".into(), Face::TEXT),
                        ("/account view".into(), Face::ACCENT_BOLD),
                        (
                            " to open the session browser and solve the CAPTCHA.".into(),
                            Face::TEXT,
                        ),
                    ],
                );
            }
            self.log_spans(
                "  2. Run /account refresh to verify and resume (use /account hide when done).",
                vec![
                    ("  2. ".into(), Face::HIGHLIGHT_BOLD),
                    ("Run ".into(), Face::TEXT),
                    ("/account refresh".into(), Face::ACCENT_BOLD),
                    (" to verify and resume (use ".into(), Face::TEXT),
                    ("/account hide".into(), Face::ACCENT_BOLD),
                    (" when done).".into(), Face::TEXT),
                ],
            );
            self.log_spans(
                "  3. Send your prompt again or run /resume — interrupted requests are never retried automatically.",
                vec![
                    ("  3. ".into(), Face::HIGHLIGHT_BOLD),
                    ("Send your prompt again or run ".into(), Face::TEXT),
                    ("/resume".into(), Face::ACCENT_BOLD),
                    (" — interrupted requests are ".into(), Face::MUTED),
                    ("never retried automatically".into(), Face::DANGER),
                    (".".into(), Face::MUTED),
                ],
            );
        }
    }

    pub(in crate::tui) fn log_account_session(&mut self, session: &pb::AccountSessionStatus) {
        let account_id = (!session.account_id.is_empty()).then_some(session.account_id.as_str());
        let provider_id = (!session.provider_id.is_empty()).then_some(session.provider_id.as_str());
        let heading_target = match (account_id, provider_id) {
            (Some(a), Some(p)) if a != p => format!("{a} ({p})"),
            (Some(a), _) => a.to_owned(),
            (None, Some(p)) => p.to_owned(),
            (None, None) => String::new(),
        };
        self.log_heading(&format!("Account session · {heading_target}"));
        let conn_state = if session.connected {
            "connected"
        } else {
            "disconnected"
        };
        let browser_label = session
            .browser
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("unavailable");
        self.log_spans(
            &format!("Connection: {conn_state} · {browser_label}"),
            vec![
                ("· ".into(), Face::ACCENT),
                ("Connection: ".into(), Face::MUTED),
                (
                    conn_state.into(),
                    if session.connected {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::DANGER_BOLD
                    },
                ),
                (" · ".into(), Face::MUTED),
                (browser_label.into(), Face::ACCENT),
            ],
        );
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Active in Chrome",
            if session.active_in_browser {
                "yes"
            } else {
                "no"
            },
            if session.active_in_browser {
                Face::HIGHLIGHT_BOLD
            } else {
                Face::MUTED
            },
        );
        let acct_state = self
            .account()
            .map(|a| a.state.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown".into());
        self.log_kv(
            "· ",
            Face::ACCENT,
            "Account state",
            &acct_state,
            match acct_state.as_str() {
                "ready" => Face::HIGHLIGHT_BOLD,
                "awaiting_human" | "auth_required" => Face::DANGER_BOLD,
                _ => Face::ACCENT,
            },
        );
        let view_mode = pb::AccountViewMode::try_from(session.view_mode).ok();
        let mode_label = match view_mode {
            Some(pb::AccountViewMode::Hidden) => "hidden (background)",
            Some(pb::AccountViewMode::Visible) => "visible (window open)",
            _ => "not running (starts hidden)",
        };
        self.log_kv(
            "  ",
            Face::MUTED,
            "View",
            mode_label,
            match view_mode {
                Some(pb::AccountViewMode::Visible) => Face::ACCENT_BOLD,
                Some(pb::AccountViewMode::Hidden) => Face::HIGHLIGHT_BOLD,
                _ => Face::MUTED,
            },
        );
        self.log_kv("  ", Face::MUTED, "Endpoint", &session.endpoint, Face::TEXT);
        let profile_dir = if !session.user_data_dir.is_empty() {
            session.user_data_dir.as_str()
        } else {
            session.profile_directory.as_deref().unwrap_or("")
        };
        self.log_kv("  ", Face::MUTED, "Profile", profile_dir, Face::TEXT);
        let profile_matches = session
            .profile_matches
            .map(|b| b.to_string())
            .unwrap_or_else(|| "null".into());
        self.log_kv(
            "  ",
            Face::MUTED,
            "Profile match",
            &profile_matches,
            match session.profile_matches {
                Some(true) => Face::HIGHLIGHT_BOLD,
                Some(false) => Face::DANGER_BOLD,
                None => Face::MUTED,
            },
        );
        let last_verified = session
            .last_verified_sign_in
            .map(|b| b.to_string())
            .unwrap_or_else(|| "null".into());
        let checked_at = session
            .checked_at
            .map(|ts| ts.to_string())
            .unwrap_or_else(|| "null".into());
        self.log_kv(
            "  ",
            Face::MUTED,
            "Last verified sign-in",
            &format!("{last_verified} (checked at {checked_at} ms UTC)"),
            Face::MUTED,
        );
        self.log_kv(
            "  ",
            Face::MUTED,
            "Owned sessions",
            &session.owned_sessions.to_string(),
            Face::ACCENT,
        );
        self.log(
            "  The endpoint and profile above belong to the Chrome host, which may be remote.",
        );
        self.log_spans(
            "/account view: open view · /account hide: hide · /account refresh: verify · /account login: sign in",
            vec![
                ("· ".into(), Face::ACCENT),
                ("/account view".into(), Face::ACCENT_BOLD),
                (": open view · ".into(), Face::MUTED),
                ("/account hide".into(), Face::ACCENT_BOLD),
                (": hide · ".into(), Face::MUTED),
                ("/account refresh".into(), Face::ACCENT_BOLD),
                (": verify · ".into(), Face::MUTED),
                ("/account login".into(), Face::ACCENT_BOLD),
                (": sign in".into(), Face::MUTED),
            ],
        );
        if session
            .login
            .as_ref()
            .is_some_and(|l| matches!(l.state.as_str(), "waiting" | "refreshing"))
        {
            self.log("Complete sign-in on the Chrome host. Model choices will load automatically.");
        } else if matches!(acct_state.as_str(), "awaiting_human" | "auth_required") {
            let auth_required = acct_state == "auth_required";
            let headless = match view_mode {
                Some(pb::AccountViewMode::Hidden) => Some(true),
                Some(pb::AccountViewMode::Visible) => Some(false),
                _ => None,
            };
            self.log_human_action_guide(auth_required, headless, false);
        }
    }
}
