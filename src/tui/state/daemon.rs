//! Cached daemon/host proto snapshots, model catalog, usage, and peer workspace alerts.
use crate::rpc::pb;
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum WorkspaceAlertKind {
    Approval,
    Attention,
    Failed,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct WorkspaceAlert {
    pub workspace: String,
    pub kind: WorkspaceAlertKind,
}

#[derive(Default)]
pub(in crate::tui) struct DaemonState {
    pub status: Option<pb::HostStatus>,
    pub catalog: pb::ModelCatalog,
    /// Cross-workspace peer status alerts rendered in the footer. Not yet populated
    /// by daemon status/GlobalEvent streams; kept for footer rendering and tests.
    pub peer_alerts: Vec<WorkspaceAlert>,
    pub last_status_at: Option<Instant>,
    pub status_disconnected: bool,
    pub global_stream_connected: bool,
    pub remote_tls_pin: Option<String>,
    pub remote_tls_endpoint: Option<String>,
    pub last_login_status: Option<pb::LoginStatus>,
    pub last_chat_cleanup: Option<pb::ChatCleanupStatus>,
    pub web_usage: Option<pb::WebUsage>,
    pub web_usage_stale: bool,
    pub api_usage: Option<pb::ApiQuota>,
    pub api_usage_stale: bool,
    pub web_history_status: Option<pb::WebHistoryCleanupStatus>,
}

impl DaemonState {
    /// Stale threshold adapts to the worker's idle polling mode:
    /// 60s while `global_stream` is healthy (45s idle healthcheck),
    /// 5s in fallback 3s polling mode.
    pub(in crate::tui) fn status_stale_after(&self) -> Duration {
        if self.global_stream_connected {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        }
    }

    pub(in crate::tui) fn cache_account_catalog(
        &mut self,
        account_id: &str,
        catalog: &pb::ModelCatalog,
    ) {
        if let Some(status) = self.status.as_mut() {
            if let Some(acct) = status.accounts.iter_mut().find(|a| a.id == account_id) {
                acct.catalog = Some(catalog.clone());
            }
        }
    }
}
