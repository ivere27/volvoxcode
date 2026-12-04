use super::State;
use crate::tui::transcript::clip;
use serde_json::Value;
use std::time::{Duration, Instant};

fn status_visible_changed(prev: &Value, next: &Value) -> bool {
    let (Some(p), Some(n)) = (prev.as_object(), next.as_object()) else {
        return prev != next;
    };
    p.iter().any(|(k, v)| k != "runtime" && n.get(k) != Some(v))
        || n.iter().any(|(k, v)| k != "runtime" && p.get(k) != Some(v))
}

impl State {
    pub(in crate::tui) fn daemon_label(&self) -> &'static str {
        let connection = &self.status["provider_connection"];
        match (
            connection["transport"].as_str(),
            connection["connected"] == true,
        ) {
            (Some("grpc"), true) => "remote",
            (Some("grpc"), false) => "remote/offline",
            (Some("local"), true) => "local",
            (Some("local"), false) => "local/offline",
            _ if connection["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()) =>
            {
                "offline"
            }
            _ if self
                .status
                .as_object()
                .is_some_and(|status| status.is_empty()) =>
            {
                "checking"
            }
            _ => "unknown",
        }
    }

    pub(in crate::tui) fn daemon_remote_addr(&self) -> Option<String> {
        let connection = &self.status["provider_connection"];
        if connection["transport"].as_str() != Some("grpc") {
            return None;
        }
        let endpoint = connection["endpoint"].as_str()?.trim();
        if endpoint.is_empty() || endpoint == "<invalid endpoint>" {
            return None;
        }
        if let Ok(url) = crate::url_lite::Url::parse(endpoint) {
            let host = url.host_str()?;
            return Some(match url.port_or_known_default() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            });
        }
        let stripped = endpoint
            .strip_prefix("https://")
            .or_else(|| endpoint.strip_prefix("http://"))
            .unwrap_or(endpoint)
            .trim_end_matches('/');
        (!stripped.is_empty()).then(|| stripped.to_owned())
    }

    pub(in crate::tui) fn daemon_tls_emoji(&self) -> Option<String> {
        let connection = &self.status["provider_connection"];
        if connection["transport"].as_str() != Some("grpc") {
            return None;
        }
        let pin = connection["tls_pin"].as_str().or_else(|| {
            let endpoint = connection["endpoint"].as_str();
            let matches = match (self.remote_tls_endpoint.as_deref(), endpoint) {
                (Some(saved), Some(reported)) => {
                    let norm_saved = crate::rpc::client::endpoint_description(saved);
                    let norm_reported = crate::rpc::client::endpoint_description(reported);
                    norm_saved != "<invalid endpoint>" && norm_saved == norm_reported
                }
                _ => false,
            };
            matches.then_some(self.remote_tls_pin.as_deref()).flatten()
        })?;
        crate::rpc::fingerprint::short_emoji_from_pin(pin)
    }

    pub(in crate::tui) fn daemon_summary(&self) -> String {
        let connection = &self.status["provider_connection"];
        let location = match connection["transport"].as_str() {
            Some("grpc") => {
                let endpoint = connection["endpoint"]
                    .as_str()
                    .unwrap_or("unknown endpoint");
                match self.daemon_tls_emoji() {
                    Some(emoji) => format!("remote {endpoint} ({emoji})"),
                    None => format!("remote {endpoint}"),
                }
            }
            Some("local") => return format!("Runtime: {}", self.daemon_label()),
            _ => return format!("Daemon: {}", self.daemon_label()),
        };
        format!(
            "Daemon: {location} · {}",
            if connection["connected"] == true {
                "connected"
            } else {
                "disconnected"
            }
        )
    }

    pub(in crate::tui) fn daemon_details(&self) -> String {
        let connection = &self.status["provider_connection"];
        let mut details = format!(
            "{}\nDaemon transport: {}\nDaemon server: {}\nWorkspace server: {}",
            self.daemon_summary(),
            connection["transport"].as_str().unwrap_or("unavailable"),
            connection["server_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or("unavailable"),
            self.status["server_id"].as_str().unwrap_or("unavailable")
        );
        if connection["transport"] == "grpc" && connection["connected"] == true {
            if let Some(clients) = connection["connected_clients"].as_u64() {
                details.push_str(&format!(
                    "\nConnected hosts: {clients} (includes this host)"
                ));
            }
        }
        if let Some(error) = connection["error"]
            .as_str()
            .filter(|error| !error.is_empty())
        {
            details.push_str(&format!("\nConnection error: {error}"));
        }
        if connection["transport"] == "grpc" && connection["connected"] == false {
            details.push_str("\nInspect saved remote settings with `vxc connect status`.");
        }
        details
    }

    pub(in crate::tui) fn runtime_details(&self) -> String {
        let age = self.last_status_at.map(|at| at.elapsed());
        let stale =
            self.status_disconnected || age.is_some_and(|elapsed| elapsed > Duration::from_secs(5));
        let runtime = &self.status["runtime"];
        let health = if self.status_disconnected {
            "disconnected"
        } else if self.last_status_at.is_none() {
            "waiting for status"
        } else if stale {
            "status is stale"
        } else if !runtime.is_object() {
            "not reported"
        } else if runtime["stopping"] == true {
            "stopping"
        } else {
            "responding"
        };
        let checked = age
            .map(|elapsed| format!("{}s ago", elapsed.as_secs()))
            .unwrap_or_else(|| "no reply yet".into());
        let mut details = format!("Local daemon: {health}\nLast status reply: {checked}");
        if !runtime.is_object() {
            return details;
        }
        if stale {
            details.push_str("\nRuntime details: last known values");
        }
        let number = |key: &str| {
            runtime[key]
                .as_u64()
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unavailable".into())
        };
        let uptime = runtime["uptime_ms"].as_u64().unwrap_or(0) / 1000;
        details.push_str(&format!(
            "\nPID: {}\nVersion: {}\nLifecycle: {}\nIPC: {}\nIPC endpoint: {}\nUptime: {}h {:02}m {:02}s\nConnected clients: {} (includes this TUI)",
            number("pid"), runtime["version"].as_str().unwrap_or("unavailable"),
            if runtime["automatic"] == true { "automatic; exits after last client" } else { "persistent; explicitly started" },
            runtime["transport"].as_str().unwrap_or("unavailable"), runtime["endpoint"].as_str().unwrap_or("unavailable"),
            uptime / 3600, (uptime / 60) % 60, uptime % 60, number("connected_clients"),
        ));
        let jobs = |key: &str| {
            self.status[key]
                .as_u64()
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unavailable".into())
        };
        details.push_str(&format!(
            "\nWorkspace jobs: {} agents, {} queued turns, {} running turns",
            jobs("active_agents"),
            jobs("queued"),
            jobs("running")
        ));
        details
    }

    pub(in crate::tui) fn chat_cleanup_details(&self) -> Option<String> {
        let cleanup = &self.status["chat_cleanup"];
        if !cleanup.is_object() {
            return None;
        }
        let count = |field: &str| cleanup[field].as_u64().unwrap_or(0);
        let mut message = format!(
            "Web chat cleanup: {} queued, {} running, {} completed, {} failed, {} without chat links",
            count("pending"), count("running"), count("completed"), count("failed"), count("unmapped"),
        );
        if let Some(error) = cleanup["last_error"].as_str().filter(|s| !s.is_empty()) {
            message.push_str(&format!("\nLatest cleanup issue: {}", clip(error, 300)));
        }
        Some(message)
    }

    pub(in crate::tui) fn notice_chat_cleanup(&mut self) {
        let cleanup = self.status["chat_cleanup"].clone();
        let previous = std::mem::replace(&mut self.last_chat_cleanup, cleanup.clone());
        // Counts are durable totals. The first snapshot is a baseline, not a
        // notification that earlier cleanup jobs just completed again.
        if !previous.is_object() || previous == cleanup || !cleanup.is_object() {
            return;
        }
        let needs_attention = cleanup["failed"].as_u64().unwrap_or(0) > 0
            || cleanup["unmapped"].as_u64().unwrap_or(0) > 0;
        let new_issue = ["failed", "unmapped"].iter().any(|&field| {
            cleanup[field].as_u64().unwrap_or(0) > previous[field].as_u64().unwrap_or(0)
        }) || cleanup["last_error"] != previous["last_error"];
        let message = if let Some(error) = cleanup["last_error"]
            .as_str()
            .filter(|error| needs_attention && new_issue && !error.is_empty())
        {
            format!(
                "Web chat cleanup needs attention: {} · /status",
                clip(error, 240)
            )
        } else {
            self.chat_cleanup_details().unwrap_or_default()
        };
        self.log(&message);
        self.resume_notice = Some(message);
    }

    pub(in crate::tui) fn web_history_details(&self) -> Option<String> {
        let value = &self.web_history_status;
        if !value.is_object() {
            return None;
        }
        let account = clip(value["account_id"].as_str().unwrap_or("unknown"), 80);
        let state = value["state"].as_str().unwrap_or("unknown");
        let deleted = value["deleted"].as_u64().unwrap_or(0);
        let provider = self.provider_name().trim_end_matches(" Web");
        let mut message =
            format!("{provider} history cleanup ({account}): {state} · {deleted} chats deleted");
        if let Some(error) = value["error"].as_str().filter(|error| !error.is_empty()) {
            message.push_str(&format!("\nHistory cleanup issue: {}", clip(error, 300)));
        }
        Some(message)
    }

    pub(in crate::tui) fn notice_web_history(&mut self, value: Value, announce: bool) {
        let changed = self.web_history_status.is_object()
            && ["account_id", "state", "deleted", "error", "started_at"]
                .iter()
                .any(|field| self.web_history_status[*field] != value[*field]);
        let active = matches!(value["state"].as_str(), Some("pending" | "running"));
        let was_known = self.web_history_status.is_object();
        self.web_history_status = value;
        if announce || changed || !was_known && active {
            if let Some(message) = self.web_history_details() {
                self.log(&message);
            }
        }
    }

    pub(super) fn apply_status(&mut self, status: Value) -> bool {
        let was_disconnected = self.status_disconnected;
        let prev_rev = self.transcript.revision();
        let visible_changed = was_disconnected || status_visible_changed(&self.status, &status);
        self.last_status_at = Some(Instant::now());
        self.status_disconnected = false;
        let was_blocked = self.human_required();
        let previous_connection = self.daemon_summary();
        let prev_pid = self.provider_id().to_owned();
        let prev_temp_support = self.provider_temporary_support();
        let prev_login_state = self
            .last_login_status
            .get("state")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.status = status;
        // If our placeholder account was replaced by a discovered identity-anchored account
        // on the same provider, silently follow it when idle.
        if self.active.is_none() && self.has_provider() && self.account().is_none() {
            let promoted = self.status["accounts"].as_array().and_then(|accounts| {
                let active_id = self.status["active_account_id"].as_str();
                active_id
                    .and_then(|aid| {
                        accounts.iter().find(|a| {
                            a["id"].as_str() == Some(aid)
                                && a["provider"].as_str() == Some(prev_pid.as_str())
                        })
                    })
                    .or_else(|| {
                        accounts
                            .iter()
                            .find(|a| a["provider"].as_str() == Some(prev_pid.as_str()))
                    })
                    .and_then(|a| a["id"].as_str().map(str::to_owned))
            });
            if let Some(new_id) = promoted {
                self.options.account = new_id;
                self.load_model_preference();
            }
        }
        self.notice_chat_cleanup();
        let connection = self.daemon_summary();
        if connection != previous_connection {
            self.log_daemon_rows(&connection);
        }
        let next_pid = self.provider_id().to_owned();
        let next_temp_support = self.provider_temporary_support();
        if self.options.temporary
            && next_temp_support == Some(false)
            && (prev_pid != next_pid || prev_temp_support != Some(false))
        {
            self.warn_if_temporary_unsupported();
        }
        let login = self
            .account()
            .map(|account| account["login"].clone())
            .unwrap_or(Value::Null);
        self.notice_login(login.clone());
        if login["state"].as_str() == Some("ready") && prev_login_state.as_deref() != Some("ready")
        {
            let provider_count = self.status["accounts"]
                .as_array()
                .map(|accts| {
                    accts
                        .iter()
                        .filter(|a| a["provider"].as_str() == Some(next_pid.as_str()))
                        .count()
                })
                .unwrap_or(0);
            if provider_count > 1 {
                self.log(&format!(
                    "{provider_count} {} accounts available — use /account to switch.",
                    self.provider_name()
                ));
            }
        }
        if self.human_required() && !was_blocked && !self.login_in_progress() {
            let auth_required = self
                .account()
                .is_some_and(|account| account["state"] == "auth_required");
            self.log_human_action_guide(auth_required, None, false);
        } else if was_blocked
            && self
                .account()
                .is_some_and(|account| account["state"] == "ready")
            && login["state"] != "ready"
        {
            self.log("Account is available again. Review the recorded outcome, then send your draft or resume explicitly.");
        }
        let mut catalog_changed = false;
        if let Some(account) = self
            .account()
            .filter(|a| a["models"].as_array().is_some_and(|m| !m.is_empty()))
        {
            // Compare before cloning: status polls usually repeat the same catalog.
            if self.catalog != *account {
                self.catalog = account.clone();
                catalog_changed = true;
            }
        }
        visible_changed || catalog_changed || self.transcript.revision() != prev_rev
    }
}
