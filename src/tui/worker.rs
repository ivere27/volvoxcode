//! Async background worker bridging TUI commands to typed `volvox.v1` RPC calls.
mod poller;
pub(in crate::tui) mod stream;

use crate::{
    cli::{Client, PromptOptions},
    domain::*,
    rpc::{
        client::{RpcRequest, RpcResponse, SessionEventStream},
        pb,
    },
};
use futures_util::StreamExt;
use poller::{
    poll_runtime_status, runtime_status, should_emit_status_disconnected, status_needs_fast_poll,
    status_poll_interval, StatusPollOutcome,
};
use std::path::PathBuf;
use stream::{
    finish_if_terminal, next_reconnect_delay, open_agent_stream, open_global_stream, RunTracker,
    STREAM_RECONNECT_MAX, STREAM_RECONNECT_MIN,
};
use tokio::{
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum RefreshKind {
    Models,
    AccountSession,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::tui) struct TurnFinished {
    pub id: String,
    pub conversation_id: String,
    pub state: String,
    pub temporary: Option<bool>,
    pub final_response: String,
    pub files_changed: Vec<String>,
    pub error: Option<String>,
}

/// What persisted preference (if any) should be rolled back if a live `UpdateSession` fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum PolicyRollbackDisk {
    None,
    ExecutionPolicy,
    ShellRules,
}

/// Snapshot of TUI mode/policy state used to roll back if the daemon rejects
/// a live `UpdateSession` policy change (e.g. remote non-`LOCAL_OWNER` requesting `--yolo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) struct SessionPolicySnapshot {
    pub agent: bool,
    pub yolo: bool,
    pub yolo_toggle_armed: bool,
    pub no_shell: bool,
    pub policy: crate::agent::sandbox::ExecutionPolicy,
}

/// Identifies which feature/action initiated a generic proto unary `RpcRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::tui) enum RpcTag {
    StatusReport,
    RefreshStatus,
    Cache(crate::store::cache::Options),
    ListWorkspaces,
    Providers(Option<String>),
    Accounts(Option<String>),
    LoginPicker,
    TestProvider(String),
    RemoveProvider(String),
    SetActiveAccount(String),
    RenameAccount {
        account_id: String,
    },
    RemoveAccount(String),
    AccountSession {
        is_login: bool,
    },
    Models {
        account_id: String,
        seq: u64,
    },
    PrefetchModels {
        account_id: String,
    },
    Usage {
        account_id: String,
        seq: u64,
        full_transcript: bool,
    },
    ClearWebHistory {
        account_id: String,
    },
    WebHistoryStatus {
        account_id: String,
        announce: bool,
        report_error: bool,
    },
    BrowserControl,
    ThoughtDetail,
    TimelineItemDetail {
        session_id: String,
        block_id: crate::tui::inspector::BlockId,
        item_idx: usize,
        item_id: String,
        previous_state: crate::tui::inspector::PayloadState,
    },
    ThoughtStats,
    ThoughtsPruned,
    SyncSessionPolicy {
        session_id: String,
        seq: u64,
        requested_summary: String,
        rollback_disk: PolicyRollbackDisk,
        previous: Box<SessionPolicySnapshot>,
    },
    SubagentConfigOpen,
    SubagentConfigStatus,
    SubagentConfigMutate(crate::tui::features::subagent::SubagentConfigMutation),
    SubagentConfigSave {
        seq: u64,
        previous: Box<crate::store::SubagentConfig>,
        announce: Option<String>,
    },
    SubagentModelCatalog {
        seq: u64,
        mode: crate::tools::SubagentMode,
        account_id: String,
    },
    FireAndForget,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::tui) enum RpcMode {
    /// Awaited sequentially on the worker loop.
    Serial,
    /// Spawned concurrently so slow operations (cache/prefetch) don't block commands.
    Concurrent,
    /// Replaces & aborts any previous in-flight model/account refresh task.
    CancellableRefresh,
    /// Replaces & aborts any previous in-flight `/usage` task.
    CancellableUsage,
}

pub(in crate::tui) enum Update {
    Status(pb::HostStatus),
    StatusDisconnected,
    GlobalStreamConnected(bool),
    Rpc {
        tag: RpcTag,
        result: std::result::Result<Box<RpcResponse>, String>,
    },
    Started {
        id: String,
        conversation_id: String,
    },
    SessionEvent(pb::SessionEvent),
    Finished(TurnFinished),
    Loaded(Box<crate::session_restore::RestoredSession>),
    Conversations(Vec<ConversationSummary>),
    ConversationDeleted(String),
    ConversationDeleteError(String),
    ProviderCandidateProbed {
        seq: u64,
        ok: bool,
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
        corrected_url: Option<String>,
    },
    ProviderSaved {
        provider_id: String,
        warnings: Vec<String>,
        status: pb::HostStatus,
    },
    ProviderSaveError(String),
    AccountAdded {
        status: pb::HostStatus,
        account_id: String,
        provider_id: String,
        provider_name: String,
        login_error: Option<String>,
    },
    ProviderSetup {
        status: pb::HostStatus,
        account_id: String,
        provider_id: String,
        provider_name: String,
        opened_login: bool,
        login_error: Option<String>,
    },
    AccountSessionRefreshed {
        account_id: String,
        seq: u64,
        result: std::result::Result<pb::AccountSessionStatus, String>,
    },
    Accepted(usize),
    UploadError {
        seq: u64,
        error: String,
    },
    Error(String),
    MentionMatches {
        id: u64,
        query: String,
        matches: Vec<super::mentions::MentionMatch>,
        total: usize,
    },
    #[cfg_attr(not(feature = "tree-sitter"), allow(dead_code))]
    HighlightReady {
        key: super::highlight::HighlightKey,
        doc: Option<std::sync::Arc<super::highlight::HighlightedDoc>>,
    },
    ThoughtsList {
        items: Vec<ThoughtSummaryRecord>,
        total: u64,
    },
    AllUsage {
        seq: u64,
        result: std::result::Result<AllUsageSnapshot, String>,
    },
}

#[derive(Clone, Debug)]
pub(in crate::tui) struct AllUsageSnapshot {
    pub entries: Vec<super::usage::AllUsageEntry>,
    pub routes: Option<crate::store::SubagentConfig>,
}

pub(in crate::tui) enum Command {
    /// Generic proto-SSOT unary RPC dispatched directly via `RpcClient::dispatch`.
    Rpc {
        tag: RpcTag,
        req: Box<RpcRequest>,
        mode: RpcMode,
    },
    Pace(crate::gemini::HumanPace),
    Start(
        Box<AgentRequest>,
        Vec<crate::input::AttachmentSource>,
        crate::agent::sandbox::ExecutionPolicy,
        u64,
    ),
    Steer {
        id: String,
        message: String,
        attachments: Vec<crate::input::AttachmentSource>,
        account: String,
        policy: crate::agent::sandbox::ExecutionPolicy,
        seq: u64,
    },
    CancelUpload,
    SelectWorkspace(Option<String>),
    SetActiveSession(Option<String>),
    ListConversations(PathBuf, String),
    LoadConversation(String, PromptOptions),
    DeleteConversation(String, PromptOptions),
    RefreshAccountSession {
        account_id: String,
        seq: u64,
    },
    OpenAccountLogin {
        account_id: String,
    },
    CancelRefresh,
    CancelUsage,
    FetchAllUsage {
        seq: u64,
    },
    ProbeProviderCandidate {
        seq: u64,
        request: pb::TestProviderRequest,
        fallback_v1_url: Option<String>,
    },
    SaveProvider {
        provider_id: String,
        upsert_provider: pb::UpsertProviderRequest,
        extra_account: Option<pb::UpsertAccountRequest>,
    },
    SetupProvider {
        provider_id: String,
        provider_name: String,
        open_login: bool,
    },
    AddAccount {
        provider_id: String,
        provider_name: String,
        account_id: Option<String>,
        label: Option<String>,
        open_login: bool,
    },
    ListThoughts(ListThoughtsFilter),
    SearchMentions {
        id: u64,
        workspace: PathBuf,
        query: String,
        recent: Vec<super::preferences::RecentMention>,
    },
}

impl Update {
    pub(in crate::tui) fn rpc(
        tag: RpcTag,
        result: std::result::Result<RpcResponse, String>,
    ) -> Self {
        Self::Rpc {
            tag,
            result: result.map(Box::new),
        }
    }
}

impl Command {
    pub(in crate::tui) fn rpc(tag: RpcTag, req: RpcRequest) -> Self {
        Self::Rpc {
            tag,
            req: Box::new(req),
            mode: RpcMode::Serial,
        }
    }

    pub(in crate::tui) fn rpc_concurrent(tag: RpcTag, req: RpcRequest) -> Self {
        Self::Rpc {
            tag,
            req: Box::new(req),
            mode: RpcMode::Concurrent,
        }
    }

    pub(in crate::tui) fn rpc_refresh(tag: RpcTag, req: RpcRequest) -> Self {
        Self::Rpc {
            tag,
            req: Box::new(req),
            mode: RpcMode::CancellableRefresh,
        }
    }

    pub(in crate::tui) fn rpc_usage(tag: RpcTag, req: RpcRequest) -> Self {
        Self::Rpc {
            tag,
            req: Box::new(req),
            mode: RpcMode::CancellableUsage,
        }
    }

    pub(in crate::tui) fn attachments(&self) -> &[crate::input::AttachmentSource] {
        match self {
            Command::Start(_, attachments, _, _) => attachments,
            Command::Steer { attachments, .. } => attachments,
            _ => &[],
        }
    }
}

/// Owns the command queue; on exit (or abort) it releases temp files of
/// commands that were queued but never processed.
struct WorkerQueue(mpsc::Receiver<Command>);
impl Drop for WorkerQueue {
    fn drop(&mut self) {
        self.0.close();
        while let Ok(command) = self.0.try_recv() {
            crate::input::cleanup_temp_attachments(command.attachments());
        }
    }
}

struct UploadOutcome {
    gen: u64,
    seq: u64,
    kind: UploadOutcomeKind,
}

enum UploadOutcomeKind {
    Start {
        request: Box<AgentRequest>,
        workspace_id: Option<String>,
        remote_slots: Vec<crate::input::AttachmentSource>,
        result: Result<crate::cli::UploadAttachmentsResult>,
    },
    Steer {
        id: String,
        message: String,
        remote_slots: Vec<crate::input::AttachmentSource>,
        result: Result<crate::cli::UploadAttachmentsResult>,
    },
}

fn cancel_upload(
    upload_gen: &mut u64,
    upload_task: &mut Option<(u64, tokio::task::JoinHandle<()>)>,
) {
    *upload_gen = upload_gen.wrapping_add(1);
    if let Some((_, handle)) = upload_task.take() {
        handle.abort();
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_upload_task(
    client: &Client,
    upload_gen: &mut u64,
    upload_task: &mut Option<(u64, tokio::task::JoinHandle<()>)>,
    upload_tx: &mpsc::Sender<UploadOutcome>,
    account: String,
    attachments: Vec<crate::input::AttachmentSource>,
    policy: crate::agent::sandbox::ExecutionPolicy,
    seq: u64,
    make_kind: impl FnOnce(
            Vec<crate::input::AttachmentSource>,
            Result<crate::cli::UploadAttachmentsResult>,
        ) -> UploadOutcomeKind
        + Send
        + 'static,
) {
    cancel_upload(upload_gen, upload_task);
    let my_gen = *upload_gen;
    let remote_slots: Vec<crate::input::AttachmentSource> = attachments
        .iter()
        .filter(|a| a.is_remote())
        .cloned()
        .collect();
    // Captured by the future itself so aborting before the first poll still cleans up TempFiles.
    struct SpawnTempGuard(Vec<crate::input::AttachmentSource>);
    impl Drop for SpawnTempGuard {
        fn drop(&mut self) {
            if !self.0.is_empty() {
                crate::input::cleanup_temp_attachments(&self.0);
            }
        }
    }
    let spawn_temp_guard = SpawnTempGuard(
        attachments
            .iter()
            .filter(|a| a.is_temp())
            .cloned()
            .collect(),
    );
    let client_cloned = client.clone();
    let upload_tx_cloned = upload_tx.clone();
    *upload_task = Some((
        my_gen,
        tokio::spawn(async move {
            let _spawn_temp_guard = spawn_temp_guard;
            let result = client_cloned
                .upload_attachments_async(&account, attachments, &policy)
                .await;
            let _ = upload_tx_cloned
                .send(UploadOutcome {
                    gen: my_gen,
                    seq,
                    kind: make_kind(remote_slots, result),
                })
                .await;
        }),
    ));
}

pub(in crate::tui) async fn worker(
    client: Client,
    rx: mpsc::Receiver<Command>,
    tx: mpsc::Sender<Update>,
) {
    let mut queue = WorkerQueue(rx);
    let mut active = None::<String>;
    let mut selected_workspace_id = None::<String>;
    let mut after = 0i64;
    let mut run_tracker = RunTracker::default();
    let mut event_stream = None::<SessionEventStream>;
    let mut reconnect_at = None::<Instant>;
    let mut reconnect_delay = STREAM_RECONNECT_MIN;
    let mut global_seq = 0i64;
    let mut global_stream = open_global_stream(&client, 0).await.ok();
    let _ = tx.try_send(Update::GlobalStreamConnected(global_stream.is_some()));
    let mut global_reconnect_at = if global_stream.is_none() {
        Some(Instant::now() + STREAM_RECONNECT_MAX)
    } else {
        None
    };
    let mut last_error = String::new();
    let mut history_poll = None::<String>;
    let mut history_error = String::new();
    let mut status_fast = true;
    let mut had_status = false;
    let mut consecutive_status_timeouts: u8 = 0;
    let mut next_status_at = Instant::now();
    let mut refresh_task = None::<tokio::task::JoinHandle<()>>;
    let mut usage_task = None::<tokio::task::JoinHandle<()>>;
    let mut upload_gen: u64 = 0;
    let mut upload_task = None::<(u64, tokio::task::JoinHandle<()>)>;
    let (upload_tx, mut upload_rx) = mpsc::channel::<UploadOutcome>(4);
    let (lease_tx, lease_rx) = tokio::sync::watch::channel::<Option<String>>(None);
    let lease_task = spawn_session_lease_task(client.rpc.clone(), lease_rx);

    loop {
        tokio::select! {
            maybe_cmd = queue.0.recv() => {
                let Some(command) = maybe_cmd else {
                    break;
                };
                let global_connected = global_stream.is_some();
                let result: Result<()> = async {
                    match command {
                        Command::Rpc { tag, req, mode } => {
                            match mode {
                                RpcMode::Concurrent => {
                                    let rpc = client.rpc.clone();
                                    let tx = tx.clone();
                                    tokio::spawn(async move {
                                        let result = rpc
                                            .dispatch(*req)
                                            .await
                                            .map_err(|e| e.to_string());
                                        let _ = tx.send(Update::rpc(tag, result)).await;
                                    });
                                }
                                RpcMode::CancellableRefresh => {
                                    if let Some(handle) = refresh_task.take() {
                                        handle.abort();
                                    }
                                    let rpc = client.rpc.clone();
                                    let tx = tx.clone();
                                    refresh_task = Some(tokio::spawn(async move {
                                        let result = rpc
                                            .dispatch(*req)
                                            .await
                                            .map_err(|e| e.to_string());
                                        let _ = tx.send(Update::rpc(tag, result)).await;
                                    }));
                                }
                                RpcMode::CancellableUsage => {
                                    if let Some(handle) = usage_task.take() {
                                        handle.abort();
                                    }
                                    let rpc = client.rpc.clone();
                                    let tx = tx.clone();
                                    usage_task = Some(tokio::spawn(async move {
                                        let result = rpc
                                            .dispatch(*req)
                                            .await
                                            .map_err(|e| e.to_string());
                                        let _ = tx.send(Update::rpc(tag, result)).await;
                                    }));
                                }
                                RpcMode::Serial => {
                                    let dispatch_res = if matches!(tag, RpcTag::StatusReport) {
                                        match runtime_status(&client).await {
                                            Some(status) => {
                                                had_status = true;
                                                consecutive_status_timeouts = 0;
                                                status_fast = status_needs_fast_poll(&status);
                                                next_status_at = Instant::now()
                                                    + status_poll_interval(
                                                        active.is_some(),
                                                        status_fast,
                                                        history_poll.is_some(),
                                                        global_connected,
                                                    );
                                                Ok(RpcResponse::GetStatus(status))
                                            }
                                            None => {
                                                status_fast = true;
                                                next_status_at = Instant::now()
                                                    + status_poll_interval(
                                                        active.is_some(),
                                                        status_fast,
                                                        history_poll.is_some(),
                                                        global_connected,
                                                    );
                                                Err("status unavailable".into())
                                            }
                                        }
                                    } else {
                                        client.rpc.dispatch(*req).await.map_err(|e| e.to_string())
                                    };
                                    // Update background history poller when ClearWebHistory / WebHistoryStatus complete.
                                    match (&tag, &dispatch_res) {
                                        (RpcTag::ClearWebHistory { account_id }, Ok(_)) => {
                                            history_poll = Some(account_id.clone());
                                            history_error.clear();
                                            next_status_at = Instant::now() + Duration::from_secs(1);
                                        }
                                        (
                                            RpcTag::WebHistoryStatus { account_id, .. },
                                            Ok(RpcResponse::GetWebHistoryCleanup(status)),
                                        ) => {
                                            history_poll = matches!(
                                                status.state.as_str(),
                                                "pending" | "running"
                                            )
                                            .then(|| account_id.clone());
                                            history_error.clear();
                                        }
                                        _ => {}
                                    }
                                    if matches!(tag, RpcTag::FireAndForget) {
                                        if let Err(err) = dispatch_res {
                                            let _ = tx.send(Update::Error(err)).await;
                                        }
                                    } else {
                                        let _ = tx.send(Update::rpc(tag, dispatch_res)).await;
                                    }
                                }
                            }
                        }
                        Command::Pace(pace) => client.rpc.set_pace(pace).await?,
                        Command::Start(request, attachments, policy, seq) => {
                            let workspace_id = selected_workspace_id.clone();
                            let account = request.account_id.clone();
                            spawn_upload_task(
                                &client,
                                &mut upload_gen,
                                &mut upload_task,
                                &upload_tx,
                                account,
                                attachments,
                                policy,
                                seq,
                                move |remote_slots, result| UploadOutcomeKind::Start {
                                    request,
                                    workspace_id,
                                    remote_slots,
                                    result,
                                },
                            );
                        }
                        Command::Steer {
                            id,
                            message,
                            attachments,
                            account,
                            policy,
                            seq,
                        } => {
                            spawn_upload_task(
                                &client,
                                &mut upload_gen,
                                &mut upload_task,
                                &upload_tx,
                                account,
                                attachments,
                                policy,
                                seq,
                                move |remote_slots, result| UploadOutcomeKind::Steer {
                                    id,
                                    message,
                                    remote_slots,
                                    result,
                                },
                            );
                        }
                        Command::CancelUpload => {
                            cancel_upload(&mut upload_gen, &mut upload_task);
                        }
                        Command::SelectWorkspace(ws_id) => {
                            cancel_upload(&mut upload_gen, &mut upload_task);
                            selected_workspace_id = ws_id;
                        }
                        Command::SetActiveSession(session_id) => {
                            lease_tx.send_if_modified(|current| {
                                if *current != session_id {
                                    *current = session_id;
                                    true
                                } else {
                                    false
                                }
                            });
                        }
                        Command::ListConversations(path, account) => {
                            let list = client
                                .conversations_in_workspace_async(
                                    selected_workspace_id.as_deref(),
                                    &path,
                                    &account,
                                )
                                .await?;
                            let _ = tx.send(Update::Conversations(list)).await;
                        }
                        Command::DeleteConversation(id, options) => {
                            cancel_upload(&mut upload_gen, &mut upload_task);
                            let update = match client
                                .delete_conversation_async(&id, &options.workspace, &options.account)
                                .await
                            {
                                Ok(()) => Update::ConversationDeleted(id),
                                Err(error) => Update::ConversationDeleteError(error.to_string()),
                            };
                            let _ = tx.send(update).await;
                        }
                        Command::LoadConversation(id, mut options) => {
                            cancel_upload(&mut upload_gen, &mut upload_task);
                            let restored = client
                                .restore_session_async(&id, &options.workspace, &options.account)
                                .await?;
                            options.inherit_session(&restored)?;
                            if restored.is_active() {
                                let session_id = restored.session.id.clone();
                                let start_seq = restored.last_seq.max(0);
                                let active_run = restored.session.active_run_id.clone();
                                active = Some(session_id.clone());
                                after = start_seq;
                                run_tracker = RunTracker {
                                    run_id: active_run,
                                    start_seq,
                                    ..RunTracker::default()
                                };
                                reconnect_delay = STREAM_RECONNECT_MIN;
                                match open_agent_stream(
                                    &client,
                                    &session_id,
                                    after,
                                    run_tracker.run_id.as_deref(),
                                )
                                .await
                                {
                                    Ok(stream) => {
                                        event_stream = Some(stream);
                                        reconnect_at = None;
                                    }
                                    Err(_) => {
                                        event_stream = None;
                                        reconnect_at = Some(Instant::now());
                                    }
                                }
                            } else {
                                active = None;
                                run_tracker = RunTracker::default();
                                event_stream = None;
                                reconnect_at = None;
                            }
                            let active_session_id = restored
                                .is_active()
                                .then(|| restored.session.id.clone());
                            let _ = tx.send(Update::Loaded(Box::new(restored))).await;
                            if let Some(session_id) = active_session_id {
                                if let Ok(true) = finish_if_terminal(
                                    &client,
                                    &session_id,
                                    &mut run_tracker,
                                    &tx,
                                )
                                .await
                                {
                                    active = None;
                                    event_stream = None;
                                    reconnect_at = None;
                                    run_tracker = RunTracker::default();
                                }
                            }
                        }
                        Command::RefreshAccountSession { account_id, seq } => {
                            if let Some(handle) = refresh_task.take() {
                                handle.abort();
                            }
                            let rpc = client.rpc.clone();
                            let tx = tx.clone();
                            refresh_task = Some(tokio::spawn(async move {
                                let res = async {
                                    rpc.refresh_catalog(pb::AccountRef {
                                        account_id: account_id.clone(),
                                    })
                                    .await?;
                                    rpc.get_account_session(pb::AccountRef {
                                        account_id: account_id.clone(),
                                    })
                                    .await
                                }
                                .await;
                                let _ = tx
                                    .send(Update::AccountSessionRefreshed {
                                        account_id,
                                        seq,
                                        result: res.map_err(|e| e.to_string()),
                                    })
                                    .await;
                            }));
                        }
                        Command::OpenAccountLogin { account_id } => {
                            client
                                .rpc
                                .open_login(pb::AccountRef {
                                    account_id: account_id.clone(),
                                })
                                .await?;
                            let session = client
                                .rpc
                                .get_account_session(pb::AccountRef { account_id })
                                .await?;
                            status_fast = true;
                            next_status_at = Instant::now() + Duration::from_millis(500);
                            let _ = tx
                                .send(Update::rpc(
                                    RpcTag::AccountSession { is_login: true },
                                    Ok(RpcResponse::GetAccountSession(session)),
                                ))
                                .await;
                        }
                        Command::CancelRefresh => {
                            if let Some(handle) = refresh_task.take() {
                                handle.abort();
                            }
                        }
                        Command::CancelUsage => {
                            if let Some(handle) = usage_task.take() {
                                handle.abort();
                            }
                        }
                        Command::FetchAllUsage { seq } => {
                            if let Some(handle) = usage_task.take() {
                                handle.abort();
                            }
                            let rpc = client.rpc.clone();
                            let tx = tx.clone();
                            usage_task = Some(tokio::spawn(async move {
                                let result = fetch_all_usage(rpc).await;
                                let _ = tx.send(Update::AllUsage { seq, result }).await;
                            }));
                        }
                        Command::ProbeProviderCandidate {
                            seq,
                            request,
                            fallback_v1_url,
                        } => {
                            let rpc = client.rpc.clone();
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                let primary = rpc.test_provider(request.clone()).await;
                                let (res, corrected_url) = match primary {
                                    Ok(r) if r.ok => (Ok(r), None),
                                    primary_res => {
                                        if let Some(v1_url) = fallback_v1_url {
                                            let mut retry_req = request;
                                            if let Some(
                                                pb::test_provider_request::Target::Candidate(
                                                    ref mut cand,
                                                ),
                                            ) = retry_req.target
                                            {
                                                if let Some(ref mut prov) = cand.provider {
                                                    match prov.config {
                                                        Some(
                                                            pb::provider_spec::Config::OpenaiCompat(
                                                                ref mut cfg,
                                                            ),
                                                        ) => cfg.base_url = v1_url.clone(),
                                                        Some(
                                                            pb::provider_spec::Config::AnthropicApi(
                                                                ref mut cfg,
                                                            ),
                                                        ) => cfg.base_url = v1_url.clone(),
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            match rpc.test_provider(retry_req).await {
                                                Ok(r) if r.ok => (Ok(r), Some(v1_url)),
                                                _ => (primary_res, None),
                                            }
                                        } else {
                                            (primary_res, None)
                                        }
                                    }
                                };
                                let update = match res {
                                    Ok(r) => Update::ProviderCandidateProbed {
                                        seq,
                                        ok: r.ok,
                                        latency_ms: r.latency_ms,
                                        models: r.discovered_models,
                                        detail: r.detail,
                                        corrected_url,
                                    },
                                    Err(err) => Update::ProviderCandidateProbed {
                                        seq,
                                        ok: false,
                                        latency_ms: 0,
                                        models: Vec::new(),
                                        detail: err.to_string(),
                                        corrected_url: None,
                                    },
                                };
                                let _ = tx.send(update).await;
                            });
                        }
                        Command::SaveProvider {
                            provider_id,
                            upsert_provider,
                            extra_account,
                        } => {
                            let result: Result<Vec<String>> = async {
                                let info = client.rpc.upsert_provider(upsert_provider).await?;
                                if let Some(acct_req) = extra_account {
                                    client.rpc.upsert_account(acct_req).await?;
                                }
                                Ok(info.warnings)
                            }
                            .await;
                            match result {
                                Ok(warnings) => {
                                    let status = client.rpc.get_status(pb::Empty {}).await?;
                                    let _ = tx
                                        .send(Update::ProviderSaved {
                                            provider_id,
                                            warnings,
                                            status,
                                        })
                                        .await;
                                }
                                Err(err) => {
                                    let _ = tx
                                        .send(Update::ProviderSaveError(err.to_string()))
                                        .await;
                                }
                            }
                        }
                        Command::AddAccount {
                            provider_id,
                            provider_name,
                            account_id,
                            label,
                            open_login,
                        } => {
                            let created = client
                                .rpc
                                .upsert_account(pb::UpsertAccountRequest {
                                    id: account_id,
                                    provider: provider_id.clone(),
                                    label,
                                    identity: None,
                                    credentials: None,
                                    set_active: true,
                                })
                                .await?;
                            let account_id = created.id;
                            let login_error = if open_login {
                                status_fast = true;
                                client
                                    .rpc
                                    .open_login(pb::AccountRef {
                                        account_id: account_id.clone(),
                                    })
                                    .await
                                    .err()
                                    .map(|e| e.to_string())
                            } else {
                                None
                            };
                            let status = client.rpc.get_status(pb::Empty {}).await?;
                            let _ = tx
                                .send(Update::AccountAdded {
                                    status,
                                    account_id,
                                    provider_id,
                                    provider_name,
                                    login_error,
                                })
                                .await;
                        }
                        Command::SetupProvider {
                            provider_id,
                            provider_name,
                            open_login,
                        } => {
                            let created = client
                                .rpc
                                .ensure_provider_account(pb::ProviderRef {
                                    id: provider_id.clone(),
                                })
                                .await?;
                            let account_id = created.id;
                            if account_id.is_empty() {
                                return Err(ServiceError::invalid("created account missing id"));
                            }
                            let _ = client
                                .rpc
                                .set_active_account(pb::AccountRef {
                                    account_id: account_id.clone(),
                                })
                                .await;
                            let login_error = if open_login {
                                client
                                    .rpc
                                    .open_login(pb::AccountRef {
                                        account_id: account_id.clone(),
                                    })
                                    .await
                                    .err()
                                    .map(|e| e.to_string())
                            } else {
                                None
                            };
                            let status = client.rpc.get_status(pb::Empty {}).await?;
                            if open_login {
                                status_fast = true;
                            }
                            let _ = tx
                                .send(Update::ProviderSetup {
                                    status,
                                    account_id,
                                    provider_id,
                                    provider_name,
                                    opened_login: open_login,
                                    login_error,
                                })
                                .await;
                        }
                        Command::ListThoughts(mut filter) => {
                            if let Some(ref ws) = filter.workspace {
                                if !ws.starts_with("ws_") {
                                    if let Ok(resolved) = client
                                        .rpc
                                        .workspace()
                                        .resolve_local_workspace(
                                            pb::ResolveLocalWorkspaceRequest {
                                                root_path: ws.clone(),
                                                create_if_missing: false,
                                            },
                                        )
                                        .await
                                    {
                                        filter.workspace = Some(resolved.id);
                                    }
                                }
                            }
                            let (items, total) = client.list_thoughts_async(&filter).await?;
                            let first_id = items.first().map(|item| item.id.clone());
                            let _ = tx.send(Update::ThoughtsList { items, total }).await;
                            if let Some(id) = first_id {
                                if let Ok(detail) = client
                                    .rpc
                                    .get_thought(pb::ThoughtRef { id })
                                    .await
                                {
                                    let _ = tx
                                        .send(Update::rpc(
                                            RpcTag::ThoughtDetail,
                                            Ok(RpcResponse::GetThought(detail)),
                                        ))
                                        .await;
                                }
                            }
                        }
                        Command::SearchMentions { .. } => {
                            // Handled directly by MentionSearchHandle in TerminalSink.
                        }
                    }
                    Ok(())
                }
                .await;
                if let Err(e) = result {
                    if tx.send(Update::Error(e.to_string())).await.is_err() {
                        break;
                    }
                }
            }
            Some(outcome) = upload_rx.recv() => {
                if outcome.gen != upload_gen {
                    continue;
                }
                upload_task = None;
                let result: Result<()> = async {
                    match outcome.kind {
                        UploadOutcomeKind::Start {
                            mut request,
                            workspace_id,
                            remote_slots,
                            result,
                        } => {
                            let uploaded = result?;
                            crate::input::resolve_slot_markers(
                                &mut request.task,
                                &remote_slots,
                                &uploaded.renamed_slots,
                            );
                            let artifact_count = uploaded.artifact_ids.len();
                            request.artifacts = uploaded.artifact_ids;
                            let started = client
                                .start_agent_in_workspace_async(
                                    *request,
                                    workspace_id.as_deref(),
                                    "tui:local",
                                )
                                .await?;
                            active = Some(started.id.clone());
                            after = started.seq;
                            run_tracker = RunTracker {
                                run_id: started.run_id.clone(),
                                start_seq: started.seq,
                                ..RunTracker::default()
                            };
                            reconnect_delay = STREAM_RECONNECT_MIN;
                            match open_agent_stream(
                                &client,
                                &started.id,
                                after,
                                run_tracker.run_id.as_deref(),
                            )
                            .await
                            {
                                Ok(stream) => {
                                    event_stream = Some(stream);
                                    reconnect_at = None;
                                }
                                Err(_) => {
                                    event_stream = None;
                                    reconnect_at = Some(Instant::now());
                                }
                            }
                            let _ = tx.send(Update::Accepted(artifact_count)).await;
                            let _ = tx
                                .send(Update::Started {
                                    id: started.id.clone(),
                                    conversation_id: started.conversation_id,
                                })
                                .await;
                            if let Ok(true) =
                                finish_if_terminal(&client, &started.id, &mut run_tracker, &tx)
                                    .await
                            {
                                active = None;
                                event_stream = None;
                                reconnect_at = None;
                                run_tracker = RunTracker::default();
                            }
                        }
                        UploadOutcomeKind::Steer {
                            id,
                            mut message,
                            remote_slots,
                            result,
                        } => {
                            let uploaded = result?;
                            crate::input::resolve_slot_markers(
                                &mut message,
                                &remote_slots,
                                &uploaded.renamed_slots,
                            );
                            let artifact_count = uploaded.artifact_ids.len();
                            let mut parts = vec![pb::ContentPart {
                                kind: Some(pb::content_part::Kind::Text(message)),
                            }];
                            for art_id in uploaded.artifact_ids {
                                parts.push(pb::ContentPart {
                                    kind: Some(pb::content_part::Kind::Artifact(
                                        pb::ArtifactPart {
                                            artifact_id: art_id,
                                            name: String::new(),
                                            mime: String::new(),
                                            size: 0,
                                        },
                                    )),
                                });
                            }
                            client
                                .rpc
                                .session()
                                .send_input(pb::SendInputRequest {
                                    session_id: id,
                                    idempotency_key: crate::domain::id("tui"),
                                    origin: Some(pb::InputOrigin {
                                        channel_id: "tui:local".into(),
                                        actor_id: "owner".into(),
                                        actor_name: "Owner".into(),
                                        external_message_id: None,
                                    }),
                                    parts,
                                    busy_policy: pb::BusyPolicy::Steer as i32,
                                    model_override: None,
                                })
                                .await?;
                            let _ = tx.send(Update::Accepted(artifact_count)).await;
                        }
                    }
                    Ok(())
                }
                .await;
                let seq = outcome.seq;
                if let Err(e) = result {
                    if tx
                        .send(Update::UploadError {
                            seq,
                            error: e.to_string(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            maybe_item = async {
                match event_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(id) = active.clone() else {
                    event_stream = None;
                    reconnect_at = None;
                    continue;
                };
                match maybe_item {
                    Some(Ok(raw)) => {
                        reconnect_delay = STREAM_RECONNECT_MIN;
                        last_error.clear();
                        if !raw.ephemeral && raw.seq > after {
                            after = raw.seq;
                        }
                        let (should_forward, is_terminal) = run_tracker.observe(&raw);
                        if should_forward && tx.send(Update::SessionEvent(raw)).await.is_err() {
                            break;
                        }
                        if is_terminal {
                            event_stream = None;
                            match finish_if_terminal(&client, &id, &mut run_tracker, &tx).await {
                                Ok(true) => {
                                    active = None;
                                    run_tracker = RunTracker::default();
                                    reconnect_at = None;
                                }
                                Ok(false) => {
                                    reconnect_at = Some(Instant::now() + reconnect_delay);
                                    reconnect_delay = next_reconnect_delay(reconnect_delay);
                                }
                                Err(e) => {
                                    let msg = e.to_string();
                                    if msg != last_error
                                        && tx.try_send(Update::Error(msg.clone())).is_ok()
                                    {
                                        last_error = msg;
                                    }
                                    reconnect_at = Some(Instant::now() + reconnect_delay);
                                    reconnect_delay = next_reconnect_delay(reconnect_delay);
                                }
                            }
                        }
                    }
                    Some(Err(e)) => {
                        event_stream = None;
                        match finish_if_terminal(&client, &id, &mut run_tracker, &tx).await {
                            Ok(true) => {
                                active = None;
                                run_tracker = RunTracker::default();
                                reconnect_at = None;
                                last_error.clear();
                            }
                            Ok(false) => {
                                let msg = e.to_string();
                                if msg != last_error
                                    && tx.try_send(Update::Error(msg.clone())).is_ok()
                                {
                                    last_error = msg;
                                }
                                reconnect_at = Some(Instant::now() + reconnect_delay);
                                reconnect_delay = next_reconnect_delay(reconnect_delay);
                            }
                            Err(err) => {
                                let msg = err.to_string();
                                if msg != last_error
                                    && tx.try_send(Update::Error(msg.clone())).is_ok()
                                {
                                    last_error = msg;
                                }
                                reconnect_at = Some(Instant::now() + reconnect_delay);
                                reconnect_delay = next_reconnect_delay(reconnect_delay);
                            }
                        }
                    }
                    None => {
                        event_stream = None;
                        match finish_if_terminal(&client, &id, &mut run_tracker, &tx).await {
                            Ok(true) => {
                                active = None;
                                run_tracker = RunTracker::default();
                                reconnect_at = None;
                                last_error.clear();
                            }
                            Ok(false) => {
                                reconnect_at = Some(Instant::now() + reconnect_delay);
                                reconnect_delay = next_reconnect_delay(reconnect_delay);
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                if msg != last_error
                                    && tx.try_send(Update::Error(msg.clone())).is_ok()
                                {
                                    last_error = msg;
                                }
                                reconnect_at = Some(Instant::now() + reconnect_delay);
                                reconnect_delay = next_reconnect_delay(reconnect_delay);
                            }
                        }
                    }
                }
            }
            maybe_global = async {
                match global_stream.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match maybe_global {
                    Some(Ok(ev)) => {
                        if ev.global_seq > global_seq {
                            global_seq = ev.global_seq;
                        }
                        if matches!(
                            ev.payload,
                            Some(
                                pb::global_event::Payload::WorkspaceChanged(_)
                                    | pb::global_event::Payload::SessionChanged(_)
                                    | pb::global_event::Payload::InteractionRequested(_)
                                    | pb::global_event::Payload::InteractionResolved(_)
                                    | pb::global_event::Payload::AccountAttention(_)
                            )
                        ) {
                            next_status_at = Instant::now();
                        }
                    }
                    Some(Err(_)) | None => {
                        global_stream = None;
                        let _ = tx.try_send(Update::GlobalStreamConnected(false));
                        global_reconnect_at = Some(Instant::now() + STREAM_RECONNECT_MAX);
                        let fallback_deadline = Instant::now()
                            + status_poll_interval(
                                active.is_some(),
                                status_fast,
                                history_poll.is_some(),
                                false,
                            );
                        next_status_at = next_status_at.min(fallback_deadline);
                    }
                }
            }
            _ = async {
                match global_reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                global_reconnect_at = None;
                match open_global_stream(&client, global_seq).await {
                    Ok(stream) => {
                        global_stream = Some(stream);
                        let _ = tx.try_send(Update::GlobalStreamConnected(true));
                        next_status_at = Instant::now();
                    }
                    Err(_) => global_reconnect_at = Some(Instant::now() + STREAM_RECONNECT_MAX),
                }
            }
            _ = async {
                match reconnect_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                reconnect_at = None;
                if let Some(id) = active.clone() {
                    match finish_if_terminal(&client, &id, &mut run_tracker, &tx).await {
                        Ok(true) => {
                            active = None;
                            run_tracker = RunTracker::default();
                            event_stream = None;
                            last_error.clear();
                        }
                        Ok(false) => match open_agent_stream(
                            &client,
                            &id,
                            after,
                            run_tracker.run_id.as_deref(),
                        )
                        .await
                        {
                            Ok(stream) => {
                                event_stream = Some(stream);
                                reconnect_delay = STREAM_RECONNECT_MIN;
                                last_error.clear();
                            }
                            Err(e) => {
                                let msg = e.to_string();
                                if msg != last_error
                                    && tx.try_send(Update::Error(msg.clone())).is_ok()
                                {
                                    last_error = msg;
                                }
                                reconnect_at = Some(Instant::now() + reconnect_delay);
                                reconnect_delay = next_reconnect_delay(reconnect_delay);
                            }
                        },
                        Err(e) => {
                            let msg = e.to_string();
                            if msg != last_error
                                && tx.try_send(Update::Error(msg.clone())).is_ok()
                            {
                                last_error = msg;
                            }
                            reconnect_at = Some(Instant::now() + reconnect_delay);
                            reconnect_delay = next_reconnect_delay(reconnect_delay);
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(next_status_at) => {
                let outcome = poll_runtime_status(&client).await;
                let maybe_update = match outcome {
                    StatusPollOutcome::Ok(status) => {
                        had_status = true;
                        consecutive_status_timeouts = 0;
                        status_fast = status_needs_fast_poll(&status);
                        Some(Update::Status(*status))
                    }
                    other => {
                        status_fast = true;
                        should_emit_status_disconnected(
                            &other,
                            had_status,
                            &mut consecutive_status_timeouts,
                        )
                        .then_some(Update::StatusDisconnected)
                    }
                };
                if let Some(update) = maybe_update {
                    let _ = tx.try_send(update);
                }
                if let Some(account_id) = history_poll.clone() {
                    match client
                        .rpc
                        .get_web_history_cleanup(pb::AccountRef {
                            account_id: account_id.clone(),
                        })
                        .await
                    {
                        Ok(status) => {
                            let finished =
                                !matches!(status.state.as_str(), "pending" | "running");
                            if tx
                                .try_send(Update::rpc(
                                    RpcTag::WebHistoryStatus {
                                        account_id,
                                        announce: false,
                                        report_error: false,
                                    },
                                    Ok(RpcResponse::GetWebHistoryCleanup(status)),
                                ))
                                .is_ok()
                            {
                                history_error.clear();
                                if finished {
                                    history_poll = None;
                                }
                            }
                        }
                        Err(error) => {
                            let error = error.to_string();
                            if error != history_error
                                && tx
                                    .try_send(Update::rpc(
                                        RpcTag::WebHistoryStatus {
                                            account_id,
                                            announce: false,
                                            report_error: true,
                                        },
                                        Err(error.clone()),
                                    ))
                                    .is_ok()
                            {
                                history_error = error;
                            }
                        }
                    }
                }
                next_status_at = Instant::now()
                    + status_poll_interval(
                        active.is_some(),
                        status_fast,
                        history_poll.is_some(),
                        global_stream.is_some(),
                    );
            }
        }
    }
    if let Some((_, handle)) = upload_task.take() {
        handle.abort();
        let _ = handle.await;
    }
    drop(lease_tx);
    lease_task.abort();
    drop(queue);
}

fn spawn_session_lease_task(
    rpc: crate::rpc::client::RpcClient,
    mut rx: tokio::sync::watch::Receiver<Option<String>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut delay = STREAM_RECONNECT_MIN;
        loop {
            let started = Instant::now();
            let (tx, mpsc_rx) = mpsc::channel::<pb::SessionLeaseUpdate>(16);
            let initial: Vec<String> = rx.borrow_and_update().clone().into_iter().collect();
            if tx
                .send(pb::SessionLeaseUpdate {
                    session_ids: initial,
                })
                .await
                .is_err()
            {
                break;
            }
            let mut rx_fwd = rx.clone();
            let forwarder = tokio::spawn(async move {
                while rx_fwd.changed().await.is_ok() {
                    let session_ids: Vec<String> =
                        rx_fwd.borrow_and_update().clone().into_iter().collect();
                    if tx
                        .send(pb::SessionLeaseUpdate { session_ids })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            let _ = rpc
                .hold_sessions(tokio_stream::wrappers::ReceiverStream::new(mpsc_rx))
                .await;
            forwarder.abort();
            if rx.has_changed().is_err() {
                break;
            }
            if started.elapsed() >= Duration::from_secs(5) {
                delay = STREAM_RECONNECT_MIN;
            }
            tokio::select! {
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = tokio::time::sleep(delay) => {}
            }
            delay = next_reconnect_delay(delay);
        }
    })
}

const ALL_USAGE_ACCOUNT_TIMEOUT: Duration = Duration::from_secs(45);

fn account_usage_skip_reason(
    acct: &pb::AccountStatus,
    provider: Option<&pb::ProviderInfo>,
) -> Option<&'static str> {
    if matches!(acct.state.as_str(), "paused" | "disabled") {
        return Some("paused");
    }
    let is_api = provider.is_some_and(|p| p.transport == pb::ProviderTransport::Api as i32);
    if is_api {
        let allow_anonymous = provider.is_some_and(|p| p.allow_anonymous);
        if !acct.credentials_configured && !allow_anonymous {
            return Some("no credentials");
        }
        return None;
    }
    let supports_web_usage = provider
        .and_then(|p| p.capabilities.as_ref())
        .is_some_and(|c| c.web_usage);
    if !supports_web_usage {
        return Some("unsupported");
    }
    if acct.state == "awaiting_human" {
        return Some("verify required");
    }
    if acct
        .login
        .as_ref()
        .is_some_and(|l| matches!(l.state.as_str(), "waiting" | "refreshing"))
    {
        return Some("signing in");
    }
    if acct.state == "auth_required" {
        return Some("login needed");
    }
    let logged_in =
        acct.state == "ready" || acct.login.as_ref().is_some_and(|l| l.state == "ready");
    if !logged_in {
        return Some("login needed");
    }
    None
}

async fn fetch_all_usage(
    rpc: crate::rpc::client::RpcClient,
) -> std::result::Result<AllUsageSnapshot, String> {
    let (status_res, routes_res) = tokio::join!(
        rpc.dispatch(RpcRequest::GetStatus(pb::Empty {})),
        rpc.dispatch(RpcRequest::GetSubagentConfig(pb::Empty {})),
    );
    let status = match status_res {
        Ok(RpcResponse::GetStatus(s)) => s,
        Ok(_) => return Err("unexpected status response".into()),
        Err(e) => return Err(e.to_string()),
    };
    let routes = match routes_res {
        Ok(RpcResponse::GetSubagentConfig(proto)) => {
            Some(crate::store::SubagentConfig::from_proto(proto))
        }
        _ => None,
    };

    let futs = status.accounts.iter().map(|acct| {
        let provider = status.providers.iter().find(|p| p.id == acct.provider);
        let provider_id = acct.provider.clone();
        let provider_name = provider
            .map(|p| p.name.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| super::reducer::fallback_provider_display_name(&acct.provider))
            .to_owned();
        let account_id = acct.id.clone();
        let account_label = acct
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                acct.identity
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or(&acct.id)
            .to_owned();
        let skip = account_usage_skip_reason(acct, provider);
        let rpc = rpc.clone();
        async move {
            let outcome = if let Some(reason) = skip {
                super::usage::AllUsageOutcome::Skipped(reason.to_owned())
            } else {
                match tokio::time::timeout(
                    ALL_USAGE_ACCOUNT_TIMEOUT,
                    rpc.dispatch(RpcRequest::GetAccountUsage(pb::AccountRef {
                        account_id: account_id.clone(),
                    })),
                )
                .await
                {
                    Ok(Ok(RpcResponse::GetAccountUsage(usage))) => {
                        super::usage::AllUsageOutcome::Usage(Box::new(usage))
                    }
                    Ok(Ok(_)) => {
                        super::usage::AllUsageOutcome::Error("unexpected usage response".into())
                    }
                    Ok(Err(e)) => super::usage::AllUsageOutcome::Error(e.to_string()),
                    Err(_) => super::usage::AllUsageOutcome::Error("timed out".into()),
                }
            };
            super::usage::AllUsageEntry {
                account_id,
                account_label,
                provider_id,
                provider_name,
                outcome,
            }
        }
    });

    let entries = futures_util::future::join_all(futs).await;
    Ok(AllUsageSnapshot { entries, routes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_reconnect_backs_off_bounded_to_two_seconds() {
        let mut delay = STREAM_RECONNECT_MIN;
        let mut seen = vec![];
        for _ in 0..7 {
            delay = next_reconnect_delay(delay);
            seen.push(delay.as_millis());
        }
        assert_eq!(seen, [100, 200, 400, 800, 1600, 2000, 2000]);
    }

    #[test]
    fn status_poll_is_fast_only_while_something_is_pending() {
        assert_eq!(
            status_poll_interval(false, false, false, false),
            Duration::from_secs(3)
        );
        assert_eq!(
            status_poll_interval(false, false, false, true),
            Duration::from_secs(45)
        );
        assert_eq!(
            status_poll_interval(true, false, false, true),
            Duration::from_secs(1)
        );
        assert_eq!(
            status_poll_interval(false, true, false, true),
            Duration::from_secs(1)
        );
        assert_eq!(
            status_poll_interval(false, false, true, true),
            Duration::from_secs(1)
        );
        assert_eq!(
            status_poll_interval(true, false, false, false),
            Duration::from_secs(1)
        );
        assert!(status_needs_fast_poll(&pb::HostStatus {
            chat_cleanup: Some(pb::ChatCleanupStatus {
                pending: 1,
                ..Default::default()
            }),
            ..Default::default()
        }));
        assert!(status_needs_fast_poll(&pb::HostStatus {
            accounts: vec![pb::AccountStatus {
                state: "ready".into(),
                login: Some(pb::LoginStatus {
                    state: "waiting".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            ..Default::default()
        }));
        assert!(status_needs_fast_poll(&pb::HostStatus {
            active_runs: 1,
            ..Default::default()
        }));
        assert!(!status_needs_fast_poll(&pb::HostStatus {
            accounts: vec![pb::AccountStatus {
                state: "ready".into(),
                ..Default::default()
            }],
            chat_cleanup: Some(pb::ChatCleanupStatus::default()),
            ..Default::default()
        }));
    }

    #[test]
    fn run_tracker_forwards_typed_session_events_and_filters_prior_turns() {
        let mut tracker = RunTracker {
            run_id: Some("run_2".into()),
            start_seq: 3,
            ..RunTracker::default()
        };

        let stale_item = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 2,
            at_ms: 10,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::ItemAdded(pb::TimelineItem {
                id: "itm_2".into(),
                session_id: "ses_1".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 10,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text("Turn 1 answer".into())),
                        }],
                        ..Default::default()
                    },
                )),
            })),
        };
        assert_eq!(tracker.observe(&stale_item), (false, false));
        assert!(tracker.final_response.is_empty());

        let stale_stage = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 0,
            at_ms: 11,
            ephemeral: true,
            payload: Some(pb::session_event::Payload::StageUpdate(pb::StageUpdate {
                run_id: "run_1".into(),
                stage: "thinking".into(),
                detail: "old".into(),
            })),
        };
        assert_eq!(tracker.observe(&stale_stage), (false, false));

        let live_stage = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 0,
            at_ms: 12,
            ephemeral: true,
            payload: Some(pb::session_event::Payload::StageUpdate(pb::StageUpdate {
                run_id: "run_2".into(),
                stage: "thinking".into(),
                detail: "Gemini Web thinking (4s): Planning".into(),
            })),
        };
        assert_eq!(tracker.observe(&live_stage), (true, false));

        let turn2_item = pb::SessionEvent {
            session_id: "ses_1".into(),
            seq: 4,
            at_ms: 20,
            ephemeral: false,
            payload: Some(pb::session_event::Payload::ItemAdded(pb::TimelineItem {
                id: "itm_4".into(),
                session_id: "ses_1".into(),
                seq: 4,
                run_id: Some("run_2".into()),
                created_at_ms: 20,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Text("Turn 2 answer".into())),
                        }],
                        ..Default::default()
                    },
                )),
            })),
        };
        assert_eq!(tracker.observe(&turn2_item), (true, false));
        assert_eq!(tracker.final_response, "Turn 2 answer");
    }

    #[test]
    fn account_usage_skip_reason_handles_disabled_auth_and_login_states() {
        let web_provider = pb::ProviderInfo {
            id: "claude-web".into(),
            transport: pb::ProviderTransport::Web as i32,
            capabilities: Some(pb::ProviderCapabilities {
                web_usage: true,
                ..Default::default()
            }),
            ..Default::default()
        };
        let web_no_usage = pb::ProviderInfo {
            id: "custom-web".into(),
            transport: pb::ProviderTransport::Web as i32,
            capabilities: Some(pb::ProviderCapabilities {
                web_usage: false,
                ..Default::default()
            }),
            ..Default::default()
        };
        let api_provider = pb::ProviderInfo {
            id: "deepseek".into(),
            transport: pb::ProviderTransport::Api as i32,
            ..Default::default()
        };
        let anon_api = pb::ProviderInfo {
            id: "ollama".into(),
            transport: pb::ProviderTransport::Api as i32,
            allow_anonymous: true,
            ..Default::default()
        };

        // Both "disabled" (daemon PauseAccount) and "paused" skip as paused.
        for state in ["disabled", "paused"] {
            let acct = pb::AccountStatus {
                state: state.into(),
                credentials_configured: true,
                login: Some(pb::LoginStatus {
                    state: "ready".into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert_eq!(
                account_usage_skip_reason(&acct, Some(&web_provider)),
                Some("paused")
            );
            assert_eq!(
                account_usage_skip_reason(&acct, Some(&api_provider)),
                Some("paused")
            );
        }

        // auth_required skips even if stale login.state == "ready".
        let auth_req = pb::AccountStatus {
            state: "auth_required".into(),
            login: Some(pb::LoginStatus {
                state: "ready".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            account_usage_skip_reason(&auth_req, Some(&web_provider)),
            Some("login needed")
        );

        // Active sign-in skips even when account state is "ready".
        for login_state in ["waiting", "refreshing"] {
            let signing_in = pb::AccountStatus {
                state: "ready".into(),
                login: Some(pb::LoginStatus {
                    state: login_state.into(),
                    ..Default::default()
                }),
                ..Default::default()
            };
            assert_eq!(
                account_usage_skip_reason(&signing_in, Some(&web_provider)),
                Some("signing in")
            );
        }

        // awaiting_human and unsupported web providers.
        let verify = pb::AccountStatus {
            state: "awaiting_human".into(),
            ..Default::default()
        };
        assert_eq!(
            account_usage_skip_reason(&verify, Some(&web_provider)),
            Some("verify required")
        );
        let ready_web = pb::AccountStatus {
            state: "ready".into(),
            ..Default::default()
        };
        assert_eq!(
            account_usage_skip_reason(&ready_web, Some(&web_provider)),
            None
        );
        assert_eq!(
            account_usage_skip_reason(&ready_web, Some(&web_no_usage)),
            Some("unsupported")
        );

        // API credentials vs allow_anonymous.
        let no_creds = pb::AccountStatus {
            state: "ready".into(),
            credentials_configured: false,
            ..Default::default()
        };
        assert_eq!(
            account_usage_skip_reason(&no_creds, Some(&api_provider)),
            Some("no credentials")
        );
        assert_eq!(account_usage_skip_reason(&no_creds, Some(&anon_api)), None);
        let with_creds = pb::AccountStatus {
            credentials_configured: true,
            ..no_creds
        };
        assert_eq!(
            account_usage_skip_reason(&with_creds, Some(&api_provider)),
            None
        );
    }

    #[test]
    fn status_disconnect_debounces_single_timeout_but_reports_errors_immediately() {
        let mut timeouts = 0u8;

        // Direct RPC/transport failure always disconnects immediately.
        assert!(should_emit_status_disconnected(
            &StatusPollOutcome::Failed,
            true,
            &mut timeouts
        ));
        assert_eq!(timeouts, 0);

        // Initial timeout before any healthy status disconnects immediately.
        assert!(should_emit_status_disconnected(
            &StatusPollOutcome::TimedOut,
            false,
            &mut timeouts
        ));

        // After a healthy status, a single timeout is debounced; two consecutive timeouts disconnect.
        timeouts = 0;
        assert!(!should_emit_status_disconnected(
            &StatusPollOutcome::TimedOut,
            true,
            &mut timeouts
        ));
        assert_eq!(timeouts, 1);
        assert!(should_emit_status_disconnected(
            &StatusPollOutcome::TimedOut,
            true,
            &mut timeouts
        ));
        assert_eq!(timeouts, 2);

        // A successful poll resets the timeout streak.
        assert!(!should_emit_status_disconnected(
            &StatusPollOutcome::Ok(Box::default()),
            true,
            &mut timeouts
        ));
        assert_eq!(timeouts, 0);
        assert!(!should_emit_status_disconnected(
            &StatusPollOutcome::TimedOut,
            true,
            &mut timeouts
        ));
        assert_eq!(timeouts, 1);
    }

    #[tokio::test]
    async fn cancel_upload_advances_generation_and_aborts_running_task() {
        let dir = tempfile::tempdir().unwrap();
        let temp_file = dir.path().join("pending.patch");
        std::fs::write(&temp_file, "diff").unwrap();
        let attachments = vec![crate::input::AttachmentSource::TempFile {
            path: temp_file.clone(),
            name: "pending.patch".into(),
            mime: Some("text/plain"),
            cleanup_dir: Some(dir.path().to_path_buf()),
        }];

        // Case 1: abort before first poll (guard captured outside async body).
        let pre_dir = tempfile::tempdir().unwrap();
        let pre_file = pre_dir.path().join("pre-poll.patch");
        std::fs::write(&pre_file, "diff").unwrap();
        let pre_guard = {
            struct Guard(Vec<crate::input::AttachmentSource>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    crate::input::cleanup_temp_attachments(&self.0);
                }
            }
            Guard(vec![crate::input::AttachmentSource::TempFile {
                path: pre_file.clone(),
                name: "pre-poll.patch".into(),
                mime: Some("text/plain"),
                cleanup_dir: Some(pre_dir.path().to_path_buf()),
            }])
        };
        let mut upload_gen = 0u64;
        let pre_handle = tokio::spawn(async move {
            let _guard = pre_guard;
            std::future::pending::<()>().await;
        });
        let pre_abort = pre_handle.abort_handle();
        let mut upload_task = Some((upload_gen, pre_handle));
        cancel_upload(&mut upload_gen, &mut upload_task);
        assert_eq!(upload_gen, 1);
        assert!(upload_task.is_none());
        while !pre_abort.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(!pre_file.exists());

        // Case 2: abort after task has entered async body.
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let handle = tokio::spawn(async move {
            struct Guard(Vec<crate::input::AttachmentSource>);
            impl Drop for Guard {
                fn drop(&mut self) {
                    crate::input::cleanup_temp_attachments(&self.0);
                }
            }
            let _guard = Guard(attachments);
            let _ = entered_tx.send(());
            std::future::pending::<()>().await;
        });
        entered_rx.await.unwrap();
        let abort_check = handle.abort_handle();
        upload_task = Some((upload_gen, handle));

        cancel_upload(&mut upload_gen, &mut upload_task);
        assert_eq!(upload_gen, 2);
        assert!(upload_task.is_none());
        // Wait for the aborted task to finalize Drop.
        while !abort_check.is_finished() {
            tokio::task::yield_now().await;
        }
        assert!(!temp_file.exists());
    }
}
