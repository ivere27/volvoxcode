use super::{Activity, EffectSink, State};
use crate::{
    rpc::{
        client::{RpcRequest, RpcResponse},
        codec, pb,
    },
    tui::{
        alerts::AlertLevel,
        dirty::DirtyFlags,
        markdown::Face,
        transcript::Entry,
        usage,
        worker::{Command, RpcTag, Update},
    },
};
use std::time::Instant;

impl State {
    pub(in crate::tui) fn load(&mut self, restored: crate::session_restore::RestoredSession) {
        let mut next_options = self.session.options.clone();
        if !next_options.overrides.contains("temporary") {
            next_options.temporary = self.saved_temporary_preference();
        }
        if !next_options.overrides.contains("policy") {
            if let Some(mut saved_pol) = self
                .session
                .preferences
                .as_ref()
                .and_then(|prefs| prefs.execution_policy())
            {
                if next_options.overrides.contains("no_shell") {
                    saved_pol.set_pack(crate::core::model::PACK_SHELL, !next_options.no_shell);
                }
                next_options.no_shell = !saved_pol.has_pack(crate::core::model::PACK_SHELL);
                next_options.policy = saved_pol;
            } else {
                let shell_rules = next_options.policy.approval.shell_rules.clone();
                let mut def = crate::agent::sandbox::ExecutionPolicy::default_coding();
                def.approval.shell_rules = shell_rules;
                if next_options.overrides.contains("no_shell") {
                    def.set_pack(crate::core::model::PACK_SHELL, !next_options.no_shell);
                }
                next_options.no_shell = !def.has_pack(crate::core::model::PACK_SHELL);
                next_options.policy = def;
            }
        }
        let was_temporary = next_options.temporary;
        if let Err(e) = next_options.inherit_session(&restored) {
            self.error(&e.to_string());
            return;
        }
        let conv_id = restored.session.id.clone();
        let is_temp = restored.is_temporary();
        let is_active = restored.is_active();
        let turn_count = restored.turns.len();
        let state_str = restored.status_label().to_owned();
        self.session.options = next_options;
        self.session.conversation_id = Some(conv_id.clone());
        self.session.conversation_temporary = Some(is_temp);
        self.reset_conversation_state();
        self.transcript.clear();
        self.tool_blocks.clear();
        self.highlights.clear();
        let state_face = match state_str.as_str() {
            "completed" | "ready" | "idle" => Face::HIGHLIGHT_BOLD,
            "failed" | "error" | "cancelled" | "interrupted" | "outcome_unknown"
            | "awaiting_human" => Face::DANGER_BOLD,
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
        resumed_spans.push((state_str, state_face));
        resumed_spans.push((" · ".into(), Face::MUTED));
        resumed_spans.push((turns_label, Face::MUTED));
        self.log_spans(&plain_resumed, resumed_spans);
        if restored.truncated {
            self.log(&format!(
                "  Showing the latest {} timeline items (older history omitted).",
                crate::session_restore::MAX_RESTORED_TIMELINE_ITEMS
            ));
        }
        if self.session.options.temporary && self.session.conversation_temporary == Some(false) {
            self.log("  Temp chat remains ON: next turn starts a new temporary chat with local context instead of continuing the server chat (use /temp off to continue on server).");
        } else if !was_temporary && self.session.options.temporary && is_temp {
            self.log("  Temp chat turned ON for this resumed temporary conversation (no server history; /new returns to saved normal mode).");
        }
        self.warn_if_temporary_unsupported();
        for (turn_idx, turn) in restored.turns.iter().enumerate() {
            let is_last_turn = turn_idx + 1 == turn_count;
            if !turn.prompt.is_empty() {
                self.push_entry(
                    &format!("› {}", turn.prompt),
                    Entry::prompt(turn.prompt.clone()),
                );
            }
            for steered in &turn.steered_prompts {
                self.push_entry(&format!("› {steered}"), Entry::prompt(steered.clone()));
            }
            if !turn.activities.is_empty() {
                let mut seg_start = 0usize;
                for (i, activity) in turn.activities.iter().enumerate() {
                    if let crate::session_restore::RestoredActivity::Message { text } = activity {
                        if seg_start < i {
                            if let Some((block_id, plain)) = self.tool_blocks.build_from_activities(
                                &turn.activities[seg_start..i],
                                self.layout.inspector.after_turn,
                                self.layout.inspector.follow,
                                false,
                            ) {
                                self.push_entry_raw(&plain, Entry::ToolBlock(block_id));
                            }
                        }
                        if !text.is_empty() {
                            self.log_markdown(text);
                            self.turn.copy_response = text.clone();
                        }
                        seg_start = i + 1;
                    }
                }
                if seg_start < turn.activities.len() {
                    let keep_active = is_last_turn && is_active && turn.is_active();
                    if let Some((block_id, plain)) = self.tool_blocks.build_from_activities(
                        &turn.activities[seg_start..],
                        self.layout.inspector.after_turn,
                        self.layout.inspector.follow,
                        keep_active,
                    ) {
                        if !keep_active {
                            self.push_entry_raw(&plain, Entry::ToolBlock(block_id));
                        }
                    }
                }
            }
            if !turn.final_response.is_empty() {
                self.log_markdown(&turn.final_response);
                self.turn.copy_response = turn.final_response.clone();
            }
            if !turn.files_changed.is_empty()
                || (!matches!(turn.state.as_str(), "completed" | "ready")
                    && !turn.is_active()
                    && turn.error.is_none())
            {
                let changed = turn.files_changed.len();
                let turn_face = if turn.state == "completed" {
                    Face::HIGHLIGHT_BOLD
                } else {
                    Face::DANGER_BOLD
                };
                if changed > 0 || !turn.final_response.is_empty() {
                    let files_label = format!("{changed} file(s) changed");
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
                } else {
                    self.log_spans(
                        &format!("  {}", turn.state),
                        vec![("  ".into(), Face::MUTED), (turn.state.clone(), turn_face)],
                    );
                }
            }
            if let Some(error) = &turn.error {
                self.log_error(&format!("! {error}"));
            }
        }
        self.load_history();
        if is_active {
            self.turn.active = Some(conv_id);
            self.activity = Activity::Running;
            self.turn.started = Instant::now();
        } else {
            self.activity = Activity::Idle;
            self.turn.active = None;
            self.log("Send a follow-up to continue. Previous actions will not be replayed automatically.");
        }
    }

    pub(in crate::tui) fn update(&mut self, update: Update, sink: &mut dyn EffectSink) -> bool {
        match update {
            Update::Status(status) => return self.apply_status(status),
            Update::StatusDisconnected => return self.handle_status_disconnected(),
            Update::GlobalStreamConnected(connected) => {
                self.daemon.global_stream_connected = connected;
                return false;
            }
            Update::AllUsage { seq, result } => {
                if self.active_usage_seq != Some(seq) {
                    return false;
                }
                self.active_usage_seq = None;
                self.active_usage_full = false;
                self.dirty |= DirtyFlags::FOOTER;
                match result {
                    Ok(snapshot) => {
                        self.finish_loading_if_idle();
                        if let Some(main_entry) = snapshot
                            .entries
                            .iter()
                            .find(|e| e.account_id == self.session.options.account)
                        {
                            match &main_entry.outcome {
                                usage::AllUsageOutcome::Usage(report) => {
                                    match report.quota.as_ref() {
                                        Some(pb::account_usage::Quota::Web(web)) => {
                                            self.daemon.web_usage = Some(web.clone());
                                            self.daemon.web_usage_stale = false;
                                            self.daemon.api_usage = None;
                                            self.daemon.api_usage_stale = false;
                                        }
                                        Some(pb::account_usage::Quota::Api(api)) => {
                                            self.daemon.api_usage = Some(api.clone());
                                            self.daemon.api_usage_stale = false;
                                            self.daemon.web_usage = None;
                                            self.daemon.web_usage_stale = false;
                                        }
                                        None => {
                                            self.daemon.api_usage_stale = false;
                                        }
                                    }
                                }
                                usage::AllUsageOutcome::Error(_) => {
                                    self.daemon.web_usage_stale = true;
                                    if self.is_api_provider(self.provider_id()) {
                                        self.daemon.api_usage_stale = true;
                                    }
                                }
                                usage::AllUsageOutcome::Skipped(_) => {}
                            }
                        }
                        self.log_markdown(&usage::all_report(
                            &snapshot.entries,
                            &self.session.options.account,
                            snapshot.routes.as_ref(),
                        ));
                    }
                    Err(error) => {
                        self.daemon.web_usage_stale = true;
                        if self.is_api_provider(self.provider_id()) {
                            self.daemon.api_usage_stale = true;
                        }
                        if self.turn.active.is_none() && self.turn.pending.is_none() {
                            self.error(&error);
                        } else {
                            self.log_error(&format!("! {error}"));
                        }
                    }
                }
                return true;
            }
            Update::Rpc { tag, result } => return self.handle_rpc_result(tag, result, sink),
            Update::ProviderCandidateProbed {
                seq,
                ok,
                latency_ms,
                models,
                detail,
                corrected_url,
            } => {
                if let Some(form) = self.provider_form_mut() {
                    form.apply_probe_result(seq, ok, latency_ms, models, detail, corrected_url);
                }
            }
            Update::ProviderSaved {
                provider_id,
                warnings,
                status,
            } => self.handle_provider_saved(provider_id, warnings, status),
            Update::ProviderSaveError(err) => {
                if let Some(form) = self.provider_form_mut() {
                    form.saving = false;
                    form.validation_error = Some(err);
                } else {
                    self.log_error(&err);
                }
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
            Update::AccountSessionRefreshed {
                account_id,
                seq,
                result,
            } => return self.handle_account_session_refreshed(account_id, seq, result),
            Update::Accepted(count) => {
                self.turn.pending = None;
                self.turn.fetching_steer = false;
                self.turn.active_upload_seq = None;
                if count > 0 {
                    let tail = if self.provider_id() == crate::provider::DEFAULT_PROVIDER_ID {
                        " attachment(s) queued for native Gemini upload."
                    } else {
                        " attachment(s) queued for native web upload."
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
            Update::UploadError { seq, error } => {
                if self.turn.active_upload_seq != Some(seq) {
                    return false;
                }
                self.turn.active_upload_seq = None;
                self.error(&error);
            }
            Update::Error(error) => self.error(&error),
            Update::Loaded(restored) => self.load(*restored),
            Update::Conversations(conversations) => self.handle_conversations(conversations),
            Update::ConversationDeleted(id) => self.handle_conversation_deleted(id),
            Update::ConversationDeleteError(error) => {
                self.turn.deleting_conversation = None;
                self.activity = Activity::Idle;
                let message = format!("Could not delete conversation: {error}");
                self.log_error(&message);
                self.turn.resume_notice = Some(message);
            }
            Update::Finished(finished) => self.handle_finished(finished),
            Update::SessionEvent(event) => self.handle_session_event(event),
            Update::MentionMatches {
                id,
                query,
                matches,
                total,
            } => {
                return self
                    .composer
                    .mention
                    .as_mut()
                    .is_some_and(|mention| mention.apply_results(id, &query, matches, total));
            }
            Update::HighlightReady { key, doc } => {
                return self.highlights.apply_result(key, doc);
            }
            Update::ThoughtsList { items, total } => self.handle_thoughts_list(items, total),
        }
        true
    }

    fn handle_rpc_result(
        &mut self,
        tag: RpcTag,
        result: std::result::Result<Box<RpcResponse>, String>,
        sink: &mut dyn EffectSink,
    ) -> bool {
        match (tag, result.map(|r| *r)) {
            (RpcTag::StatusReport, Ok(RpcResponse::GetStatus(status))) => {
                self.apply_status(status);
                let details = self.runtime_details();
                self.log_daemon_rows(&details);
                let browser = self.daemon_details();
                self.log_daemon_rows(&browser);
                if let Some(cleanup) = self.chat_cleanup_details() {
                    self.log_status_rows(false, &cleanup);
                }
            }
            (RpcTag::StatusReport, Err(_)) => {
                self.handle_status_disconnected();
                let details = self.runtime_details();
                self.log_daemon_rows(&details);
                let browser = self.daemon_details();
                self.log_daemon_rows(&browser);
                if let Some(cleanup) = self.chat_cleanup_details() {
                    self.log_status_rows(false, &cleanup);
                }
            }
            (RpcTag::RefreshStatus, Ok(RpcResponse::GetStatus(status))) => {
                self.apply_status(status);
            }
            (RpcTag::RefreshStatus, Err(_)) => return false,
            (RpcTag::Cache(options), Ok(RpcResponse::ManageCache(report))) => {
                self.log(&crate::tui::cache::report(&report, options));
            }
            (RpcTag::Cache(_), Err(error)) => {
                self.log_error(&format!("Cache: {error}"));
            }
            (RpcTag::ListWorkspaces, Ok(RpcResponse::ListWorkspaces(list))) => {
                self.handle_workspaces(list.workspaces);
            }
            (RpcTag::Providers(target), Ok(RpcResponse::GetStatus(status))) => {
                self.set_idle_if_inactive();
                self.apply_status(status);
                match target {
                    Some(arg) => self.apply_provider_arg(&arg, sink),
                    None => self.open_providers(),
                }
            }
            (RpcTag::Accounts(target), Ok(RpcResponse::GetStatus(status))) => {
                self.set_idle_if_inactive();
                self.apply_status(status);
                match target {
                    Some(arg) => self.apply_account_arg(&arg, sink),
                    None => self.open_accounts(),
                }
            }
            (RpcTag::LoginPicker, Ok(RpcResponse::GetStatus(status))) => {
                self.set_idle_if_inactive();
                self.apply_status(status);
                self.open_account_login_picker();
            }
            (RpcTag::TestProvider(provider_id), Ok(RpcResponse::TestProvider(res))) => {
                self.handle_provider_tested(
                    provider_id,
                    res.ok,
                    res.latency_ms,
                    res.discovered_models,
                    res.detail,
                );
            }
            (RpcTag::RemoveProvider(provider_id), Ok(RpcResponse::DeleteProvider(_))) => {
                self.set_idle_if_inactive();
                if let Some(status) = self.daemon.status.as_mut() {
                    status.providers.retain(|p| p.id != provider_id);
                    status.accounts.retain(|a| a.provider != provider_id);
                }
                self.log(&format!("Removed provider '{provider_id}'."));
                let switched = self.has_provider()
                    && self.account().is_none()
                    && self.fallback_to_remaining_account(sink);
                if !switched {
                    self.send(
                        sink,
                        Command::rpc(RpcTag::RefreshStatus, RpcRequest::GetStatus(pb::Empty {})),
                    );
                }
            }
            (RpcTag::SetActiveAccount(requested_id), Ok(RpcResponse::SetActiveAccount(acct))) => {
                self.finish_loading_if_idle();
                let resolved_id = if acct.id.is_empty() {
                    requested_id
                } else {
                    acct.id
                };
                if let Some(status) = self.daemon.status.as_mut() {
                    status.active_account_id = Some(resolved_id.clone());
                }
                if self.session.options.account != resolved_id {
                    let provider_id = if !acct.provider.is_empty() {
                        acct.provider
                    } else {
                        self.accounts()
                            .iter()
                            .find(|a| a.id == resolved_id)
                            .map(|a| a.provider.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| crate::provider::DEFAULT_PROVIDER_ID.to_owned())
                    };
                    let provider_name = self.provider_display_name(&provider_id).to_owned();
                    self.switch_provider_with_sink(
                        &resolved_id,
                        &provider_id,
                        &provider_name,
                        Some(sink),
                    );
                }
                self.send(
                    sink,
                    Command::rpc(RpcTag::RefreshStatus, RpcRequest::GetStatus(pb::Empty {})),
                );
            }
            (RpcTag::RenameAccount { account_id }, Ok(RpcResponse::UpsertAccount(updated))) => {
                self.set_idle_if_inactive();
                let id = if updated.id.is_empty() {
                    account_id
                } else {
                    updated.id
                };
                if let Some(status) = self.daemon.status.as_mut() {
                    if let Some(acct) = status.accounts.iter_mut().find(|a| a.id == id) {
                        acct.label = updated.label.clone();
                    }
                }
                match updated.label.as_deref().filter(|s| !s.is_empty()) {
                    Some(l) => self.log(&format!("Renamed account '{id}' to '{l}'.")),
                    None => self.log(&format!("Cleared label for account '{id}'.")),
                }
                self.send(
                    sink,
                    Command::rpc(RpcTag::RefreshStatus, RpcRequest::GetStatus(pb::Empty {})),
                );
            }
            (RpcTag::RemoveAccount(account_id), Ok(RpcResponse::DeleteAccount(_))) => {
                self.set_idle_if_inactive();
                if let Some(status) = self.daemon.status.as_mut() {
                    status.accounts.retain(|a| a.id != account_id);
                    if status.active_account_id.as_deref() == Some(account_id.as_str()) {
                        status.active_account_id = status.accounts.first().map(|a| a.id.clone());
                    }
                }
                self.log(&format!("Account '{account_id}' removed."));
                let switched = self.session.options.account == account_id
                    && self.fallback_to_remaining_account(sink);
                if !switched {
                    self.send(
                        sink,
                        Command::rpc(RpcTag::RefreshStatus, RpcRequest::GetStatus(pb::Empty {})),
                    );
                }
            }
            (
                RpcTag::AccountSession { is_login },
                Ok(RpcResponse::GetAccountSession(session) | RpcResponse::SetAccountView(session)),
            ) => {
                if is_login {
                    if let Some(login) = session.login {
                        self.notice_login(Some(login));
                    } else {
                        self.log("Sign-in browser opened. This browser host does not report automatic model setup; use /account refresh after signing in.");
                    }
                } else {
                    self.log_account_session(&session);
                }
            }
            (
                RpcTag::Models { account_id, seq },
                Ok(RpcResponse::GetCatalog(catalog) | RpcResponse::RefreshCatalog(catalog)),
            ) => {
                return self.handle_models_refresh(account_id, seq, Ok(catalog));
            }
            (RpcTag::Models { account_id, seq }, Err(err)) => {
                return self.handle_models_refresh(account_id, seq, Err(err));
            }
            (RpcTag::PrefetchModels { account_id }, Ok(RpcResponse::RefreshCatalog(catalog))) => {
                self.cache_account_catalog(&account_id, &catalog);
                if self.session.options.account == account_id {
                    self.daemon.catalog = catalog;
                }
            }
            (RpcTag::PrefetchModels { .. }, Err(_)) => return false,
            (
                RpcTag::Usage {
                    account_id,
                    seq,
                    full_transcript,
                },
                outcome,
            ) => {
                let is_current = self.active_usage_seq == Some(seq)
                    && account_id == self.session.options.account;
                if !is_current {
                    return false;
                }
                self.active_usage_seq = None;
                self.active_usage_full = false;
                self.dirty |= DirtyFlags::FOOTER;
                match outcome {
                    Ok(RpcResponse::GetAccountUsage(report)) => {
                        self.finish_loading_if_idle();
                        match report.quota {
                            Some(pb::account_usage::Quota::Web(web)) => {
                                let display_label = (web.account_id
                                    == self.session.options.account)
                                    .then(|| self.account_display_label());
                                if full_transcript {
                                    self.log_markdown(&usage::report_with_label(
                                        &web,
                                        display_label.as_deref(),
                                    ));
                                } else {
                                    let (level, summary, detail) =
                                        usage::web_alert(&web, display_label.as_deref());
                                    self.push_alert_replacing_info(
                                        level,
                                        "usage",
                                        Some(&summary),
                                        &detail,
                                    );
                                }
                                self.daemon.web_usage = Some(web);
                                self.daemon.web_usage_stale = false;
                                self.daemon.api_usage = None;
                                self.daemon.api_usage_stale = false;
                            }
                            _ => {
                                let api_quota = match report.quota.as_ref() {
                                    Some(pb::account_usage::Quota::Api(api)) => Some(api.clone()),
                                    _ => None,
                                };
                                let provider_id = match api_quota.as_ref() {
                                    Some(api) if !api.provider_id.is_empty() => {
                                        api.provider_id.clone()
                                    }
                                    _ => report.provider_id.clone(),
                                };
                                self.daemon.api_usage_stale = false;
                                if let Some(api) = api_quota {
                                    self.daemon.api_usage = Some(api);
                                    self.daemon.web_usage = None;
                                    self.daemon.web_usage_stale = false;
                                }
                                let provider_name =
                                    self.provider_display_name(&provider_id).to_owned();
                                let account_label =
                                    if report.account_id == self.session.options.account {
                                        self.account_display_label()
                                    } else {
                                        report.account_id.clone()
                                    };
                                if full_transcript {
                                    self.log_markdown(&usage::api_report(
                                        &report,
                                        &provider_name,
                                        &account_label,
                                        self.turn.in_tokens,
                                        self.turn.out_tokens,
                                        self.turn.in_chars,
                                        self.turn.out_chars,
                                    ));
                                } else {
                                    let (level, summary, detail) = usage::api_alert(
                                        &report,
                                        &provider_id,
                                        &provider_name,
                                        &account_label,
                                        self.turn.in_tokens,
                                        self.turn.out_tokens,
                                        self.turn.in_chars,
                                        self.turn.out_chars,
                                    );
                                    self.push_alert_replacing_info(
                                        level,
                                        "usage",
                                        Some(&summary),
                                        &detail,
                                    );
                                }
                            }
                        }
                    }
                    Err(error) => {
                        self.daemon.web_usage_stale = true;
                        if self.is_api_provider(self.provider_id()) {
                            self.daemon.api_usage_stale = true;
                        }
                        if !full_transcript {
                            self.finish_loading_if_idle();
                            self.push_alert(AlertLevel::Error, "usage", &error);
                        } else if self.turn.active.is_none() && self.turn.pending.is_none() {
                            self.error(&error);
                        } else {
                            self.log_error(&format!("! {error}"));
                        }
                    }
                    Ok(_) => return false,
                }
            }
            (RpcTag::ClearWebHistory { .. }, Ok(RpcResponse::ClearWebHistory(status))) => {
                self.turn.clearing_web_history = false;
                self.activity = Activity::Idle;
                self.notice_web_history(status, true);
            }
            (RpcTag::ClearWebHistory { .. }, Err(error)) => {
                self.turn.clearing_web_history = false;
                self.activity = Activity::Idle;
                self.log_error(&format!(
                    "Could not queue {} history cleanup: {error}",
                    self.provider_name().trim_end_matches(" Web")
                ));
            }
            (
                RpcTag::WebHistoryStatus { announce, .. },
                Ok(RpcResponse::GetWebHistoryCleanup(status)),
            ) => {
                self.notice_web_history(status, announce);
            }
            (RpcTag::WebHistoryStatus { report_error, .. }, Err(error)) => {
                if report_error {
                    self.log_error(&format!(
                        "Could not check {} history cleanup: {error}",
                        self.provider_name().trim_end_matches(" Web")
                    ));
                } else {
                    return false;
                }
            }
            (RpcTag::BrowserControl, Ok(RpcResponse::BrowserControl(response))) => {
                self.log(&crate::browser_control::format_response(&response));
            }
            (RpcTag::ThoughtDetail, Ok(RpcResponse::GetThought(detail))) => {
                match codec::thought_detail_from(detail) {
                    Ok(rec) => {
                        if let Some(view) = self.thoughts_view_mut() {
                            view.detail = Some(rec);
                            view.detail_scroll = 0;
                        }
                    }
                    Err(err) => self.error(&err.to_string()),
                }
            }
            (
                RpcTag::TimelineItemDetail {
                    session_id,
                    block_id,
                    item_idx,
                    item_id,
                    ..
                },
                Ok(RpcResponse::GetTimelineItem(tl_item)),
            ) => {
                let current_session = self
                    .turn
                    .active
                    .as_deref()
                    .or(self.session.conversation_id.as_deref());
                if current_session != Some(session_id.as_str()) {
                    return false;
                }
                if !self
                    .tool_blocks
                    .apply_hydrated_timeline_item(block_id, item_idx, &item_id, tl_item)
                {
                    return false;
                }
                self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
            }
            (
                RpcTag::TimelineItemDetail {
                    session_id,
                    block_id,
                    item_idx,
                    item_id,
                    previous_state,
                },
                Err(_),
            ) => {
                let current_session = self
                    .turn
                    .active
                    .as_deref()
                    .or(self.session.conversation_id.as_deref());
                if current_session != Some(session_id.as_str()) {
                    return false;
                }
                if !self.tool_blocks.rollback_hydration(
                    block_id,
                    item_idx,
                    &item_id,
                    previous_state,
                ) {
                    return false;
                }
                self.dirty |= crate::tui::dirty::DirtyFlags::WORKSPACE;
            }
            (RpcTag::ThoughtStats, Ok(RpcResponse::GetThoughtStats(stats))) => {
                self.handle_thought_stats(codec::thought_stats_from(stats));
            }
            (RpcTag::ThoughtsPruned, Ok(RpcResponse::PruneThoughts(res))) => {
                self.handle_thoughts_pruned(codec::prune_thoughts_result_from(res));
            }
            (RpcTag::SyncSessionPolicy { .. }, Ok(RpcResponse::UpdateSession(_))) => {
                self.session.pending_policy_syncs =
                    self.session.pending_policy_syncs.saturating_sub(1);
                return false;
            }
            (
                RpcTag::SyncSessionPolicy {
                    session_id,
                    seq,
                    requested_summary,
                    rollback_disk,
                    previous,
                },
                Err(error),
            ) => {
                self.session.pending_policy_syncs =
                    self.session.pending_policy_syncs.saturating_sub(1);
                if seq == self.session.policy_sync_seq
                    && (self.session.conversation_id.as_deref() == Some(session_id.as_str())
                        || self.turn.active.as_deref() == Some(session_id.as_str()))
                {
                    self.session.options.agent = previous.agent;
                    self.session.options.yolo = previous.yolo;
                    self.session.yolo_toggle_armed = previous.yolo_toggle_armed;
                    self.session.options.no_shell = previous.no_shell;
                    self.session.options.policy = previous.policy.clone();
                    if let Some(data) = &self.session.preferences {
                        match rollback_disk {
                            crate::tui::worker::PolicyRollbackDisk::None => {}
                            crate::tui::worker::PolicyRollbackDisk::ExecutionPolicy => {
                                let _ = data.set_execution_policy(previous.policy);
                            }
                            crate::tui::worker::PolicyRollbackDisk::ShellRules => {
                                let _ = data.set_shell_rules(previous.policy.approval.shell_rules);
                            }
                        }
                    }
                }
                self.log_warning(&format!(
                    "Policy change ({requested_summary}) rejected by daemon: {error}"
                ));
            }
            (RpcTag::SubagentConfigOpen, Ok(RpcResponse::GetSubagentConfig(proto))) => {
                let config = crate::store::SubagentConfig::from_proto(proto);
                self.open_subagent_config(config);
            }
            (RpcTag::SubagentConfigStatus, Ok(RpcResponse::GetSubagentConfig(proto))) => {
                let config = crate::store::SubagentConfig::from_proto(proto);
                self.log(
                    &crate::tui::features::subagent::format_subagent_config_summary(
                        &config,
                        self.daemon.status.as_ref(),
                    ),
                );
            }
            (RpcTag::SubagentConfigMutate(mutation), Ok(RpcResponse::GetSubagentConfig(proto))) => {
                let config = crate::store::SubagentConfig::from_proto(proto);
                self.apply_subagent_config_mutation(config, mutation, sink);
            }
            (
                RpcTag::SubagentConfigSave { seq, announce, .. },
                Ok(RpcResponse::SetSubagentConfig(proto)),
            ) => {
                let saved = crate::store::SubagentConfig::from_proto(proto);
                if seq == self.session.subagent_config_seq {
                    if let Some(crate::tui::ui::overlay::Overlay::SubagentConfig(modal)) =
                        self.overlay.as_mut()
                    {
                        modal.config = saved;
                    }
                }
                if let Some(msg) = announce {
                    self.log(&msg);
                }
            }
            (RpcTag::SubagentConfigSave { seq, previous, .. }, Err(error)) => {
                if seq == self.session.subagent_config_seq {
                    if let Some(crate::tui::ui::overlay::Overlay::SubagentConfig(modal)) =
                        self.overlay.as_mut()
                    {
                        modal.config = *previous;
                    }
                }
                self.log_warning(&format!(
                    "Subagent config change rejected by daemon: {error}"
                ));
            }
            (
                RpcTag::SubagentModelCatalog {
                    seq,
                    mode,
                    account_id,
                },
                Ok(RpcResponse::GetCatalog(catalog)),
            ) => {
                if seq == self.session.subagent_catalog_seq {
                    self.open_subagent_model_picker(mode, account_id, catalog);
                }
            }
            (
                RpcTag::SubagentModelCatalog {
                    seq, account_id, ..
                },
                Err(error),
            ) => {
                if seq == self.session.subagent_catalog_seq {
                    if let Some(crate::tui::ui::overlay::Overlay::SubagentConfig(modal)) =
                        self.overlay.as_mut()
                    {
                        modal.loading_models = false;
                    }
                    self.log_warning(&format!(
                        "Failed to load model catalog for '{account_id}': {error}"
                    ));
                }
            }
            (_, Err(error)) => self.error(&error),
            (_, Ok(_)) => return false,
        }
        true
    }

    /// Switches to a remaining account if one exists (returning `true`, since
    /// `SetActiveAccount` triggers its own `RefreshStatus`), or clears active
    /// provider state and shows onboarding guidance (returning `false`).
    fn fallback_to_remaining_account(&mut self, sink: &mut dyn EffectSink) -> bool {
        let next = self.daemon.status.as_ref().and_then(|s| {
            s.active_account_id
                .as_deref()
                .and_then(|id| s.accounts.iter().find(|a| a.id == id))
                .or_else(|| s.accounts.first())
                .map(|next| (next.id.clone(), next.provider.clone()))
        });
        if let Some((account_id, provider_id)) = next {
            let provider_name = self.provider_display_name(&provider_id).to_owned();
            self.switch_provider_with_sink(&account_id, &provider_id, &provider_name, Some(sink))
        } else {
            self.session.options.account.clear();
            self.session.options.provider = None;
            self.session.options.provider_name = None;
            self.daemon.catalog = pb::ModelCatalog::default();
            self.log_no_provider_guide(false);
            false
        }
    }

    fn handle_status_disconnected(&mut self) -> bool {
        let was_disconnected = self.daemon.status_disconnected;
        let prev_rev = self.transcript.revision();
        let prev_conn = self
            .daemon
            .status
            .as_ref()
            .and_then(|s| s.provider_connection.clone());
        self.daemon.status_disconnected = true;
        let previous_connection = self.daemon_summary();
        let status = self
            .daemon
            .status
            .get_or_insert_with(pb::HostStatus::default);
        let conn = status
            .provider_connection
            .get_or_insert_with(pb::ProviderConnection::default);
        conn.connected = false;
        conn.error = "Workspace status is unavailable; retrying".into();
        let connection = self.daemon_summary();
        if connection != previous_connection {
            self.log_daemon_rows(&connection);
        }
        let next_conn = self
            .daemon
            .status
            .as_ref()
            .and_then(|s| s.provider_connection.as_ref());
        !was_disconnected
            || self.transcript.revision() != prev_rev
            || next_conn != prev_conn.as_ref()
    }

    fn handle_started(&mut self, id: String, conversation_id: String) {
        if self.debug.level >= 1 {
            self.log_debug("agent", &format!("started job {id} ({conversation_id})"));
        }
        self.turn.active = Some(id);
        self.session.conversation_id = Some(conversation_id);
        if let Some(temp) = self.session.pending_temporary.take() {
            self.session.conversation_temporary = Some(temp);
        }
        self.activity = Activity::Running;
        self.reset_turn_metrics();
        self.turn.last_response.clear();
        self.clear_in_flight_turn();
        self.tool_blocks.mark_turn_boundary();
        self.turn.started = Instant::now();
    }
}
