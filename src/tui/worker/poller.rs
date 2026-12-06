//! Adaptive daemon status polling helpers using typed proto `HostStatus`.
use crate::{cli::Client, rpc::pb};
use tokio::time::Duration;

pub(super) async fn runtime_status(client: &Client) -> Option<pb::HostStatus> {
    tokio::time::timeout(Duration::from_secs(3), client.rpc.get_status(pb::Empty {}))
        .await
        .ok()?
        .ok()
}

pub(super) fn status_needs_fast_poll(status: &pb::HostStatus) -> bool {
    let account_waiting = status.accounts.iter().any(|account| {
        matches!(account.state.as_str(), "awaiting_human" | "auth_required")
            || account
                .login
                .as_ref()
                .is_some_and(|login| matches!(login.state.as_str(), "waiting" | "refreshing"))
    });
    let cleanup_active = status
        .chat_cleanup
        .as_ref()
        .is_some_and(|c| c.pending > 0 || c.running > 0);
    let has_other_active_runs = status.active_runs > 0;
    account_waiting || cleanup_active || has_other_active_runs
}

/// Long-interval daemon healthcheck when the event-driven `global_stream` is connected.
pub(super) const IDLE_STATUS_POLL_STREAMING: Duration = Duration::from_secs(45);
/// Fallback idle polling interval when `global_stream` is unavailable.
pub(super) const IDLE_STATUS_POLL_FALLBACK: Duration = Duration::from_secs(3);

pub(super) fn status_poll_interval(
    active: bool,
    status_fast: bool,
    history_active: bool,
    global_stream_connected: bool,
) -> Duration {
    if active || status_fast || history_active {
        Duration::from_secs(1)
    } else if global_stream_connected {
        IDLE_STATUS_POLL_STREAMING
    } else {
        IDLE_STATUS_POLL_FALLBACK
    }
}
