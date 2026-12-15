//! Adaptive daemon status polling helpers using typed proto `HostStatus`.
use crate::{cli::Client, rpc::pb};
use tokio::time::Duration;

/// Timeout for TUI `GetStatus` healthcheck polls. Kept strictly above the host's
/// provider-status probe timeout (5s local / 4s remote) so transient host stalls
/// don't race the client timeout.
pub(super) const RUNTIME_STATUS_TIMEOUT: Duration = Duration::from_secs(6);

/// Consecutive pure-timeout polls required before marking a previously healthy
/// daemon disconnected. Direct RPC/transport errors disconnect immediately.
pub(super) const CONSECUTIVE_TIMEOUT_DISCONNECT_THRESHOLD: u8 = 2;

pub(super) enum StatusPollOutcome {
    Ok(Box<pb::HostStatus>),
    TimedOut,
    Failed,
}

pub(super) async fn poll_runtime_status(client: &Client) -> StatusPollOutcome {
    match tokio::time::timeout(RUNTIME_STATUS_TIMEOUT, client.rpc.get_status(pb::Empty {})).await {
        Ok(Ok(status)) => StatusPollOutcome::Ok(Box::new(status)),
        Ok(Err(_)) => StatusPollOutcome::Failed,
        Err(_) => StatusPollOutcome::TimedOut,
    }
}

pub(super) async fn runtime_status(client: &Client) -> Option<pb::HostStatus> {
    match poll_runtime_status(client).await {
        StatusPollOutcome::Ok(status) => Some(*status),
        StatusPollOutcome::TimedOut | StatusPollOutcome::Failed => None,
    }
}

/// Decides whether a failed status poll should emit `Update::StatusDisconnected`.
pub(super) fn should_emit_status_disconnected(
    outcome: &StatusPollOutcome,
    had_status: bool,
    consecutive_timeouts: &mut u8,
) -> bool {
    match outcome {
        StatusPollOutcome::Ok(_) => {
            *consecutive_timeouts = 0;
            false
        }
        StatusPollOutcome::Failed => {
            *consecutive_timeouts = 0;
            true
        }
        StatusPollOutcome::TimedOut => {
            *consecutive_timeouts = consecutive_timeouts.saturating_add(1);
            !had_status || *consecutive_timeouts >= CONSECUTIVE_TIMEOUT_DISCONNECT_THRESHOLD
        }
    }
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
