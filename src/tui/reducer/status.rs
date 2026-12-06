use super::State;
use crate::{rpc::pb, tui::transcript::clip};
use std::time::{Duration, Instant};

fn status_visible_changed(prev: Option<&pb::HostStatus>, next: &pb::HostStatus) -> bool {
    let Some(p) = prev else {
        return true;
    };
    p.server_id != next.server_id
        || p.provider_connection != next.provider_connection
        || p.providers != next.providers
        || p.accounts != next.accounts
        || p.active_account_id != next.active_account_id
        || p.usage != next.usage
        || p.active_runs != next.active_runs
        || p.pending_interactions != next.pending_interactions
        || p.chat_cleanup != next.chat_cleanup
        || p.sandbox != next.sandbox
}

impl State {
    fn provider_connection(&self) -> Option<&pb::ProviderConnection> {
        self.daemon
            .status
            .as_ref()
            .and_then(|s| s.provider_connection.as_ref())
    }

    pub(in crate::tui) fn daemon_label(&self) -> &'static str {
        let Some(connection) = self.provider_connection() else {
            return if self.daemon.status.is_none() {
                "checking"
            } else {
                "unknown"
            };
        };
        match (connection.transport.as_str(), connection.connected) {
            ("grpc", true) => "remote",
            ("grpc", false) => "remote/offline",
            ("local", true) => "local",
            ("local", false) => "local/offline",
            _ if !connection.error.is_empty() => "offline",
            _ if self.daemon.status.is_none() => "checking",
            _ => "unknown",
        }
    }

    pub(in crate::tui) fn daemon_remote_addr(&self) -> Option<String> {
        let connection = self.provider_connection()?;
        if connection.transport != "grpc" {
            return None;
        }
        let endpoint = connection.endpoint.trim();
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
        let connection = self.provider_connection()?;
        if connection.transport != "grpc" {
            return None;
        }
        let saved = self.daemon.remote_tls_endpoint.as_deref()?;
        let pin = self.daemon.remote_tls_pin.as_deref()?;
        let norm_saved = crate::rpc::client::endpoint_description(saved);
        let norm_reported = crate::rpc::client::endpoint_description(&connection.endpoint);
        if norm_saved != "<invalid endpoint>" && norm_saved == norm_reported {
            crate::rpc::fingerprint::short_emoji_from_pin(pin)
        } else {
            None
        }
    }

    pub(in crate::tui) fn daemon_summary(&self) -> String {
        let Some(connection) = self.provider_connection() else {
            return format!("Daemon: {}", self.daemon_label());
        };
        let location = match connection.transport.as_str() {
            "grpc" => {
                let endpoint = if connection.endpoint.is_empty() {
                    "unknown endpoint"
                } else {
                    connection.endpoint.as_str()
                };
                match self.daemon_tls_emoji() {
                    Some(emoji) => format!("remote {endpoint} ({emoji})"),
                    None => format!("remote {endpoint}"),
                }
            }
            "local" => return format!("Runtime: {}", self.daemon_label()),
            _ => return format!("Daemon: {}", self.daemon_label()),
        };
        format!(
            "Daemon: {location} · {}",
            if connection.connected {
                "connected"
            } else {
                "disconnected"
            }
        )
    }

    pub(in crate::tui) fn daemon_details(&self) -> String {
        let connection = self.provider_connection();
        let transport = connection
            .map(|c| c.transport.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unavailable");
        let daemon_server = connection
            .map(|c| c.server_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unavailable");
        let workspace_server = self
            .daemon
            .status
            .as_ref()
            .map(|s| s.server_id.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("unavailable");
        let mut details = format!(
            "{}\nDaemon transport: {transport}\nDaemon server: {daemon_server}\nWorkspace server: {workspace_server}",
            self.daemon_summary(),
        );
        if let Some(conn) = connection {
            if conn.transport == "grpc" && conn.connected {
                if let Some(clients) = conn.connected_clients {
                    details.push_str(&format!(
                        "\nConnected hosts: {clients} (includes this host)"
                    ));
                }
            }
            if !conn.error.is_empty() {
                details.push_str(&format!("\nConnection error: {}", conn.error));
            }
            if conn.transport == "grpc" && !conn.connected {
                details.push_str("\nInspect saved remote settings with `vxc connect status`.");
            }
        }
        details
    }

    pub(in crate::tui) fn runtime_details(&self) -> String {
        let age = self.daemon.last_status_at.map(|at| at.elapsed());
        let stale = self.daemon.status_disconnected
            || age.is_some_and(|elapsed| elapsed > Duration::from_secs(5));
        let runtime = self.daemon.status.as_ref().and_then(|s| s.runtime.as_ref());
        let health = if self.daemon.status_disconnected {
            "disconnected"
        } else if self.daemon.last_status_at.is_none() {
            "waiting for status"
        } else if stale {
            "status is stale"
        } else if runtime.is_none() {
            "not reported"
        } else if runtime.is_some_and(|r| r.stopping) {
            "stopping"
        } else {
            "responding"
        };
        let checked = age
            .map(|elapsed| format!("{}s ago", elapsed.as_secs()))
            .unwrap_or_else(|| "no reply yet".into());
        let mut details = format!("Local daemon: {health}\nLast status reply: {checked}");
        let Some(runtime) = runtime else {
            return details;
        };
        if stale {
            details.push_str("\nRuntime details: last known values");
        }
        let uptime = runtime.uptime_ms / 1000;
        let version = if runtime.version.is_empty() {
            "unavailable"
        } else {
            runtime.version.as_str()
        };
        let transport = if runtime.transport.is_empty() {
            "unavailable"
        } else {
            runtime.transport.as_str()
        };
        let endpoint = if runtime.endpoint.is_empty() {
            "unavailable"
        } else {
            runtime.endpoint.as_str()
        };
        details.push_str(&format!(
            "\nPID: {}\nVersion: {version}\nLifecycle: {}\nIPC: {transport}\nIPC endpoint: {endpoint}\nUptime: {}h {:02}m {:02}s\nConnected clients: {} (includes this TUI)",
            runtime.pid,
            if runtime.automatic {
                "automatic; exits after last client"
            } else {
                "persistent; explicitly started"
            },
            uptime / 3600,
            (uptime / 60) % 60,
            uptime % 60,
            runtime.connected_clients,
        ));
        let active_runs = self
            .daemon
            .status
            .as_ref()
            .map(|s| s.active_runs)
            .unwrap_or(0);
        let usage = self.daemon.status.as_ref().and_then(|s| s.usage.as_ref());
        let queued = usage.map(|u| u.queued).unwrap_or(0);
        let running = usage.map(|u| u.running).unwrap_or(0);
        details.push_str(&format!(
            "\nWorkspace jobs: {active_runs} agents, {queued} queued turns, {running} running turns",
        ));
        details
    }

    pub(in crate::tui) fn chat_cleanup_details(&self) -> Option<String> {
        let cleanup = self.daemon.status.as_ref()?.chat_cleanup.as_ref()?;
        let mut message = format!(
            "Web chat cleanup: {} queued, {} running, {} completed, {} failed, {} without chat links",
            cleanup.pending, cleanup.running, cleanup.completed, cleanup.failed, cleanup.unmapped,
        );
        if !cleanup.last_error.is_empty() {
            message.push_str(&format!(
                "\nLatest cleanup issue: {}",
                clip(&cleanup.last_error, 300)
            ));
        }
        Some(message)
    }

    pub(in crate::tui) fn notice_chat_cleanup(&mut self) {
        let cleanup = self
            .daemon
            .status
            .as_ref()
            .and_then(|s| s.chat_cleanup.clone());
        let previous = std::mem::replace(&mut self.daemon.last_chat_cleanup, cleanup.clone());
        // Counts are durable totals. The first snapshot is a baseline, not a
        // notification that earlier cleanup jobs just completed again.
        let (Some(prev), Some(curr)) = (previous, cleanup) else {
            return;
        };
        if prev == curr {
            return;
        }
        let needs_attention = curr.failed > 0 || curr.unmapped > 0;
        let new_issue = curr.failed > prev.failed
            || curr.unmapped > prev.unmapped
            || curr.last_error != prev.last_error;
        let message = if needs_attention && new_issue && !curr.last_error.is_empty() {
            format!(
                "Web chat cleanup needs attention: {} · /status",
                clip(&curr.last_error, 240)
            )
        } else {
            self.chat_cleanup_details().unwrap_or_default()
        };
        self.log(&message);
        self.turn.resume_notice = Some(message);
    }

    pub(in crate::tui) fn web_history_details(&self) -> Option<String> {
        let value = self.daemon.web_history_status.as_ref()?;
        let account = if value.account_id.is_empty() {
            "unknown".into()
        } else {
            clip(&value.account_id, 80)
        };
        let state = if value.state.is_empty() {
            "unknown"
        } else {
            value.state.as_str()
        };
        let provider = self.provider_name().trim_end_matches(" Web");
        let mut message = format!(
            "{provider} history cleanup ({account}): {state} · {} chats deleted",
            value.deleted
        );
        if !value.error.is_empty() {
            message.push_str(&format!(
                "\nHistory cleanup issue: {}",
                clip(&value.error, 300)
            ));
        }
        Some(message)
    }

    pub(in crate::tui) fn notice_web_history(
        &mut self,
        value: pb::WebHistoryCleanupStatus,
        announce: bool,
    ) {
        let changed = self.daemon.web_history_status.as_ref().is_some_and(|prev| {
            prev.account_id != value.account_id
                || prev.state != value.state
                || prev.deleted != value.deleted
                || prev.error != value.error
                || prev.started_at != value.started_at
        });
        let active = matches!(value.state.as_str(), "pending" | "running");
        let was_known = self.daemon.web_history_status.is_some();
        self.daemon.web_history_status = Some(value);
        if announce || changed || !was_known && active {
            if let Some(message) = self.web_history_details() {
                self.log(&message);
            }
        }
    }

    pub(in crate::tui) fn apply_status(&mut self, status: pb::HostStatus) -> bool {
        let was_disconnected = self.daemon.status_disconnected;
        let prev_rev = self.transcript.revision();
        let visible_changed =
            was_disconnected || status_visible_changed(self.daemon.status.as_ref(), &status);
        self.daemon.last_status_at = Some(Instant::now());
        self.daemon.status_disconnected = false;
        let was_blocked = self.human_required();
        let previous_connection = self.daemon_summary();
        let prev_pid = self.provider_id().to_owned();
        let prev_temp_support = self.provider_temporary_support();
        let prev_login_state = self
            .daemon
            .last_login_status
            .as_ref()
            .map(|l| l.state.clone());
        self.daemon.status = Some(status);
        // If our placeholder account was replaced by a discovered identity-anchored account
        // on the same provider, silently follow it when idle.
        if self.turn.active.is_none() && self.has_provider() && self.account().is_none() {
            let promoted = self.daemon.status.as_ref().and_then(|s| {
                let active_id = s.active_account_id.as_deref();
                active_id
                    .and_then(|aid| {
                        s.accounts
                            .iter()
                            .find(|a| a.id == aid && a.provider == prev_pid)
                    })
                    .or_else(|| s.accounts.iter().find(|a| a.provider == prev_pid))
                    .map(|a| a.id.clone())
            });
            if let Some(new_id) = promoted {
                self.session.options.account = new_id;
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
        if self.session.options.temporary
            && next_temp_support == Some(false)
            && (prev_pid != next_pid || prev_temp_support != Some(false))
        {
            self.warn_if_temporary_unsupported();
        }
        let login = self.account().and_then(|a| a.login.clone());
        let is_login_ready = login.as_ref().is_some_and(|l| l.state == "ready");
        self.notice_login(login);
        if is_login_ready && prev_login_state.as_deref() != Some("ready") {
            let provider_count = self
                .accounts()
                .iter()
                .filter(|a| a.provider == next_pid)
                .count();
            if provider_count > 1 {
                self.log(&format!(
                    "{provider_count} {} accounts available — use /account to switch.",
                    self.provider_name()
                ));
            }
        }
        if self.human_required() && !was_blocked && !self.login_in_progress() {
            let auth_required = self.account().is_some_and(|a| a.state == "auth_required");
            self.log_human_action_guide(auth_required, None, false);
        } else if was_blocked
            && self.account().is_some_and(|a| a.state == "ready")
            && !is_login_ready
        {
            self.log("Account is available again. Review the recorded outcome, then send your draft or resume explicitly.");
        }
        let mut catalog_changed = false;
        if let Some(next_catalog) = self
            .account()
            .and_then(|a| a.catalog.as_ref())
            .filter(|c| !c.models.is_empty())
            .cloned()
        {
            if self.daemon.catalog != next_catalog {
                self.daemon.catalog = next_catalog;
                catalog_changed = true;
            }
        }
        visible_changed || catalog_changed || self.transcript.revision() != prev_rev
    }
}
