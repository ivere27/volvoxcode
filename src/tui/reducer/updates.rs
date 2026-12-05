use super::State;
use crate::tui::{
    commands::{Choice, Menu, Selection},
    markdown::Face,
    thoughts_view::ThoughtsViewMode,
    transcript::{clip, Entry},
    usage,
    worker::Update,
};
use serde_json::{json, Value};
use std::time::Instant;

fn local_year_month_day(epoch_secs: i64) -> Option<(i32, u32, u32)> {
    #[cfg(unix)]
    {
        let raw = libc::time_t::try_from(epoch_secs).ok()?;
        let mut tm = std::mem::MaybeUninit::<libc::tm>::zeroed();
        let ptr = unsafe { libc::localtime_r(&raw, tm.as_mut_ptr()) };
        if ptr.is_null() {
            return None;
        }
        let tm = unsafe { tm.assume_init() };
        Some((
            tm.tm_year + 1900,
            u32::try_from(tm.tm_mon + 1).ok()?,
            u32::try_from(tm.tm_mday).ok()?,
        ))
    }
    #[cfg(not(unix))]
    {
        let days = epoch_secs.div_euclid(86_400) + 719_468;
        let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
        let doe = (days - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = (y + if m <= 2 { 1 } else { 0 }) as i32;
        Some((year, m as u32, d as u32))
    }
}

fn format_resume_time(ts: i64, now_ms: i64) -> String {
    if ts <= 0 {
        return String::new();
    }
    let ts_ms = if ts > 10_000_000_000 { ts } else { ts * 1000 };
    let elapsed_secs = now_ms.saturating_sub(ts_ms) / 1000;
    if elapsed_secs < 60 {
        return "now".into();
    }
    if elapsed_secs < 3_600 {
        return format!("{}m ago", elapsed_secs / 60);
    }
    if elapsed_secs < 86_400 {
        return format!("{}h ago", elapsed_secs / 3_600);
    }
    let ts_secs = ts_ms / 1000;
    let now_secs = now_ms / 1000;
    if let (Some((ty, tm, td)), Some((ny, _, _))) = (
        local_year_month_day(ts_secs),
        local_year_month_day(now_secs),
    ) {
        if ty == ny {
            format!("{tm:02}/{td:02}")
        } else {
            format!("{ty:04}-{tm:02}-{td:02}")
        }
    } else {
        format!("{}d ago", elapsed_secs / 86_400)
    }
}

impl State {
    pub(in crate::tui) fn load(&mut self, conversation: crate::domain::ConversationRecord) {
        let Some(latest) = conversation.latest_turn() else {
            return;
        };
        // Clone options and reset `temporary` to the saved preference (unless overridden by
        // `--temp` or an unpersisted `/temp on`) before inheriting from the resumed job.
        // Applying only on success prevents partial mutation on error and avoids leaking
        // temporary state when consecutively `/resume`-ing `[temp]` -> normal conversations.
        let mut next_options = self.options.clone();
        if !next_options.overrides.contains("temporary") {
            next_options.temporary = self.saved_temporary_preference();
        }
        let was_temporary = next_options.temporary;
        if let Err(e) = next_options.inherit(&latest.request) {
            self.error(&e.to_string());
            return;
        }
        let conv_id = conversation.summary.id.clone();
        let latest_id = latest.id.clone();
        let is_temp = conversation.summary.is_temporary();
        let turn_count = conversation.turns.len();
        self.options = next_options;
        self.conversation_id = Some(conv_id.clone());
        self.conversation_temporary = Some(is_temp);
        self.reset_conversation_state();
        self.transcript.clear();
        self.tool_blocks.clear();
        self.highlights.clear();
        let state_str = conversation.summary.state.as_str();
        let state_face = match state_str {
            "completed" | "ready" => Face::HIGHLIGHT_BOLD,
            "failed" | "cancelled" | "outcome_unknown" | "awaiting_human" => Face::DANGER_BOLD,
            _ => Face::ACCENT,
        };
        let turns_label = if turn_count == 1 {
            "1 turn".to_owned()
        } else {
            format!("{turn_count} turns")
        };
        let plain_resumed = if is_temp {
            format!("Resumed {conv_id} [temp] · {state_str} · {turns_label}")
        } else {
            format!("Resumed {conv_id} · {state_str} · {turns_label}")
        };
        let mut resumed_spans = vec![
            ("· ".into(), Face::ACCENT),
            (format!("Resumed {conv_id}"), Face::ACCENT_BOLD),
        ];
        if is_temp {
            resumed_spans.push((" ".into(), Face::MUTED));
            resumed_spans.push(("[temp]".into(), Face::CODE_BOLD));
        }
        resumed_spans.push((" · ".into(), Face::MUTED));
        resumed_spans.push((state_str.into(), state_face));
        resumed_spans.push((" · ".into(), Face::MUTED));
        resumed_spans.push((turns_label, Face::MUTED));
        self.log_spans(&plain_resumed, resumed_spans);
        for turn in &conversation.turns {
            let task = turn.request.task.as_str();
            self.push_entry(&format!("› {task}"), Entry::Prompt(task.into()));
            if let Some(result) = &turn.result {
                if !result.steps.is_empty() {
                    if let Some((block_id, plain)) = self.tool_blocks.build_from_turn_steps(
                        &result.steps,
                        result.inspector_pruned,
                        self.layout.inspector.after_turn,
                        self.layout.inspector.follow,
                    ) {
                        self.push_entry_raw(&plain, Entry::ToolBlock(block_id));
                    }
                }
                if !result.final_response.is_empty() {
                    self.log_markdown(&result.final_response);
                    self.copy_response = result.final_response.clone();
                }
                if !result.files_changed.is_empty()
                    || (turn.state != "completed" && !turn.is_active())
                {
                    let changed = result.files_changed.len();
                    let files_label = format!("{changed} file(s) changed");
                    let turn_face = if turn.state == "completed" {
                        Face::HIGHLIGHT_BOLD
                    } else {
                        Face::DANGER_BOLD
                    };
                    self.log_spans(
                        &format!("  {} · {files_label}", turn.state),
                        vec![
                            ("  ".into(), Face::MUTED),
                            (turn.state.clone(), turn_face),
                            (" · ".into(), Face::MUTED),
                            (
                                files_label,
                                if changed > 0 {
                                    Face::HIGHLIGHT_BOLD
                                } else {
                                    Face::MUTED
                                },
                            ),
                        ],
                    );
                }
            } else if !matches!(turn.state.as_str(), "completed" | "ready")
                && !turn.is_active()
                && turn.error.is_none()
            {
                self.log_spans(
                    &format!("  {}", turn.state),
                    vec![
                        ("  ".into(), Face::MUTED),
                        (turn.state.clone(), Face::DANGER_BOLD),
                    ],
                );
            }
            if let Some(error) = &turn.error {
                self.log_error(&format!("! {error}"));
            }
        }
        self.load_history();
        if latest.is_active() {
            self.active = Some(latest_id);
            self.phase = "running".into();
            self.started = Instant::now();
        } else {
            self.phase = "ready".into();
            self.active = None;
            self.log("Send a follow-up to continue. Previous actions will not be replayed automatically.");
        }
        if self.options.temporary && self.conversation_temporary == Some(false) {
            self.log("  Temp chat remains ON: next turn starts a new temporary chat with local context instead of continuing the server chat (use /temp off to continue on server).");
        } else if !was_temporary && self.options.temporary && is_temp {
            self.log("  Temp chat turned ON for this resumed temporary conversation (no server history; /new returns to saved normal mode).");
        }
        self.warn_if_temporary_unsupported();
    }

    pub(in crate::tui) fn update(&mut self, update: Update) -> bool {
        match update {
            Update::Status(status) => return self.apply_status(status),
            Update::StatusReport(status) => {
                match status {
                    Some(status) => {
                        self.apply_status(status);
                    }
                    None => {
                        self.update(Update::StatusDisconnected);
                    }
                }
                let details = self.runtime_details();
                self.log_daemon_rows(&details);
                let browser = self.daemon_details();
                self.log_daemon_rows(&browser);
                if let Some(cleanup) = self.chat_cleanup_details() {
                    self.log_status_rows(false, &cleanup);
                }
            }
            Update::Providers(status, target) => {
                if self.active.is_none() {
                    self.phase = "ready".into();
                }
                self.apply_status(status);
                match target {
                    Some(arg) => self.apply_provider_arg(&arg, None),
                    None => self.open_providers(),
                }
            }
            Update::ProviderTested {
                provider_id,
                ok,
                latency_ms,
                models,
                detail,
            } => self.handle_provider_tested(provider_id, ok, latency_ms, models, detail),
            Update::ProviderRemoved {
                provider_id,
                status,
            } => self.handle_provider_removed(provider_id, status),
            Update::ProviderCandidateProbed {
                seq,
                ok,
                latency_ms,
                models,
                detail,
                corrected_url,
            } => {
                if let Some(form) = self.provider_form.as_mut() {
                    form.apply_probe_result(seq, ok, latency_ms, models, detail, corrected_url);
                }
            }
            Update::ProviderSaved {
                provider_id,
                warnings,
                status,
            } => self.handle_provider_saved(provider_id, warnings, status),
            Update::ProviderSaveError(err) => {
                if let Some(form) = self.provider_form.as_mut() {
                    form.saving = false;
                    form.validation_error = Some(err);
                } else {
                    self.log_error(&err);
                }
            }
            Update::Accounts(status, target) => {
                if self.active.is_none() {
                    self.phase = "ready".into();
                }
                self.apply_status(status);
                match target {
                    Some(arg) => self.apply_account_arg(&arg, None),
                    None => self.open_accounts(),
                }
            }
            Update::ActiveAccountSet { status, account_id } => {
                self.handle_active_account_set(status, account_id);
            }
            Update::AccountAdded {
                status,
                account_id,
                provider_id,
                provider_name,
                login_error,
            } => self.handle_account_added(
                status,
                account_id,
                provider_id,
                provider_name,
                login_error,
            ),
            Update::AccountRenamed {
                account_id,
                label,
                status,
            } => {
                if self.active.is_none() {
                    self.phase = "ready".into();
                }
                self.apply_status(status);
                match label.as_deref().filter(|s| !s.is_empty()) {
                    Some(l) => self.log(&format!("Renamed account '{account_id}' to '{l}'.")),
                    None => self.log(&format!("Cleared label for account '{account_id}'.")),
                }
            }
            Update::AccountRemoved { account_id, status } => {
                self.handle_account_removed(account_id, status);
            }
            Update::ProviderSetup {
                status,
                account_id,
                provider_id,
                provider_name,
                opened_login,
                login_error,
            } => self.handle_provider_setup(
                status,
                account_id,
                provider_id,
                provider_name,
                opened_login,
                login_error,
            ),
            Update::StatusDisconnected => return self.handle_status_disconnected(),
            Update::Accepted(count) => {
                self.pending = None;
                if count > 0 {
                    let tail = if self.provider_id() == crate::provider::DEFAULT_PROVIDER_ID {
                        " file(s) queued for native Gemini upload."
                    } else {
                        " file(s) queued for native web upload."
                    };
                    let plain = format!("  {count}{tail}");
                    self.log_spans(
                        &plain,
                        vec![
                            ("  ".into(), Face::MUTED),
                            (count.to_string(), Face::HIGHLIGHT_BOLD),
                            (tail.into(), Face::MUTED),
                        ],
                    );
                }
            }
            Update::Started {
                id,
                conversation_id,
            } => self.handle_started(id, conversation_id),
            Update::Error(error) => self.error(&error),
            Update::Loaded(conversation) => self.load(conversation),
            Update::RefreshResult {
                account_id,
                seq,
                kind,
                result,
            } => return self.handle_refresh_result(account_id, seq, kind, result),
            Update::ModelsCached {
                account_id,
                catalog,
            } => {
                self.cache_account_catalog(&account_id, &catalog);
                if self.options.account == account_id {
                    self.catalog = catalog;
                }
            }
            Update::LoginOpened(browser) => {
                if browser["login"].is_object() {
                    self.notice_login(browser["login"].clone());
                } else {
                    self.log("Sign-in browser opened. This browser host does not report automatic model setup; use /account refresh after signing in.");
                }
            }
            Update::LoginPicker(status) => {
                if self.active.is_none() {
                    self.phase = "ready".into();
                }
                self.apply_status(status);
                self.open_account_login_picker();
            }
            Update::UsageResult {
                account_id,
                seq,
                outcome,
            } => {
                let is_current =
                    self.active_usage_seq == Some(seq) && account_id == self.options.account;
                if !is_current {
                    return false;
                }
                self.active_usage_seq = None;
                match *outcome {
                    crate::tui::worker::UsageOutcome::Web(value) => {
                        return self.update(Update::WebUsage(value));
                    }
                    crate::tui::worker::UsageOutcome::Api(report) => {
                        return self.update(Update::ApiUsage(*report));
                    }
                    crate::tui::worker::UsageOutcome::Error(error) => {
                        return self.update(Update::WebUsageError(error));
                    }
                }
            }
            Update::WebUsage(value) => {
                self.finish_loading_if_idle();
                let display_label = (value["account_id"].as_str()
                    == Some(self.options.account.as_str()))
                .then(|| self.account_display_label());
                self.log_markdown(&usage::report_with_label(&value, display_label.as_deref()));
                self.web_usage = Some(value);
                self.web_usage_stale = false;
            }
            Update::WebUsageError(error) => {
                self.web_usage_stale = true;
                if self.active.is_none() && self.pending.is_none() {
                    self.error(&error);
                } else {
                    self.log_error(&format!("! {error}"));
                }
            }
            Update::ApiUsage(report) => {
                self.finish_loading_if_idle();
                let provider_name = self.provider_display_name(&report.provider_id).to_owned();
                let account_label = if report.account_id == self.options.account {
                    self.account_display_label()
                } else {
                    report.account_id.clone()
                };
                self.log_markdown(&usage::api_report(
                    &report,
                    &provider_name,
                    &account_label,
                    self.in_tokens,
                    self.out_tokens,
                    self.in_chars,
                    self.out_chars,
                ));
            }
            Update::AccountSession(session) => self.log_account_session(&session),
            Update::BrowserControl(text) => self.log(&text),
            Update::Cache(report, options) => {
                self.log(&crate::tui::cache::report(&report, options))
            }
            Update::CacheError(error) => self.log_error(&format!("Cache: {error}")),
            Update::Workspaces(workspaces) => self.handle_workspaces(workspaces),
            Update::UserQuestion {
                interaction_id,
                prompt,
            } => self.handle_user_question(interaction_id, prompt),
            Update::Conversations(conversations) => self.handle_conversations(conversations),
            Update::ConversationDeleted(id) => self.handle_conversation_deleted(id),
            Update::ConversationDeleteError(error) => {
                self.deleting_conversation = None;
                self.phase = "ready".into();
                let message = format!("Could not delete conversation: {error}");
                self.log_error(&message);
                self.resume_notice = Some(message);
            }
            Update::WebHistoryQueued(value) => {
                self.clearing_web_history = false;
                self.phase = "ready".into();
                self.notice_web_history(value, true);
            }
            Update::WebHistoryStatus(value, announce) => self.notice_web_history(value, announce),
            Update::WebHistoryError(error, submission) => {
                if submission {
                    self.clearing_web_history = false;
                    self.phase = "ready".into();
                }
                self.log_error(&format!(
                    "Could not {} {} history cleanup: {error}",
                    if submission { "queue" } else { "check" },
                    self.provider_name().trim_end_matches(" Web")
                ));
            }
            Update::Finished(job) => self.handle_finished(job),
            Update::Event(event) => self.handle_agent_event(event),
            Update::MentionMatches {
                id,
                query,
                matches,
                total,
            } => {
                return self
                    .mention
                    .as_mut()
                    .is_some_and(|mention| mention.apply_results(id, &query, matches, total));
            }
            Update::HighlightReady { key, doc } => {
                return self.highlights.apply_result(key, doc);
            }
            Update::ThoughtsList { items, total } => self.handle_thoughts_list(items, total),
            Update::ThoughtDetail(detail) => {
                if let Some(view) = self.thoughts_view.as_mut() {
                    view.detail = Some(detail);
                    view.detail_scroll = 0;
                }
            }
            Update::ThoughtStats(stats) => self.handle_thought_stats(stats),
            Update::ThoughtsPruned(res) => self.handle_thoughts_pruned(res),
        }
        true
    }

    fn fallback_to_remaining_account(&mut self) {
        let next = {
            let accounts = self.status["accounts"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            self.status["active_account_id"]
                .as_str()
                .and_then(|id| accounts.iter().find(|a| a["id"].as_str() == Some(id)))
                .or_else(|| accounts.first())
                .map(|next| {
                    (
                        next["id"].as_str().unwrap_or_default().to_owned(),
                        next["provider"].as_str().unwrap_or_default().to_owned(),
                    )
                })
        };
        if let Some((account_id, provider_id)) = next {
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            self.switch_provider(&account_id, &provider_id, &provider_name);
        } else {
            self.options.account.clear();
            self.options.provider = None;
            self.options.provider_name = None;
            self.catalog = Value::Null;
            self.log_no_provider_guide(false);
        }
    }

    fn handle_provider_tested(
        &mut self,
        provider_id: String,
        ok: bool,
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
    ) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
        if ok {
            self.log(&format!(
                "Provider '{provider_id}' OK ({latency_ms}ms, {} model(s): {}).",
                models.len(),
                if models.is_empty() {
                    detail
                } else {
                    models
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            ));
        } else {
            self.log_error(&format!("Provider '{provider_id}' test failed: {detail}"));
        }
    }

    fn handle_provider_removed(&mut self, provider_id: String, status: Value) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
        self.apply_status(status);
        self.log(&format!("Removed provider '{provider_id}'."));
        if self.has_provider() && self.account().is_none() {
            self.fallback_to_remaining_account();
        }
    }

    fn handle_provider_saved(&mut self, provider_id: String, warnings: Vec<String>, status: Value) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
        self.provider_form = None;
        self.apply_status(status);
        self.log(&format!(
            "Saved provider '{provider_id}'. Press Enter to switch or Esc to keep current."
        ));
        for w in warnings {
            self.log_warning(&w);
        }
        self.open_providers_focused(Some(&provider_id));
    }

    fn handle_active_account_set(&mut self, status: Value, account_id: String) {
        if self.active.is_none() && self.phase == "loading" {
            self.phase = "ready".into();
        }
        self.apply_status(status);
        if self.options.account != account_id {
            let provider_id = self.status["accounts"]
                .as_array()
                .and_then(|accts| accts.iter().find(|a| a["id"].as_str() == Some(&account_id)))
                .and_then(|a| a["provider"].as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID)
                .to_owned();
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            self.switch_provider(&account_id, &provider_id, &provider_name);
        }
    }

    fn handle_account_added(
        &mut self,
        status: Value,
        account_id: String,
        provider_id: String,
        provider_name: String,
        login_error: Option<String>,
    ) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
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
                .is_none_or(|a| a["login"]["state"].as_str().is_none() && a["signed_in"] != true)
        {
            self.log(&format!(
                "Ready to use {provider_name} in anonymous mode. If you use a free or paid account, run /account view to sign in, then /model refresh."
            ));
        }
    }

    fn handle_account_removed(&mut self, account_id: String, status: Value) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
        self.apply_status(status);
        self.log(&format!("Account '{account_id}' removed."));
        if self.options.account == account_id {
            self.fallback_to_remaining_account();
        }
    }

    fn handle_provider_setup(
        &mut self,
        status: Value,
        account_id: String,
        provider_id: String,
        provider_name: String,
        opened_login: bool,
        login_error: Option<String>,
    ) {
        if self.active.is_none() {
            self.phase = "ready".into();
        }
        self.apply_status(status);
        self.switch_provider(&account_id, &provider_id, &provider_name);
        if let Some(err) = login_error {
            self.log_error(&format!(
                "Account '{account_id}' created, but opening login failed: {err}"
            ));
        } else if !opened_login {
            self.log(&format!(
                "Ready to use {provider_name} in anonymous mode. If you use a free or paid account, run /account view to sign in, then /model refresh."
            ));
        } else if let Some(login) = self
            .account()
            .map(|a| a["login"].clone())
            .filter(|v| v.is_object())
        {
            self.notice_login(login);
        }
    }

    fn handle_status_disconnected(&mut self) -> bool {
        let was_disconnected = self.status_disconnected;
        let prev_rev = self.transcript.revision();
        let prev_conn = self.status["provider_connection"].clone();
        self.status_disconnected = true;
        let previous_connection = self.daemon_summary();
        if !self.status["provider_connection"].is_object() {
            self.status["provider_connection"] = json!({});
        }
        self.status["provider_connection"]["connected"] = json!(false);
        self.status["provider_connection"]["error"] =
            json!("Workspace status is unavailable; retrying");
        let connection = self.daemon_summary();
        if connection != previous_connection {
            self.log_daemon_rows(&connection);
        }
        !was_disconnected
            || self.transcript.revision() != prev_rev
            || self.status["provider_connection"] != prev_conn
    }

    fn handle_started(&mut self, id: String, conversation_id: String) {
        if self.debug.level >= 1 {
            self.log_debug("agent", &format!("started job {id} ({conversation_id})"));
        }
        self.active = Some(id);
        self.conversation_id = Some(conversation_id);
        if let Some(temp) = self.pending_temporary.take() {
            self.conversation_temporary = Some(temp);
        }
        self.phase = "running".into();
        self.reset_turn_metrics();
        self.last_response.clear();
        self.clear_in_flight_turn();
        self.started = Instant::now();
    }

    fn handle_refresh_result(
        &mut self,
        account_id: String,
        seq: u64,
        kind: crate::tui::worker::RefreshKind,
        result: std::result::Result<Value, String>,
    ) -> bool {
        let is_current = self
            .active_refresh
            .is_some_and(|(active_seq, _)| active_seq == seq)
            && account_id == self.options.account;
        if !is_current {
            // Drop stale/cancelled errors & account session logs; still silently cache a late catalog
            // under its originating account_id without touching the currently active account.
            if let (crate::tui::worker::RefreshKind::Models, Ok(capability)) = (kind, result) {
                self.cache_account_catalog(&account_id, &capability);
            }
            return false;
        }
        self.active_refresh = None;
        match (kind, result) {
            (crate::tui::worker::RefreshKind::Models, Ok(capability)) => {
                self.finish_loading_if_idle();
                self.cache_account_catalog(&account_id, &capability);
                self.catalog = capability;
                if self.catalog["models"].as_array().is_none_or(Vec::is_empty) {
                    self.log("No cached models. Run /model refresh to update.");
                } else {
                    if self.options.resume.is_some() {
                        self.log("If you signed in or changed plan during an active chat, run /new to start a fresh session.");
                    }
                    self.open_models();
                }
            }
            (crate::tui::worker::RefreshKind::AccountSession, Ok(session)) => {
                self.finish_loading_if_idle();
                self.log_account_session(&session);
            }
            (_, Err(error)) => self.error(&error),
        }
        true
    }

    fn handle_workspaces(&mut self, workspaces: Vec<crate::rpc::pb::Workspace>) {
        self.phase = "ready".into();
        let mut selected = 0usize;
        let current_root = self.options.workspace.to_string_lossy().into_owned();
        let choices: Vec<_> = workspaces
            .into_iter()
            .enumerate()
            .map(|(idx, ws)| {
                let is_current = self.active_workspace_id.as_deref().map_or_else(
                    || ws.root_path.as_deref() == Some(current_root.as_str()),
                    |id| id == ws.id,
                );
                if is_current {
                    selected = idx;
                }
                let marker = if is_current { "●" } else { " " };
                let kind = crate::core::model::workspace_kind_str(ws.kind);
                let loc = ws
                    .root_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .unwrap_or("(virtual)");
                Choice {
                    label: format!(
                        "{marker} [{kind}] {} · {} · {}",
                        ws.name,
                        ws.default_profile_id,
                        clip(loc, 48)
                    ),
                    value: Selection::Workspace {
                        id: ws.id,
                        name: ws.name,
                        root_path: ws.root_path,
                        profile_id: ws.default_profile_id,
                    },
                }
            })
            .collect();
        if choices.is_empty() {
            self.log("No workspaces found. Create one via `vxc workspace create`.");
        } else {
            self.menu = Some(Menu {
                title: "Switch workspace · Enter select · Esc cancel".into(),
                choices,
                selected,
            });
        }
    }

    fn handle_user_question(
        &mut self,
        interaction_id: String,
        prompt: crate::rpc::pb::UserQuestionPrompt,
    ) {
        let choices: Vec<_> = prompt
            .options
            .into_iter()
            .map(|opt| {
                let desc = if opt.description.trim().is_empty() {
                    String::new()
                } else {
                    format!(" — {}", clip(&opt.description, 56))
                };
                Choice {
                    label: format!("{}{desc}", opt.label),
                    value: Selection::UserQuestionOption {
                        interaction_id: interaction_id.clone(),
                        option_id: opt.id,
                        label: opt.label,
                    },
                }
            })
            .collect();
        if choices.is_empty() {
            self.log(&format!("Agent asks: {}", prompt.question));
        } else {
            self.menu = Some(Menu {
                title: format!("Question: {}", clip(&prompt.question, 72)),
                choices,
                selected: 0,
            });
        }
    }

    fn handle_conversations(&mut self, conversations: Vec<crate::domain::ConversationSummary>) {
        self.resume_notice = None;
        self.phase = "ready".into();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let choices: Vec<_> = conversations
            .into_iter()
            .take(30)
            .map(|c| {
                let temp = if c.is_temporary() { " [temp]" } else { "" };
                let ts = if c.updated_at > 0 {
                    c.updated_at
                } else {
                    c.created_at
                };
                let when = format_resume_time(ts, now_ms);
                let when_part = if when.is_empty() {
                    String::new()
                } else {
                    format!(" · {when}")
                };
                Choice {
                    label: format!(
                        "{}{} · {}t{} · {}",
                        c.state,
                        temp,
                        c.turn_count.max(1),
                        when_part,
                        clip(&c.title, 72)
                    ),
                    value: Selection::Resume(c.id),
                }
            })
            .collect();
        if choices.is_empty() {
            self.log("No saved conversations in this directory. Use /account clear-history to delete all web chats.");
        } else {
            self.menu = Some(Menu {
                title: "Resume conversation · d delete · D all web chats".into(),
                choices,
                selected: 0,
            });
        }
    }

    fn handle_conversation_deleted(&mut self, id: String) {
        self.deleting_conversation = None;
        self.phase = "ready".into();
        if self.conversation_id.as_deref() == Some(&id) {
            self.conversation_id = None;
            self.conversation_temporary = None;
            self.pending_temporary = None;
            self.reset_temporary_to_preference();
            self.active_model = None;
            self.reset_turn_metrics();
            self.last_response.clear();
            self.copy_response.clear();
        }
        if let Some(menu) = self.menu.as_mut() {
            menu.choices.retain(
                |choice| !matches!(&choice.value, Selection::Resume(value) if value == &id),
            );
            menu.selected = menu.selected.min(menu.choices.len().saturating_sub(1));
            if menu.choices.is_empty() {
                self.menu = None;
                self.log("No saved conversations in this directory.");
            }
        }
        let message = format!("Deleted saved conversation {id}. Web cleanup: /status.");
        self.log(&message);
        self.resume_notice = Some(message);
    }

    fn handle_thoughts_list(
        &mut self,
        items: Vec<crate::domain::ThoughtSummaryRecord>,
        total: u64,
    ) {
        if self.active.is_none() && self.phase == "loading" {
            self.phase = "ready".into();
        }
        if let Some(view) = self.thoughts_view.as_mut() {
            view.items = items;
            view.total = total;
            view.selected = 0;
            view.detail = None;
            view.detail_scroll = 0;
            view.narrow_show_detail = false;
        }
    }

    fn handle_thought_stats(&mut self, stats: crate::domain::ThoughtStatsRecord) {
        if self.active.is_none() && self.phase == "loading" {
            self.phase = "ready".into();
        }
        if let Some(view) = self.thoughts_view.as_mut() {
            view.stats = Some(stats);
            view.stats_scroll = 0;
            view.stats_selected_outlier = 0;
            view.mode = ThoughtsViewMode::Stats;
        } else {
            for line in crate::tui::thoughts_view::format_stats_plain(&stats) {
                self.log(&line);
            }
        }
    }

    fn handle_thoughts_pruned(&mut self, res: crate::domain::PruneThoughtsResultRecord) {
        if self.active.is_none() && self.phase == "loading" {
            self.phase = "ready".into();
        }
        let verb = if res.dry_run { "Would prune" } else { "Pruned" };
        let count = if res.dry_run {
            res.eligible_steps
        } else {
            res.pruned_steps
        };
        let ret = if res.effective_days == 0 {
            "unlimited".into()
        } else {
            format!("{}d", res.effective_days)
        };
        self.log(&format!(
            "{verb} raw CoT for {count} thought step(s) (~{} bytes; retention: {ret}). Quantitative stats preserved.",
            res.reclaimed_bytes
        ));
    }
}
