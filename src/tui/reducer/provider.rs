use super::{Activity, EffectSink, State};
use crate::{
    rpc::{client::RpcRequest, pb},
    tui::{
        markdown::Face,
        worker::{Command, RpcTag},
    },
};

impl State {
    pub(in crate::tui) fn has_provider(&self) -> bool {
        !self.session.options.account.is_empty()
            || self
                .session
                .options
                .provider
                .as_deref()
                .is_some_and(|s| !s.is_empty())
    }

    pub(in crate::tui) fn accounts(&self) -> &[pb::AccountStatus] {
        self.daemon
            .status
            .as_ref()
            .map(|s| s.accounts.as_slice())
            .unwrap_or(&[])
    }

    pub(in crate::tui) fn providers(&self) -> &[pb::ProviderInfo] {
        self.daemon
            .status
            .as_ref()
            .map(|s| s.providers.as_slice())
            .unwrap_or(&[])
    }

    pub(in crate::tui) fn account(&self) -> Option<&pb::AccountStatus> {
        if self.session.options.account.is_empty() {
            return None;
        }
        self.accounts()
            .iter()
            .find(|a| a.id == self.session.options.account)
    }

    pub(in crate::tui) fn provider_info(&self, pid: &str) -> Option<&pb::ProviderInfo> {
        self.providers().iter().find(|p| p.id == pid)
    }

    /// Unified account lookup across id, identity, label, and unique email local-part,
    /// preferring accounts on the current provider and optionally falling back across providers.
    pub(in crate::tui) fn find_account_by_query(
        &self,
        query: &str,
        fallback_other_providers: bool,
    ) -> Option<&pb::AccountStatus> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let current_provider = self.provider_id();
        let accounts = self.accounts();
        let provider_accts: Vec<&pb::AccountStatus> = accounts
            .iter()
            .filter(|a| a.provider == current_provider)
            .collect();

        provider_accts
            .iter()
            .copied()
            .find(|a| a.id == q)
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a.identity
                        .as_deref()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                provider_accts.iter().copied().find(|a| {
                    a.label
                        .as_deref()
                        .is_some_and(|v| v.eq_ignore_ascii_case(q))
                })
            })
            .or_else(|| {
                let prefix_matches: Vec<&pb::AccountStatus> = provider_accts
                    .iter()
                    .copied()
                    .filter(|a| {
                        a.identity
                            .as_deref()
                            .and_then(|e| e.split('@').next())
                            .is_some_and(|local| local.eq_ignore_ascii_case(q))
                    })
                    .collect();
                (prefix_matches.len() == 1).then(|| prefix_matches[0])
            })
            .or_else(|| {
                if !fallback_other_providers {
                    return None;
                }
                accounts
                    .iter()
                    .find(|a| a.id == q)
                    .or_else(|| {
                        accounts.iter().find(|a| {
                            a.identity
                                .as_deref()
                                .is_some_and(|v| v.eq_ignore_ascii_case(q))
                        })
                    })
                    .or_else(|| {
                        accounts.iter().find(|a| {
                            a.label
                                .as_deref()
                                .is_some_and(|v| v.eq_ignore_ascii_case(q))
                        })
                    })
            })
    }

    pub(in crate::tui) fn provider_id(&self) -> &str {
        self.account()
            .map(|a| a.provider.as_str())
            .filter(|s| !s.is_empty())
            .or(self.session.options.provider.as_deref())
            .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID)
    }

    pub(in crate::tui) fn provider_display_name<'a>(&'a self, pid: &'a str) -> &'a str {
        if let Some(name) = self
            .provider_info(pid)
            .map(|p| p.name.as_str())
            .filter(|s| !s.is_empty())
        {
            return name;
        }
        if self.session.options.provider.as_deref() == Some(pid) {
            if let Some(name) = self
                .session
                .options
                .provider_name
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                return name;
            }
        }
        fallback_provider_display_name(pid)
    }

    pub(in crate::tui) fn provider_name(&self) -> &str {
        self.provider_display_name(self.provider_id())
    }

    pub(in crate::tui) fn is_provider_registered(&self, provider_id: &str) -> bool {
        let Some(status) = self.daemon.status.as_ref() else {
            return true;
        };
        if status.providers.is_empty() {
            return provider_id == crate::provider::DEFAULT_PROVIDER_ID;
        }
        status.providers.iter().any(|p| p.id == provider_id)
    }

    pub(in crate::tui) fn provider_temporary_support(&self) -> Option<bool> {
        let pid = self.provider_id();
        self.provider_info(pid)?
            .capabilities
            .as_ref()
            .map(|c| c.temporary_sessions)
    }

    pub(in crate::tui) fn format_account_entry(acct: &pb::AccountStatus) -> String {
        let id = acct.id.as_str();
        let identity = acct
            .identity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = acct
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let distinct_label = label.filter(|l| {
            identity.is_none_or(|ident| !l.eq_ignore_ascii_case(ident))
                && (id.is_empty() || !l.eq_ignore_ascii_case(id))
        });
        match (distinct_label, identity) {
            (Some(alias), Some(ident)) if !id.is_empty() => {
                format!("{alias} ({ident}) [{id}]")
            }
            (Some(alias), Some(ident)) => format!("{alias} ({ident})"),
            (Some(alias), None) if !id.is_empty() => format!("{alias} [{id}]"),
            (Some(alias), None) => alias.to_owned(),
            (None, Some(ident)) if !id.is_empty() && !ident.eq_ignore_ascii_case(id) => {
                format!("{id} ({ident})")
            }
            (None, Some(ident)) => ident.to_owned(),
            (None, None) => id.to_owned(),
        }
    }

    pub(in crate::tui) fn account_display_label(&self) -> String {
        if let Some(acct) = self.account() {
            Self::format_account_entry(acct)
        } else {
            self.session.options.account.clone()
        }
    }

    pub(in crate::tui) fn warn_if_temporary_unsupported(&mut self) {
        if self.session.options.temporary && self.provider_temporary_support() == Some(false) {
            let name = self.provider_name().to_owned();
            let pid = self.provider_id().to_owned();
            self.log_warning(&format!(
                "{name} ({pid}) does not support temporary sessions; turns will fail instead of saving to server history. Use /temp off or /provider to switch."
            ));
        }
    }

    pub(in crate::tui) fn switch_provider(
        &mut self,
        account_id: &str,
        provider_id: &str,
        provider_name: &str,
    ) {
        self.switch_provider_with_sink(account_id, provider_id, provider_name, None);
    }

    /// Switches the active account/provider. Returns `true` only when the switch
    /// actually took effect and emitted `SetActiveAccount` to `sink`.
    pub(in crate::tui) fn switch_provider_with_sink(
        &mut self,
        account_id: &str,
        provider_id: &str,
        provider_name: &str,
        sink: Option<&mut dyn EffectSink>,
    ) -> bool {
        if self.busy() {
            self.log("Interrupt the current task before switching provider or account.");
            return false;
        }
        if !self.is_provider_registered(provider_id) {
            self.log_error(&format!(
                "Cannot switch to account '{account_id}': provider '{provider_id}' is not registered in this runtime. Register it with `vxc provider add <DIR_OR_FILE>`."
            ));
            return false;
        }
        if account_id == self.session.options.account {
            self.session.options.provider = Some(provider_id.to_owned());
            self.session.options.provider_name = Some(provider_name.to_owned());
            let display = self.account_display_label();
            self.log(&format!(
                "Already using {provider_name} ({provider_id}) · account {display}."
            ));
            return false;
        }
        self.session.options.account = account_id.to_owned();
        self.session.options.provider = Some(provider_id.to_owned());
        self.session.options.provider_name = Some(provider_name.to_owned());
        let had_refresh = self.active_refresh.take().is_some();
        let had_usage = self.active_usage_seq.take().is_some();
        self.active_usage_full = false;
        self.session.options.overrides.insert("account".into());
        self.session.options.overrides.insert("provider".into());
        self.session.options.overrides.remove("model");
        self.session.options.overrides.remove("thinking");
        self.session.options.model = None;
        self.session.options.thinking = None;
        self.load_model_preference();

        self.session.conversation_id = None;
        self.session.conversation_temporary = None;
        self.composer.files.clear();
        self.reset_conversation_state();
        self.seal_active_tool_block(true);
        self.daemon.web_usage = None;
        self.daemon.web_usage_stale = false;
        self.daemon.api_usage = None;
        self.daemon.api_usage_stale = false;
        self.daemon.web_history_status = None;
        self.daemon.last_login_status = None;
        self.activity = Activity::Idle;
        self.daemon.catalog = self
            .account()
            .and_then(|a| a.catalog.as_ref())
            .filter(|c| !c.models.is_empty())
            .cloned()
            .unwrap_or_default();
        self.load_history();

        let emitted_active_account = sink.is_some();
        if let Some(sink) = sink {
            if had_refresh {
                self.send(sink, Command::CancelRefresh);
            }
            if had_usage {
                self.send(sink, Command::CancelUsage);
            }
            self.send(
                sink,
                Command::rpc(
                    RpcTag::SetActiveAccount(account_id.to_owned()),
                    RpcRequest::SetActiveAccount(pb::AccountRef {
                        account_id: account_id.to_owned(),
                    }),
                ),
            );
            if !self.is_api_provider(provider_id) {
                self.send(
                    sink,
                    Command::rpc(
                        RpcTag::WebHistoryStatus {
                            account_id: account_id.to_owned(),
                            announce: false,
                            report_error: false,
                        },
                        RpcRequest::GetWebHistoryCleanup(pb::AccountRef {
                            account_id: account_id.to_owned(),
                        }),
                    ),
                );
            } else {
                let catalog_empty = self.daemon.catalog.models.is_empty();
                let is_ready = self.account().is_some_and(|a| a.state == "ready");
                if catalog_empty && is_ready {
                    self.send(
                        sink,
                        Command::rpc_concurrent(
                            RpcTag::PrefetchModels {
                                account_id: account_id.to_owned(),
                            },
                            RpcRequest::RefreshCatalog(pb::AccountRef {
                                account_id: account_id.to_owned(),
                            }),
                        ),
                    );
                }
            }
        }

        let display = self.account_display_label();
        let account_desc = if display == account_id {
            account_id.to_owned()
        } else {
            format!("{display} [{account_id}]")
        };
        let plain = format!(
            "Provider: {provider_name} ({provider_id}) · account {account_desc} · new conversation"
        );
        self.log_spans(
            &plain,
            vec![
                ("· ".into(), Face::ACCENT),
                ("Provider: ".into(), Face::MUTED),
                (
                    format!("{provider_name} ({provider_id})"),
                    Face::ACCENT_BOLD,
                ),
                (" · account ".into(), Face::MUTED),
                (account_desc, Face::HIGHLIGHT_BOLD),
                (" · new conversation".into(), Face::MUTED),
            ],
        );
        if self.human_required() {
            let auth_required = self.account().is_some_and(|a| a.state == "auth_required");
            self.log_human_action_guide(auth_required, None, false);
        }
        self.warn_if_temporary_unsupported();
        emitted_active_account
    }

    pub(in crate::tui) fn is_api_provider(&self, provider_id: &str) -> bool {
        self.provider_info(provider_id)
            .is_some_and(|p| p.transport == pb::ProviderTransport::Api as i32)
    }

    pub(in crate::tui) fn provider_default_model(&self, provider_id: &str) -> Option<&str> {
        self.provider_info(provider_id)
            .map(|p| p.default_model.as_str())
            .filter(|s| !s.is_empty())
    }

    pub(in crate::tui) fn provider_allows_anonymous(&self, provider_id: &str) -> bool {
        self.provider_info(provider_id)
            .is_some_and(|p| p.allow_anonymous)
    }

    pub(in crate::tui) fn cache_account_catalog(
        &mut self,
        account_id: &str,
        catalog: &pb::ModelCatalog,
    ) {
        self.daemon.cache_account_catalog(account_id, catalog);
    }

    pub(in crate::tui) fn human_required(&self) -> bool {
        match self.account().map(|a| a.state.as_str()) {
            Some("awaiting_human") => true,
            Some("auth_required") => !self.provider_allows_anonymous(self.provider_id()),
            _ => false,
        }
    }

    pub(in crate::tui) fn login_in_progress(&self) -> bool {
        matches!(
            self.account()
                .and_then(|a| a.login.as_ref())
                .map(|l| l.state.as_str()),
            Some("waiting" | "refreshing")
        )
    }

    pub(in crate::tui) fn notice_login(&mut self, login: Option<pb::LoginStatus>) {
        if login == self.daemon.last_login_status {
            return;
        }
        match login.as_ref().map(|l| l.state.as_str()) {
            Some("waiting") => {
                self.log("Complete sign-in in the browser. Model choices will load automatically.")
            }
            Some("refreshing") => self.log("Signed in. Loading model choices…"),
            Some("ready") => self.log("Model choices are ready. Use /model to choose one."),
            Some("failed") => {
                let error = login
                    .as_ref()
                    .map(|l| l.error.trim())
                    .filter(|error| !error.is_empty())
                    .unwrap_or("model discovery did not complete")
                    .trim_end_matches('.');
                if error.contains("/model refresh") {
                    self.log_error(&format!("Model setup failed: {error}."));
                } else {
                    self.log_error(&format!(
                        "Model setup failed: {error}. Retry with /model refresh."
                    ));
                }
            }
            Some("timed_out") => {
                self.log("Sign-in was not completed in time. Use /account login to try again.")
            }
            _ => (),
        }
        self.daemon.last_login_status = login;
    }

    pub(in crate::tui) fn model_label(&self) -> &str {
        if let Some(active) = &self.turn.active_model {
            return active;
        }
        if let Some(selected) = &self.session.options.model {
            return self
                .daemon
                .catalog
                .models
                .iter()
                .find(|m| m.mode_id == *selected)
                .map(crate::tui::model_picker::name)
                .unwrap_or(selected);
        }
        if let Some(m) = self
            .account()
            .and_then(|a| a.selected_model.as_deref())
            .filter(|s| !s.is_empty())
        {
            return m;
        }
        if self.is_api_provider(self.provider_id()) {
            return self
                .provider_default_model(self.provider_id())
                .unwrap_or("provider default");
        }
        "web default"
    }

    pub(in crate::tui) fn thinking_label(&self) -> &str {
        let Some(id) = self.session.options.thinking.as_deref() else {
            return "default";
        };
        self.daemon
            .catalog
            .model_thinking
            .values()
            .flat_map(|t| t.options.iter())
            .chain(self.daemon.catalog.thinking.iter())
            .find(|v| v.level == id || v.label == id)
            .map(|v| v.label.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
    }
}

pub(in crate::tui) fn fallback_provider_display_name(pid: &str) -> &str {
    match pid {
        "gemini-web" => "Gemini Web",
        "claude-web" => "Claude Web",
        "chatgpt-web" => "ChatGPT Web",
        _ => pid,
    }
}
