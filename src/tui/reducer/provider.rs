use super::{EffectSink, State};
use crate::tui::{markdown::Face, worker::Command};
use serde_json::Value;

impl State {
    pub(in crate::tui) fn has_provider(&self) -> bool {
        !self.options.account.is_empty()
            || self
                .options
                .provider
                .as_deref()
                .is_some_and(|s| !s.is_empty())
    }

    pub(in crate::tui) fn account(&self) -> Option<&Value> {
        if self.options.account.is_empty() {
            return None;
        }
        self.status["accounts"]
            .as_array()?
            .iter()
            .find(|a| a["id"] == self.options.account)
    }

    pub(in crate::tui) fn provider_id(&self) -> &str {
        self.account()
            .and_then(|a| a["provider"].as_str())
            .filter(|s| !s.is_empty())
            .or(self.options.provider.as_deref())
            .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID)
    }

    pub(in crate::tui) fn provider_display_name<'a>(&'a self, pid: &'a str) -> &'a str {
        if let Some(name) = self.status["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(pid)))
            .and_then(|p| p["name"].as_str())
            .filter(|s| !s.is_empty())
        {
            return name;
        }
        if self.options.provider.as_deref() == Some(pid) {
            if let Some(name) = self
                .options
                .provider_name
                .as_deref()
                .filter(|s| !s.is_empty())
            {
                return name;
            }
        }
        match pid {
            "gemini-web" => "Gemini Web",
            "claude-web" => "Claude Web",
            "chatgpt-web" => "ChatGPT Web",
            _ => pid,
        }
    }

    pub(in crate::tui) fn provider_name(&self) -> &str {
        self.provider_display_name(self.provider_id())
    }

    pub(in crate::tui) fn is_provider_registered(&self, provider_id: &str) -> bool {
        let Some(providers) = self.status["providers"].as_array() else {
            return true;
        };
        if providers.is_empty() {
            return provider_id == crate::provider::DEFAULT_PROVIDER_ID;
        }
        providers
            .iter()
            .any(|p| p["id"].as_str() == Some(provider_id))
    }

    pub(in crate::tui) fn provider_temporary_support(&self) -> Option<bool> {
        let pid = self.provider_id();
        let providers = self.status["providers"].as_array()?;
        let provider = providers.iter().find(|p| p["id"].as_str() == Some(pid))?;
        provider["capabilities"]["temporary_sessions"].as_bool()
    }

    pub(in crate::tui) fn format_account_entry(acct: &Value) -> String {
        let id = acct["id"].as_str().unwrap_or("");
        let identity = acct["identity"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let label = acct["label"]
            .as_str()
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
            self.options.account.clone()
        }
    }

    pub(in crate::tui) fn warn_if_temporary_unsupported(&mut self) {
        if self.options.temporary && self.provider_temporary_support() == Some(false) {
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

    pub(in crate::tui) fn switch_provider_with_sink(
        &mut self,
        account_id: &str,
        provider_id: &str,
        provider_name: &str,
        sink: Option<&mut dyn EffectSink>,
    ) {
        if self.busy() {
            self.log("Interrupt the current task before switching provider or account.");
            return;
        }
        if !self.is_provider_registered(provider_id) {
            self.log_error(&format!(
                "Cannot switch to account '{account_id}': provider '{provider_id}' is not registered in this runtime. Register it with `vxc provider add <DIR_OR_FILE>`."
            ));
            return;
        }
        if account_id == self.options.account {
            self.options.provider = Some(provider_id.to_owned());
            self.options.provider_name = Some(provider_name.to_owned());
            let display = self.account_display_label();
            self.log(&format!(
                "Already using {provider_name} ({provider_id}) · account {display}."
            ));
            return;
        }
        self.options.account = account_id.to_owned();
        self.options.provider = Some(provider_id.to_owned());
        self.options.provider_name = Some(provider_name.to_owned());
        let had_refresh = self.active_refresh.take().is_some();
        let had_usage = self.active_usage_seq.take().is_some();
        self.options.overrides.insert("account".into());
        self.options.overrides.insert("provider".into());
        self.options.overrides.remove("model");
        self.options.overrides.remove("thinking");
        self.options.model = None;
        self.options.thinking = None;
        self.load_model_preference();

        self.conversation_id = None;
        self.conversation_temporary = None;
        self.files.clear();
        self.reset_conversation_state();
        self.seal_active_tool_block(true);
        self.web_usage = None;
        self.web_usage_stale = false;
        self.web_history_status = Value::Null;
        self.last_login_status = Value::Null;
        self.phase = "ready".into();
        self.catalog = self
            .account()
            .filter(|a| a["models"].as_array().is_some_and(|m| !m.is_empty()))
            .cloned()
            .unwrap_or(Value::Null);
        self.load_history();

        if let Some(sink) = sink {
            if had_refresh {
                self.send(sink, Command::CancelModels);
            }
            if had_usage {
                self.send(sink, Command::CancelUsage);
            }
            self.send(sink, Command::SetActiveAccount(account_id.to_owned()));
            if !self.is_api_provider(provider_id) {
                self.send(
                    sink,
                    Command::WebHistoryStatus(account_id.to_owned(), false),
                );
            } else {
                let catalog_empty = self.catalog["models"].as_array().is_none_or(Vec::is_empty);
                let is_ready = self
                    .account()
                    .is_some_and(|a| a["state"].as_str() == Some("ready"));
                if catalog_empty && is_ready {
                    self.send(sink, Command::PrefetchModels(account_id.to_owned()));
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
            let auth_required = self
                .account()
                .is_some_and(|account| account["state"] == "auth_required");
            self.log_human_action_guide(auth_required, None, false);
        }
        self.warn_if_temporary_unsupported();
    }

    pub(in crate::tui) fn is_api_provider(&self, provider_id: &str) -> bool {
        self.status["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(provider_id)))
            .is_some_and(|p| p["transport"].as_str() == Some("api"))
    }

    pub(in crate::tui) fn provider_default_model(&self, provider_id: &str) -> Option<&str> {
        self.status["providers"]
            .as_array()
            .and_then(|ps| ps.iter().find(|p| p["id"].as_str() == Some(provider_id)))
            .and_then(|p| p["default_model"].as_str())
            .filter(|s| !s.is_empty())
    }

    pub(super) fn cache_account_catalog(&mut self, account_id: &str, catalog: &Value) {
        if let Some(accounts) = self.status["accounts"].as_array_mut() {
            if let Some(acct) = accounts
                .iter_mut()
                .find(|a| a["id"].as_str() == Some(account_id))
            {
                if let Some(models) = catalog.get("models") {
                    acct["models"] = models.clone();
                }
                if let Some(thinking) = catalog.get("thinking") {
                    acct["thinking"] = thinking.clone();
                }
                if let Some(mt) = catalog.get("model_thinking") {
                    acct["model_thinking"] = mt.clone();
                }
            }
        }
    }

    pub(in crate::tui) fn human_required(&self) -> bool {
        match self.account().and_then(|a| a["state"].as_str()) {
            Some("awaiting_human") => true,
            Some("auth_required") => !self.provider_allows_anonymous(self.provider_id()),
            _ => false,
        }
    }

    pub(in crate::tui) fn login_in_progress(&self) -> bool {
        matches!(
            self.account().and_then(|a| a["login"]["state"].as_str()),
            Some("waiting" | "refreshing")
        )
    }

    pub(in crate::tui) fn notice_login(&mut self, login: Value) {
        if login == self.last_login_status {
            return;
        }
        match login["state"].as_str() {
            Some("waiting") => {
                self.log("Complete sign-in in the browser. Model choices will load automatically.")
            }
            Some("refreshing") => self.log("Signed in. Loading model choices…"),
            Some("ready") => self.log("Model choices are ready. Use /model to choose one."),
            Some("failed") => {
                let error = login["error"]
                    .as_str()
                    .map(str::trim)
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
        self.last_login_status = login;
    }

    pub(in crate::tui) fn model_label(&self) -> &str {
        if let Some(active) = &self.active_model {
            return active;
        }
        if let Some(selected) = &self.options.model {
            return self.catalog["models"]
                .as_array()
                .and_then(|ms| ms.iter().find(|m| m["mode_id"] == *selected))
                .map(crate::tui::model_picker::name)
                .unwrap_or(selected);
        }
        if let Some(m) = self.account().and_then(|a| a["selected_model"].as_str()) {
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
        let Some(id) = self.options.thinking.as_deref() else {
            return "default";
        };
        self.catalog["model_thinking"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .chain(std::iter::once(&self.catalog["thinking"]))
            .filter_map(Value::as_array)
            .flatten()
            .find(|v| v["level"] == id || v["label"] == id)
            .and_then(|v| v["label"].as_str())
            .unwrap_or(id)
    }
}
