//! Async background worker bridging TUI commands to RPC/service calls.
use crate::{
    cli::{Client, PromptOptions},
    domain::*,
    rpc::{
        client::{GlobalEventStream, SessionEventStream},
        codec, pb,
    },
};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf};
use tokio::{
    sync::mpsc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RefreshKind {
    Models,
    AccountSession,
}

pub(super) enum UsageOutcome {
    Web(Value),
    Api(Box<super::usage::ApiUsageReport>),
    Error(String),
}

pub(super) enum Update {
    Status(Value),
    StatusReport(Option<Value>),
    StatusDisconnected,
    Started {
        id: String,
        conversation_id: String,
    },
    Event(crate::domain::Event),
    Finished(Value),
    Loaded(ConversationRecord),
    Conversations(Vec<ConversationSummary>),
    ConversationDeleted(String),
    ConversationDeleteError(String),
    WebHistoryQueued(Value),
    WebHistoryStatus(Value, bool),
    WebHistoryError(String, bool),
    ModelsCached {
        account_id: String,
        catalog: Value,
    },
    WebUsage(Value),
    WebUsageError(String),
    ApiUsage(super::usage::ApiUsageReport),
    UsageResult {
        account_id: String,
        seq: u64,
        outcome: Box<UsageOutcome>,
    },
    Cache(crate::rpc::pb::CacheReport, crate::store::cache::Options),
    CacheError(String),
    AccountSession(Value),
    RefreshResult {
        account_id: String,
        seq: u64,
        kind: RefreshKind,
        result: std::result::Result<Value, String>,
    },
    BrowserControl(String),
    LoginOpened(Value),
    LoginPicker(Value),
    Providers(Value, Option<String>),
    ProviderTested {
        provider_id: String,
        ok: bool,
        latency_ms: u64,
        models: Vec<String>,
        detail: String,
    },
    ProviderRemoved {
        provider_id: String,
        status: Value,
    },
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
        status: Value,
    },
    ProviderSaveError(String),
    Accounts(Value, Option<String>),
    ActiveAccountSet {
        status: Value,
        account_id: String,
    },
    AccountAdded {
        status: Value,
        account_id: String,
        provider_id: String,
        provider_name: String,
        login_error: Option<String>,
    },
    AccountRenamed {
        account_id: String,
        label: Option<String>,
        status: Value,
    },
    AccountRemoved {
        account_id: String,
        status: Value,
    },
    ProviderSetup {
        status: Value,
        account_id: String,
        provider_id: String,
        provider_name: String,
        opened_login: bool,
        login_error: Option<String>,
    },
    Accepted(usize),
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
    ThoughtDetail(ThoughtDetailRecord),
    ThoughtStats(ThoughtStatsRecord),
    ThoughtsPruned(PruneThoughtsResultRecord),
    Workspaces(Vec<pb::Workspace>),
    UserQuestion {
        interaction_id: String,
        prompt: pb::UserQuestionPrompt,
    },
}

pub(super) enum Command {
    Status,
    Cache(crate::store::cache::Options),
    Pace(crate::gemini::HumanPace),
    Start(AgentRequest, Vec<PathBuf>, Vec<PathBuf>),
    Steer {
        id: String,
        message: String,
        files: Vec<PathBuf>,
        temp_files: Vec<PathBuf>,
        account: String,
    },
    Cancel(String),
    ApproveTool {
        #[allow(dead_code)]
        id: String,
        approval_id: String,
        approved: bool,
        remember_shell_allow: Vec<String>,
    },
    ListWorkspaces,
    SelectWorkspace(Option<String>),
    RespondUserQuestion {
        interaction_id: String,
        selected_option_ids: Vec<String>,
        free_text: Option<String>,
    },
    List(PathBuf, String),
    DeleteConversation(String, PromptOptions),
    ClearWebHistory(String),
    WebHistoryStatus(String, bool),
    Load(String, PromptOptions),
    Models {
        account: String,
        refresh: bool,
        seq: u64,
    },
    RefreshAccountSession {
        account_id: String,
        seq: u64,
    },
    CancelModels,
    CancelUsage,
    PrefetchModels(String),
    Providers(Option<String>),
    TestProvider(String),
    ProbeProviderCandidate {
        seq: u64,
        request: crate::rpc::pb::TestProviderRequest,
        fallback_v1_url: Option<String>,
    },
    SaveProvider {
        provider_id: String,
        upsert_provider: crate::rpc::pb::UpsertProviderRequest,
        extra_account: Option<crate::rpc::pb::UpsertAccountRequest>,
    },
    RemoveProvider(String),
    Accounts(Option<String>),
    SetActiveAccount(String),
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
    RenameAccount {
        account_id: String,
        provider_id: String,
        label: String,
    },
    RemoveAccount(String),
    Usage {
        account: String,
        seq: u64,
    },
    AccountSession {
        account_id: String,
        action: String,
    },
    LoginPicker,
    BrowserControl(crate::rpc::pb::BrowserControlRequest),
    SearchMentions {
        id: u64,
        workspace: PathBuf,
        query: String,
        recent: Vec<super::preferences::RecentMention>,
    },
    ListThoughts(ListThoughtsFilter),
    GetThought(String),
    ThoughtStats {
        workspace: Option<String>,
        days: Option<u32>,
    },
    PruneThoughts {
        days: Option<u32>,
        dry_run: bool,
    },
}

impl Command {
    pub(super) fn temp_files(&self) -> &[PathBuf] {
        match self {
            Command::Start(_, _, temp_files) => temp_files,
            Command::Steer { temp_files, .. } => temp_files,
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
            crate::input::cleanup_temp_files(command.temp_files());
        }
    }
}

/// Exponential reconnect backoff if `WatchAgentEvents` disconnects while a turn is active.
const STREAM_RECONNECT_MIN: Duration = Duration::from_millis(50);
const STREAM_RECONNECT_MAX: Duration = Duration::from_secs(2);

fn next_reconnect_delay(current: Duration) -> Duration {
    (current * 2).min(STREAM_RECONNECT_MAX)
}

async fn runtime_status(client: &Client) -> Option<Value> {
    tokio::time::timeout(
        Duration::from_secs(3),
        client.rpc.get_status(crate::rpc::pb::Empty {}),
    )
    .await
    .ok()?
    .ok()
    .map(crate::rpc::codec::status_from)
}

fn status_needs_fast_poll(status: &Value) -> bool {
    let account_waiting = status["accounts"].as_array().is_some_and(|accounts| {
        accounts.iter().any(|account| {
            matches!(
                account["state"].as_str(),
                Some("awaiting_human" | "auth_required")
            ) || matches!(
                account["login"]["state"].as_str(),
                Some("waiting" | "refreshing")
            )
        })
    });
    let cleanup_active = status["chat_cleanup"]["pending"].as_u64().unwrap_or(0) > 0
        || status["chat_cleanup"]["running"].as_u64().unwrap_or(0) > 0;
    let has_workspace_alerts = status["workspace_alerts"]
        .as_array()
        .is_some_and(|alerts| !alerts.is_empty());
    let has_other_active_agents = status["active_agents"].as_u64().unwrap_or(0) > 0;
    account_waiting || cleanup_active || has_workspace_alerts || has_other_active_agents
}

fn status_poll_interval(active: bool, status_fast: bool, history_active: bool) -> Duration {
    if active || status_fast || history_active {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(3)
    }
}

#[derive(Default)]
struct RunTracker {
    run_id: Option<String>,
    start_seq: i64,
    call_meta: HashMap<String, (usize, usize, String)>,
    last_run: Option<pb::RunStatusChanged>,
    final_response: String,
    files_changed: Vec<String>,
    last_usage: Option<pb::TokenUsage>,
}

impl RunTracker {
    fn matches_run(&self, run_id: &str) -> bool {
        match self.run_id.as_deref() {
            Some(expected) if !expected.is_empty() && !run_id.is_empty() => run_id == expected,
            _ => true,
        }
    }
}

fn parse_call_id(call_id: &str) -> (usize, usize) {
    if let Some(rest) = call_id.strip_prefix('s') {
        if let Some((s, c)) = rest.split_once("_c") {
            if let (Ok(step), Ok(idx)) = (s.parse::<usize>(), c.parse::<usize>()) {
                return (step, idx);
            }
        }
    }
    (0, 0)
}

fn join_part_texts(parts: &[pb::ContentPart]) -> String {
    parts
        .iter()
        .filter_map(|p| match p.kind.as_ref() {
            Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn finish_if_terminal(
    client: &Client,
    id: &str,
    _after: &mut i64,
    tracker: &mut RunTracker,
    tx: &mpsc::Sender<Update>,
) -> Result<bool> {
    let session = client.agent_async(id).await?;
    let run_terminal = tracker.last_run.as_ref().is_some_and(|r| {
        matches!(
            pb::RunState::try_from(r.state),
            Ok(pb::RunState::Completed)
                | Ok(pb::RunState::MaxSteps)
                | Ok(pb::RunState::Cancelled)
                | Ok(pb::RunState::Failed)
                | Ok(pb::RunState::Interrupted)
        )
    });
    if run_terminal
        || (session.status != pb::SessionStatus::Running as i32
            && session.status != pb::SessionStatus::WaitingInteraction as i32)
    {
        if tracker.final_response.is_empty() {
            if let Ok(page) = client
                .rpc
                .session()
                .get_timeline(pb::GetTimelineRequest {
                    session_id: id.to_owned(),
                    before_seq: None,
                    after_seq: (tracker.start_seq > 0).then_some(tracker.start_seq),
                    limit: 20,
                })
                .await
            {
                for item in page.items.into_iter().rev() {
                    if item.seq > 0 && item.seq <= tracker.start_seq {
                        continue;
                    }
                    if item
                        .run_id
                        .as_deref()
                        .is_some_and(|rid| !tracker.matches_run(rid))
                    {
                        continue;
                    }
                    if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                        tracker.final_response = join_part_texts(&a.parts);
                        if tracker.files_changed.is_empty() {
                            tracker.files_changed = a.files_changed;
                        }
                        if tracker.last_usage.is_none() {
                            tracker.last_usage = a.usage;
                        }
                        break;
                    }
                }
            }
        }
        let state = match tracker.last_run.as_ref() {
            Some(r) => crate::core::model::run_state_str(r.state).to_string(),
            None if session.status == pb::SessionStatus::Error as i32 => "failed".to_string(),
            None => "completed".to_string(),
        };
        let error = tracker
            .last_run
            .as_ref()
            .and_then(|r| r.error.as_ref())
            .map(|e| Value::String(e.message.clone()))
            .unwrap_or(Value::Null);
        let session_mode = if session.temporary {
            "temporary"
        } else {
            "chat"
        };
        let usage = tracker
            .last_usage
            .as_ref()
            .map(|u| {
                json!({
                    "input_tokens": u.input_tokens,
                    "output_tokens": u.output_tokens,
                    "cached_tokens": u.cached_tokens,
                    "reasoning_tokens": u.reasoning_tokens,
                })
            })
            .unwrap_or(Value::Null);
        let job = json!({
            "id": session.id,
            "conversation_id": session.id,
            "state": state,
            "last_seq": session.last_seq,
            "session_mode": session_mode,
            "request": {
                "session_mode": session_mode,
            },
            "result": {
                "final_response": tracker.final_response,
                "files_changed": tracker.files_changed,
                "usage": usage,
            },
            "error": error,
        });
        let _ = tx.send(Update::Finished(job)).await;
        return Ok(true);
    }
    Ok(false)
}

async fn open_agent_stream(
    client: &Client,
    id: &str,
    after: i64,
    run_id: Option<&str>,
) -> Result<SessionEventStream> {
    client
        .rpc
        .subscribe_session(pb::SubscribeSessionRequest {
            session_id: id.to_owned(),
            start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(after)),
            include_ephemeral: true,
            run_id: run_id.map(str::to_owned),
        })
        .await
}

async fn open_global_stream(client: &Client, after_global_seq: i64) -> Result<GlobalEventStream> {
    client
        .rpc
        .subscribe_global(pb::SubscribeGlobalRequest {
            workspace_ids: Vec::new(),
            after_global_seq: (after_global_seq > 0).then_some(after_global_seq),
        })
        .await
}

fn project_session_event(
    ev: pb::SessionEvent,
    tracker: &mut RunTracker,
) -> Option<(Option<crate::domain::Event>, bool)> {
    let seq = ev.seq;
    let at = ev.at_ms;
    let sid = ev.session_id;
    match ev.payload? {
        pb::session_event::Payload::TextDelta(d) => {
            if !tracker.matches_run(&d.run_id) {
                return None;
            }
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "model_chunk".into(),
                    data: json!({"step": d.step, "text": d.text}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ThoughtDelta(d) => {
            if !tracker.matches_run(&d.run_id) {
                return None;
            }
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "thought_delta".into(),
                    data: json!({"step": d.step, "block_index": d.block_index, "text": d.text}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ThoughtRedacted(d) => {
            if !tracker.matches_run(&d.run_id) {
                return None;
            }
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "thought_redacted".into(),
                    data: json!({"step": d.step, "block_index": d.block_index, "bytes": d.bytes}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::StageUpdate(s) => {
            if !tracker.matches_run(&s.run_id) {
                return None;
            }
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "browser_stage".into(),
                    data: json!({"stage": s.stage, "detail": s.detail}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ToolStarted(t) => {
            if !tracker.matches_run(&t.run_id) {
                return None;
            }
            let (parsed_step, index) = parse_call_id(&t.call_id);
            let step = if t.step > 0 {
                t.step as usize
            } else {
                parsed_step
            };
            tracker
                .call_meta
                .insert(t.call_id.clone(), (step, index, t.tool_name.clone()));
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "tool_started".into(),
                    data: json!({
                        "step": step,
                        "index": index,
                        "tool": t.tool_name,
                        "args": serde_json::from_str::<Value>(&t.args_json).unwrap_or(json!({}))
                    }),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ToolOutputDelta(d) => {
            if !tracker.matches_run(&d.run_id) {
                return None;
            }
            let (step, index) = tracker
                .call_meta
                .get(&d.call_id)
                .map(|(s, i, _)| (*s, *i))
                .unwrap_or_else(|| parse_call_id(&d.call_id));
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "tool_output_chunk".into(),
                    data: json!({"step": step, "index": index, "stream": d.stream, "text": d.text}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ToolFinished(t) => {
            if !tracker.matches_run(&t.run_id) {
                return None;
            }
            let (step, index, tool) =
                tracker
                    .call_meta
                    .get(&t.call_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        let (s, i) = parse_call_id(&t.call_id);
                        (s, i, "tool".to_string())
                    });
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "tool_finished".into(),
                    data: json!({
                        "step": step,
                        "index": index,
                        "tool": tool,
                        "ok": t.ok,
                        "output": t.output_preview,
                        "elapsed_ms": t.elapsed_ms
                    }),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::SubagentProgress(p) => {
            if !tracker.matches_run(&p.run_id) {
                return None;
            }
            let ev = match p.phase.as_str() {
                "started" => crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "subagent_started".into(),
                    data: json!({
                        "id": p.subagent_id,
                        "label": p.label,
                        "task": p.detail,
                    }),
                    at,
                },
                "completed" | "failed" => crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "subagent_finished".into(),
                    data: json!({
                        "id": p.subagent_id,
                        "label": p.label,
                        "ok": p.phase == "completed",
                        "elapsed_ms": 0,
                    }),
                    at,
                },
                _ => crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "subagent_progress".into(),
                    data: json!({
                        "id": p.subagent_id,
                        "label": p.label,
                        "phase": p.phase,
                        "detail": p.detail,
                    }),
                    at,
                },
            };
            Some((Some(ev), false))
        }
        pb::session_event::Payload::InteractionRequested(ix) => {
            let (source, calls) = match ix.prompt {
                Some(pb::interaction::Prompt::ToolApproval(p)) => (
                    p.source_label,
                    p.calls
                        .into_iter()
                        .map(|c| {
                            json!({
                                "tool": c.tool_name,
                                "args": serde_json::from_str::<Value>(&c.args_json)
                                    .unwrap_or(json!({}))
                            })
                        })
                        .collect::<Vec<_>>(),
                ),
                Some(pb::interaction::Prompt::UserQuestion(q)) => (
                    None,
                    vec![
                        json!({"tool": "ask_user", "args": {"question": q.question, "options": q.options}}),
                    ],
                ),
                _ => (None, Vec::new()),
            };
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "tool_approval_requested".into(),
                    data: json!({"id": ix.id, "step": 0, "source": source, "calls": calls}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::InteractionResolved(ix) => {
            let approved = match ix.resolution.and_then(|r| r.decision) {
                Some(pb::interaction_resolution::Decision::ToolApproval(d)) => matches!(
                    pb::ApprovalAction::try_from(d.action),
                    Ok(pb::ApprovalAction::AllowOnce)
                        | Ok(pb::ApprovalAction::AllowSession)
                        | Ok(pb::ApprovalAction::AllowWorkspace)
                ),
                _ => true,
            };
            Some((
                Some(crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "tool_approval_resolved".into(),
                    data: json!({"id": ix.id, "approved": approved}),
                    at,
                }),
                false,
            ))
        }
        pb::session_event::Payload::ItemAdded(item) => {
            if item.seq > 0 && item.seq <= tracker.start_seq {
                return None;
            }
            if item
                .run_id
                .as_deref()
                .is_some_and(|rid| !tracker.matches_run(rid))
            {
                return None;
            }
            match item.body {
                Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                    let text = join_part_texts(&a.parts);
                    if !text.is_empty() {
                        tracker.final_response = text.clone();
                    }
                    if !a.files_changed.is_empty() {
                        tracker.files_changed = a.files_changed;
                    }
                    if a.usage.is_some() {
                        tracker.last_usage = a.usage;
                    }
                    if text.is_empty() {
                        None
                    } else {
                        Some((
                            Some(crate::domain::Event {
                                sequence: seq,
                                run_id: sid,
                                kind: "model_response".into(),
                                data: json!({"step": 1, "text": text}),
                                at,
                            }),
                            false,
                        ))
                    }
                }
                Some(pb::timeline_item::Body::UserMessage(u)) => {
                    let channel = u
                        .origin
                        .as_ref()
                        .map(|o| o.channel_id.as_str())
                        .unwrap_or("");
                    if !channel.is_empty()
                        && !channel.starts_with("tui:")
                        && !channel.starts_with("cli:")
                    {
                        let actor = u
                            .origin
                            .as_ref()
                            .map(|o| o.actor_name.as_str())
                            .unwrap_or("");
                        let text = join_part_texts(&u.parts);
                        if !text.is_empty() {
                            return Some((
                                Some(crate::domain::Event {
                                    sequence: seq,
                                    run_id: sid,
                                    kind: "remote_user_message".into(),
                                    data: json!({"channel": channel, "actor": actor, "text": text}),
                                    at,
                                }),
                                false,
                            ));
                        }
                    }
                    None
                }
                Some(pb::timeline_item::Body::SystemNotice(n)) => Some((
                    Some(crate::domain::Event {
                        sequence: seq,
                        run_id: sid,
                        kind: "warning".into(),
                        data: json!({"message": n.message}),
                        at,
                    }),
                    false,
                )),
                _ => None,
            }
        }
        pb::session_event::Payload::RunChanged(r) => {
            if !tracker.matches_run(&r.run_id) {
                return None;
            }
            let terminal = matches!(
                pb::RunState::try_from(r.state),
                Ok(pb::RunState::Completed)
                    | Ok(pb::RunState::MaxSteps)
                    | Ok(pb::RunState::Cancelled)
                    | Ok(pb::RunState::Failed)
                    | Ok(pb::RunState::Interrupted)
            );
            let usage_ev = r.usage.as_ref().map(|u| {
                tracker.last_usage = Some(*u);
                crate::domain::Event {
                    sequence: seq,
                    run_id: sid,
                    kind: "step_usage".into(),
                    data: json!({
                        "input_tokens": u.input_tokens,
                        "output_tokens": u.output_tokens,
                        "cached_tokens": u.cached_tokens,
                        "reasoning_tokens": u.reasoning_tokens,
                    }),
                    at,
                }
            });
            tracker.last_run = Some(r);
            Some((usage_ev, terminal))
        }
        _ => None,
    }
}

pub(super) async fn worker(client: Client, rx: mpsc::Receiver<Command>, tx: mpsc::Sender<Update>) {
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
    let mut global_reconnect_at = if global_stream.is_none() {
        Some(Instant::now() + STREAM_RECONNECT_MAX)
    } else {
        None
    };
    let mut last_error = String::new();
    let mut history_poll = None::<String>;
    let mut history_error = String::new();
    let mut status_fast = true;
    let mut next_status_at = Instant::now();
    let mut models_task = None::<tokio::task::JoinHandle<()>>;
    let mut usage_task = None::<tokio::task::JoinHandle<()>>;

    loop {
        tokio::select! {
            maybe_cmd = queue.0.recv() => {
                let Some(command) = maybe_cmd else {
                    break;
                };
                let result: Result<()> = async {
                    match command {
                        Command::Status => {
                            let status = runtime_status(&client).await;
                            status_fast = status
                                .as_ref()
                                .is_none_or(status_needs_fast_poll);
                            next_status_at = Instant::now()
                                + status_poll_interval(active.is_some(), status_fast, history_poll.is_some());
                            let _ = tx.send(Update::StatusReport(status)).await;
                        }
                        Command::Cache(options) => {
                            if let Err(error) = options.validate() {
                                let _ = tx.send(Update::CacheError(error.to_string())).await;
                            } else {
                                let rpc = client.rpc.clone();
                                let tx = tx.clone();
                                tokio::spawn(async move {
                                    let update = match rpc
                                        .manage_cache(crate::rpc::pb::CacheRequest {
                                            days: options.days,
                                            prune: options.prune,
                                            dry_run: options.dry_run,
                                        })
                                        .await
                                    {
                                        Ok(report) => Update::Cache(report, options),
                                        Err(error) => Update::CacheError(error.to_string()),
                                    };
                                    let _ = tx.send(update).await;
                                });
                            }
                        }
                        Command::Pace(pace) => client.rpc.set_pace(pace).await?,
                        Command::Start(mut request, files, temp_files) => {
                            request.artifacts = client
                                .upload_files_async(&request.account_id, &files, &temp_files)
                                .await?;
                            let started = client
                                .start_agent_in_workspace_async(
                                    request,
                                    selected_workspace_id.as_deref(),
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
                            let _ = tx.send(Update::Accepted(files.len())).await;
                            let _ = tx
                                .send(Update::Started {
                                    id: started.id.clone(),
                                    conversation_id: started.conversation_id,
                                })
                                .await;
                            // Close the fast-completion race window: if the run already finished
                            // (e.g. instant cache hit or fast error) before `SubscribeSession`
                            // attached, emit `Update::Finished` immediately instead of stalling.
                            if let Ok(true) = finish_if_terminal(
                                &client,
                                &started.id,
                                &mut after,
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
                        Command::Steer {
                            id,
                            message,
                            files,
                            temp_files,
                            account,
                        } => {
                            let artifacts = client
                                .upload_files_async(&account, &files, &temp_files)
                                .await?;
                            let mut parts = vec![pb::ContentPart {
                                kind: Some(pb::content_part::Kind::Text(message)),
                            }];
                            for art_id in artifacts {
                                parts.push(pb::ContentPart {
                                    kind: Some(pb::content_part::Kind::Artifact(pb::ArtifactPart {
                                        artifact_id: art_id,
                                        name: String::new(),
                                        mime: String::new(),
                                        size: 0,
                                    })),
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
                            let _ = tx.send(Update::Accepted(files.len())).await;
                        }
                        Command::Cancel(id) => {
                            client
                                .rpc
                                .session()
                                .cancel_run(pb::CancelRunRequest {
                                    session_id: id,
                                    run_id: None,
                                })
                                .await?;
                        }
                        Command::ApproveTool {
                            id: _,
                            approval_id,
                            approved,
                            remember_shell_allow,
                        } => {
                            client
                                .rpc
                                .interaction()
                                .respond(pb::RespondInteractionRequest {
                                    interaction_id: approval_id,
                                    actor: Some(pb::InputOrigin {
                                        channel_id: "tui:local".into(),
                                        actor_id: "owner".into(),
                                        actor_name: "Owner".into(),
                                        external_message_id: None,
                                    }),
                                    decision: Some(
                                        pb::respond_interaction_request::Decision::ToolApproval(
                                            pb::ToolApprovalDecision {
                                                action: if approved {
                                                    pb::ApprovalAction::AllowOnce as i32
                                                } else {
                                                    pb::ApprovalAction::Deny as i32
                                                },
                                                remember_shell_allow,
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                })
                                .await?;
                        }
                        Command::ListWorkspaces => {
                            let list = client
                                .rpc
                                .workspace()
                                .list_workspaces(pb::ListWorkspacesRequest {
                                    include_archived: false,
                                })
                                .await?;
                            let _ = tx.send(Update::Workspaces(list.workspaces)).await;
                        }
                        Command::SelectWorkspace(ws_id) => {
                            selected_workspace_id = ws_id;
                        }
                        Command::RespondUserQuestion {
                            interaction_id,
                            selected_option_ids,
                            free_text,
                        } => {
                            client
                                .rpc
                                .interaction()
                                .respond(pb::RespondInteractionRequest {
                                    interaction_id,
                                    actor: Some(pb::InputOrigin {
                                        channel_id: "tui:local".into(),
                                        actor_id: "owner".into(),
                                        actor_name: "Owner".into(),
                                        external_message_id: None,
                                    }),
                                    decision: Some(
                                        pb::respond_interaction_request::Decision::UserQuestion(
                                            pb::UserQuestionAnswer {
                                                selected_option_ids,
                                                free_text,
                                            },
                                        ),
                                    ),
                                })
                                .await?;
                        }
                        Command::BrowserControl(request) => {
                            let response = client.rpc.browser_control(request).await?;
                            let _ = tx
                                .send(Update::BrowserControl(
                                    crate::browser_control::format_response(&response),
                                ))
                                .await;
                        }
                        Command::RefreshAccountSession { account_id, seq } => {
                            if let Some(handle) = models_task.take() {
                                handle.abort();
                            }
                            let client = client.clone();
                            let tx = tx.clone();
                            models_task = Some(tokio::spawn(async move {
                                let res = async {
                                    client
                                        .request_async(
                                            "POST",
                                            &format!("/api/accounts/{account_id}/refresh"),
                                            Some(&json!({})),
                                        )
                                        .await?;
                                    client
                                        .request_async(
                                            "GET",
                                            &format!("/api/accounts/{account_id}/session"),
                                            None,
                                        )
                                        .await
                                }
                                .await;
                                let _ = tx
                                    .send(Update::RefreshResult {
                                        account_id,
                                        seq,
                                        kind: RefreshKind::AccountSession,
                                        result: res.map_err(|e| e.to_string()),
                                    })
                                    .await;
                            }));
                        }
                        Command::AccountSession { account_id, action } => {
                            let value = if action == "view" || action == "hide" {
                                client
                                    .request_async(
                                        "POST",
                                        &format!("/api/accounts/{account_id}/view"),
                                        Some(&json!({
                                            "mode": if action == "hide" { "hidden" } else { "visible" }
                                        })),
                                    )
                                    .await?
                            } else {
                                if action == "login" {
                                    client
                                        .request_async(
                                            "POST",
                                            &format!("/api/accounts/{account_id}/login"),
                                            Some(&json!({})),
                                        )
                                        .await?;
                                }
                                client
                                    .request_async(
                                        "GET",
                                        &format!("/api/accounts/{account_id}/session"),
                                        None,
                                    )
                                    .await?
                            };
                            if action == "login" {
                                status_fast = true;
                                next_status_at = Instant::now() + Duration::from_millis(500);
                            }
                            let update = if action == "login" {
                                Update::LoginOpened(value)
                            } else {
                                Update::AccountSession(value)
                            };
                            let _ = tx.send(update).await;
                        }
                        Command::Usage { account, seq } => {
                            if let Some(handle) = usage_task.take() {
                                handle.abort();
                            }
                            let client = client.clone();
                            let tx = tx.clone();
                            usage_task = Some(tokio::spawn(async move {
                                let account_id = account.clone();
                                let outcome = match client
                                    .rpc
                                    .get_account_usage(pb::AccountRef {
                                        account_id: account,
                                    })
                                    .await
                                {
                                    Ok(usage) => match usage.quota {
                                        Some(pb::account_usage::Quota::Web(web)) => {
                                            UsageOutcome::Web(json!(web))
                                        }
                                        Some(pb::account_usage::Quota::Api(api)) => {
                                            UsageOutcome::Api(Box::new(
                                                super::usage::ApiUsageReport {
                                                    provider_id: if api.provider_id.is_empty() {
                                                        usage.provider_id
                                                    } else {
                                                        api.provider_id
                                                    },
                                                    account_id: if api.account_id.is_empty() {
                                                        usage.account_id
                                                    } else {
                                                        api.account_id
                                                    },
                                                    by_provider: usage
                                                        .by_provider
                                                        .into_iter()
                                                        .map(codec::scoped_usage_from)
                                                        .collect(),
                                                    total: usage
                                                        .total
                                                        .map(codec::usage_from)
                                                        .unwrap_or_default(),
                                                    quota_lines: api
                                                        .lines
                                                        .into_iter()
                                                        .map(|l| QuotaLine {
                                                            label: l.label,
                                                            value: l.value,
                                                        })
                                                        .collect(),
                                                    quota_note: api.note,
                                                },
                                            ))
                                        }
                                        None => UsageOutcome::Api(Box::new(
                                            super::usage::ApiUsageReport {
                                                provider_id: usage.provider_id,
                                                account_id: usage.account_id,
                                                by_provider: usage
                                                    .by_provider
                                                    .into_iter()
                                                    .map(codec::scoped_usage_from)
                                                    .collect(),
                                                total: usage
                                                    .total
                                                    .map(codec::usage_from)
                                                    .unwrap_or_default(),
                                                quota_lines: Vec::new(),
                                                quota_note: None,
                                            },
                                        )),
                                    },
                                    Err(error) => UsageOutcome::Error(error.to_string()),
                                };
                                let _ = tx
                                    .send(Update::UsageResult {
                                        account_id,
                                        seq,
                                        outcome: Box::new(outcome),
                                    })
                                    .await;
                            }));
                        }
                        Command::CancelUsage => {
                            if let Some(handle) = usage_task.take() {
                                handle.abort();
                            }
                        }
                        Command::Models {
                            account,
                            refresh,
                            seq,
                        } => {
                            if let Some(handle) = models_task.take() {
                                handle.abort();
                            }
                            let client = client.clone();
                            let tx = tx.clone();
                            models_task = Some(tokio::spawn(async move {
                                let res = if refresh {
                                    client
                                        .request_async(
                                            "POST",
                                            &format!("/api/accounts/{account}/refresh"),
                                            Some(&json!({})),
                                        )
                                        .await
                                } else {
                                    client
                                        .request_async(
                                            "GET",
                                            &format!("/api/accounts/{account}/models"),
                                            None,
                                        )
                                        .await
                                };
                                let _ = tx
                                    .send(Update::RefreshResult {
                                        account_id: account,
                                        seq,
                                        kind: RefreshKind::Models,
                                        result: res.map_err(|e| e.to_string()),
                                    })
                                    .await;
                            }));
                        }
                        Command::CancelModels => {
                            if let Some(handle) = models_task.take() {
                                handle.abort();
                            }
                        }
                        Command::PrefetchModels(account) => {
                            let client = client.clone();
                            let tx = tx.clone();
                            tokio::spawn(async move {
                                if let Ok(catalog) = client
                                    .request_async(
                                        "POST",
                                        &format!("/api/accounts/{account}/refresh"),
                                        Some(&json!({})),
                                    )
                                    .await
                                {
                                    let _ = tx
                                        .send(Update::ModelsCached {
                                            account_id: account,
                                            catalog,
                                        })
                                        .await;
                                }
                            });
                        }
                        Command::Providers(target) => {
                            let value = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx.send(Update::Providers(value, target)).await;
                        }
                        Command::LoginPicker => {
                            let value = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx.send(Update::LoginPicker(value)).await;
                        }
                        Command::TestProvider(provider_id) => {
                            let res = client
                                .rpc
                                .test_provider(pb::TestProviderRequest {
                                    target: Some(
                                        pb::test_provider_request::Target::ProviderId(
                                            provider_id.clone(),
                                        ),
                                    ),
                                    account_id: None,
                                })
                                .await?;
                            let _ = tx
                                .send(Update::ProviderTested {
                                    provider_id,
                                    ok: res.ok,
                                    latency_ms: res.latency_ms,
                                    models: res.discovered_models,
                                    detail: res.detail,
                                })
                                .await;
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
                                                        ) => {
                                                            cfg.base_url = v1_url.clone();
                                                        }
                                                        Some(
                                                            pb::provider_spec::Config::AnthropicApi(
                                                                ref mut cfg,
                                                            ),
                                                        ) => {
                                                            cfg.base_url = v1_url.clone();
                                                        }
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
                                    let status =
                                        client.request_async("GET", "/api/status", None).await?;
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
                        Command::RemoveProvider(provider_id) => {
                            client
                                .rpc
                                .delete_provider(pb::DeleteProviderRequest {
                                    id: provider_id.clone(),
                                    cascade_accounts: true,
                                })
                                .await?;
                            let status = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx
                                .send(Update::ProviderRemoved {
                                    provider_id,
                                    status,
                                })
                                .await;
                        }
                        Command::Accounts(target) => {
                            if let Some(target_query) = target {
                                let active = client
                                    .request_async(
                                        "POST",
                                        "/api/accounts/active",
                                        Some(&json!({"account_id": target_query})),
                                    )
                                    .await?;
                                let account_id = active["id"]
                                    .as_str()
                                    .unwrap_or(&target_query)
                                    .to_owned();
                                let status =
                                    client.request_async("GET", "/api/status", None).await?;
                                let _ = tx
                                    .send(Update::ActiveAccountSet { status, account_id })
                                    .await;
                            } else {
                                let value =
                                    client.request_async("GET", "/api/status", None).await?;
                                let _ = tx.send(Update::Accounts(value, None)).await;
                            }
                        }
                        Command::SetActiveAccount(account_id) => {
                            let active = client
                                .request_async(
                                    "POST",
                                    "/api/accounts/active",
                                    Some(&json!({"account_id": account_id})),
                                )
                                .await?;
                            let resolved_id = active["id"]
                                .as_str()
                                .unwrap_or(&account_id)
                                .to_owned();
                            let status = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx
                                .send(Update::ActiveAccountSet {
                                    status,
                                    account_id: resolved_id,
                                })
                                .await;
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
                                .upsert_account(crate::rpc::pb::UpsertAccountRequest {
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
                                    .request_async(
                                        "POST",
                                        &format!("/api/accounts/{account_id}/login"),
                                        Some(&json!({})),
                                    )
                                    .await
                                    .err()
                                    .map(|e| e.to_string())
                            } else {
                                None
                            };
                            let status = client.request_async("GET", "/api/status", None).await?;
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
                        Command::RenameAccount {
                            account_id,
                            provider_id,
                            label,
                        } => {
                            let updated = client
                                .rpc
                                .upsert_account(crate::rpc::pb::UpsertAccountRequest {
                                    id: Some(account_id.clone()),
                                    provider: provider_id,
                                    label: Some(label),
                                    identity: None,
                                    credentials: None,
                                    set_active: false,
                                })
                                .await?;
                            let status = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx
                                .send(Update::AccountRenamed {
                                    account_id: updated.id,
                                    label: updated.label,
                                    status,
                                })
                                .await;
                        }
                        Command::RemoveAccount(account_id) => {
                            client
                                .rpc
                                .delete_account(crate::rpc::pb::AccountRef {
                                    account_id: account_id.clone(),
                                })
                                .await?;
                            let status = client.request_async("GET", "/api/status", None).await?;
                            let _ = tx
                                .send(Update::AccountRemoved { account_id, status })
                                .await;
                        }
                        Command::SetupProvider {
                            provider_id,
                            provider_name,
                            open_login,
                        } => {
                            let created = client
                                .request_async(
                                    "POST",
                                    &format!("/api/providers/{provider_id}/ensure-account"),
                                    Some(&json!({})),
                                )
                                .await?;
                            let account_id = created["id"]
                                .as_str()
                                .filter(|s| !s.is_empty())
                                .ok_or_else(|| ServiceError::invalid("created account missing id"))?
                                .to_owned();
                            let _ = client
                                .request_async(
                                    "POST",
                                    "/api/accounts/active",
                                    Some(&json!({"account_id": account_id})),
                                )
                                .await;
                            let login_error = if open_login {
                                client
                                    .request_async(
                                        "POST",
                                        &format!("/api/accounts/{account_id}/login"),
                                        Some(&json!({})),
                                    )
                                    .await
                                    .err()
                                    .map(|e| e.to_string())
                            } else {
                                None
                            };
                            let status = client.request_async("GET", "/api/status", None).await?;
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
                        Command::List(path, account) => {
                            let _ = tx
                                .send(Update::Conversations(
                                    client
                                        .conversations_in_workspace_async(
                                            selected_workspace_id.as_deref(),
                                            &path,
                                            &account,
                                        )
                                        .await?,
                                ))
                                .await;
                        }
                        Command::DeleteConversation(id, options) => {
                            let update = match client
                                .delete_conversation_async(&id, &options.workspace, &options.account)
                                .await
                            {
                                Ok(()) => Update::ConversationDeleted(id),
                                Err(error) => Update::ConversationDeleteError(error.to_string()),
                            };
                            let _ = tx.send(update).await;
                        }
                        Command::ClearWebHistory(account) => {
                            let update = match client.clear_web_history_async(&account).await {
                                Ok(value) => {
                                    history_poll = Some(account);
                                    history_error.clear();
                                    next_status_at = Instant::now() + Duration::from_secs(1);
                                    Update::WebHistoryQueued(value)
                                }
                                Err(error) => Update::WebHistoryError(error.to_string(), true),
                            };
                            let _ = tx.send(update).await;
                        }
                        Command::WebHistoryStatus(account, announce) => {
                            match client.web_history_cleanup_async(&account).await {
                                Ok(value) => {
                                    history_poll = matches!(
                                        value["state"].as_str(),
                                        Some("pending" | "running")
                                    )
                                    .then_some(account);
                                    history_error.clear();
                                    let _ = tx
                                        .send(Update::WebHistoryStatus(value, announce))
                                        .await;
                                }
                                Err(error) if announce => {
                                    let _ = tx
                                        .send(Update::WebHistoryError(error.to_string(), false))
                                        .await;
                                }
                                Err(_) => {}
                            }
                        }
                        Command::Load(id, mut options) => {
                            let conv = client
                                .conversation_async(&id, &options.workspace, &options.account)
                                .await?;
                            let latest = conv
                                .latest_turn()
                                .ok_or_else(|| ServiceError::invalid("conversation has no turns"))?;
                            options.inherit(&latest.request)?;
                            if latest.is_active() {
                                let live_session = client.agent_async(&latest.id).await.ok();
                                let start_seq = live_session.as_ref().map_or(0, |s| s.last_seq);
                                let active_run = live_session.and_then(|s| s.active_run_id);
                                active = Some(latest.id.clone());
                                after = start_seq;
                                run_tracker = RunTracker {
                                    run_id: active_run,
                                    start_seq,
                                    ..RunTracker::default()
                                };
                                reconnect_delay = STREAM_RECONNECT_MIN;
                                match open_agent_stream(
                                    &client,
                                    &latest.id,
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
                            let _ = tx.send(Update::Loaded(conv)).await;
                        }
                        Command::SearchMentions { .. } => {
                            // Handled by MentionSearchHandle directly; this arm
                            // is kept only for enum exhaustiveness.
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
                                if let Ok(detail) = client.get_thought_async(&id).await {
                                    let _ = tx.send(Update::ThoughtDetail(detail)).await;
                                }
                            }
                        }
                        Command::GetThought(id) => {
                            let detail = client.get_thought_async(&id).await?;
                            let _ = tx.send(Update::ThoughtDetail(detail)).await;
                        }
                        Command::ThoughtStats { workspace, days } => {
                            let stats = client
                                .thought_stats_async(workspace.as_deref(), days)
                                .await?;
                            let _ = tx.send(Update::ThoughtStats(stats)).await;
                        }
                        Command::PruneThoughts { days, dry_run } => {
                            let res = client.prune_thoughts_async(days, dry_run).await?;
                            let _ = tx.send(Update::ThoughtsPruned(res)).await;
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
                        if let Some(pb::session_event::Payload::InteractionRequested(ref ix)) =
                            raw.payload
                        {
                            if let Some(pb::interaction::Prompt::UserQuestion(ref prompt)) =
                                ix.prompt
                            {
                                if tx
                                    .send(Update::UserQuestion {
                                        interaction_id: ix.id.clone(),
                                        prompt: prompt.clone(),
                                    })
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                        }
                        if let Some((maybe_ev, is_terminal)) =
                            project_session_event(raw, &mut run_tracker)
                        {
                            if let Some(ev) = maybe_ev {
                                if tx.send(Update::Event(ev)).await.is_err() {
                                    break;
                                }
                            }
                            if is_terminal {
                                event_stream = None;
                                match finish_if_terminal(
                                    &client,
                                    &id,
                                    &mut after,
                                    &mut run_tracker,
                                    &tx,
                                )
                                .await
                                {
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
                    }
                    Some(Err(e)) => {
                        event_stream = None;
                        match finish_if_terminal(&client, &id, &mut after, &mut run_tracker, &tx)
                            .await
                        {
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
                        // Stream ended cleanly; verify whether the turn reached a terminal state.
                        event_stream = None;
                        match finish_if_terminal(&client, &id, &mut after, &mut run_tracker, &tx)
                            .await
                        {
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
                        global_reconnect_at = Some(Instant::now() + STREAM_RECONNECT_MAX);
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
                    Ok(stream) => global_stream = Some(stream),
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
                    match finish_if_terminal(&client, &id, &mut after, &mut run_tracker, &tx).await
                    {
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
                let update = match runtime_status(&client).await {
                    Some(status) => {
                        status_fast = status_needs_fast_poll(&status);
                        Update::Status(status)
                    }
                    None => {
                        status_fast = true;
                        Update::StatusDisconnected
                    }
                };
                let _ = tx.try_send(update);
                if let Some(account) = history_poll.clone() {
                    match client.web_history_cleanup_async(&account).await {
                        Ok(value) => {
                            let finished =
                                !matches!(value["state"].as_str(), Some("pending" | "running"));
                            if tx
                                .try_send(Update::WebHistoryStatus(value, false))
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
                                    .try_send(Update::WebHistoryError(error.clone(), false))
                                    .is_ok()
                            {
                                history_error = error;
                            }
                        }
                    }
                }
                next_status_at = Instant::now()
                    + status_poll_interval(active.is_some(), status_fast, history_poll.is_some());
            }
        }
    }
    drop(queue);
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
            status_poll_interval(false, false, false),
            Duration::from_secs(3)
        );
        assert_eq!(
            status_poll_interval(true, false, false),
            Duration::from_secs(1)
        );
        assert_eq!(
            status_poll_interval(false, true, false),
            Duration::from_secs(1)
        );
        assert_eq!(
            status_poll_interval(false, false, true),
            Duration::from_secs(1)
        );
        assert!(status_needs_fast_poll(
            &json!({"chat_cleanup": {"pending": 1}})
        ));
        assert!(status_needs_fast_poll(
            &json!({"accounts": [{"state": "ready", "login": {"state": "waiting"}}]})
        ));
        assert!(!status_needs_fast_poll(
            &json!({"accounts": [{"state": "ready"}], "chat_cleanup": {"pending": 0, "running": 0}})
        ));
    }

    #[test]
    fn project_session_event_forwards_stage_update_and_filters_prior_turns() {
        let mut tracker = RunTracker {
            run_id: Some("run_2".into()),
            start_seq: 3,
            ..RunTracker::default()
        };

        // Replayed Turn 1 AssistantMessage (seq <= start_seq) must be ignored.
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
        assert!(project_session_event(stale_item, &mut tracker).is_none());
        assert!(tracker.final_response.is_empty());

        // Turn 1 StageUpdate with mismatched run_id must be ignored.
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
        assert!(project_session_event(stale_stage, &mut tracker).is_none());

        // Turn 2 StageUpdate projects cleanly to TUI `browser_stage`.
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
        let (ev, terminal) = project_session_event(live_stage, &mut tracker).unwrap();
        assert!(!terminal);
        let ev = ev.unwrap();
        assert_eq!(ev.kind, "browser_stage");
        assert_eq!(ev.data["stage"], "thinking");
        assert_eq!(ev.data["detail"], "Gemini Web thinking (4s): Planning");

        // Turn 2 AssistantMessage (seq > start_seq, matching run_2) projects to `model_response`.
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
        let (ev2, terminal2) = project_session_event(turn2_item, &mut tracker).unwrap();
        assert!(!terminal2);
        let ev2 = ev2.unwrap();
        assert_eq!(ev2.kind, "model_response");
        assert_eq!(ev2.data["text"], "Turn 2 answer");
        assert_eq!(tracker.final_response, "Turn 2 answer");
    }
}
