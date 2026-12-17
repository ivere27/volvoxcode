//! TUI reducer, layout, rendering, and feature unit test suites.
mod editor_mentions_scroll;
mod mode_policy;
mod provider_account;
mod session_status;
mod streaming_inspector;
mod subagent_routing;

pub(super) use crate::tui::editor::{self, Editor};
pub(super) use crate::tui::features::{
    complete,
    models::{ModelPickerItem, ModelPickerOverlay},
};
pub(super) use crate::tui::markdown;
pub(super) use crate::tui::model_picker::ModelChoice;
pub(super) use crate::tui::preferences::Preferences;
pub(super) use crate::tui::reducer::{
    ActiveSelection, Activity, EffectSink, InspectorSelectionKind, ScrollBottomBadge,
    SelectionTarget, State, SubagentView,
};
pub(super) use crate::tui::render::SPINNER_FRAMES;
pub(super) use crate::tui::theme;
pub(super) use crate::tui::ui::{
    overlay::Overlay,
    simple_menu::{PickerAction, SimpleMenu, SimpleMenuItem},
};

pub(super) fn overlay_key(state: &mut State, code: KeyCode, sink: &mut dyn EffectSink) {
    assert!(state.handle_overlay_key(event::KeyEvent::new(code, KeyModifiers::NONE), sink));
}

pub(super) fn summary(
    id: &str,
    state: &str,
    title: &str,
    session_mode: crate::domain::SessionMode,
) -> crate::domain::ConversationSummary {
    crate::domain::ConversationSummary {
        id: id.into(),
        latest_agent_id: id.into(),
        workspace: Default::default(),
        account_id: "default".into(),
        state: state.into(),
        session_mode,
        title: title.into(),
        turn_count: 1,
        created_at: 0,
        updated_at: 0,
        model: None,
        thinking: None,
        chat_only: false,
    }
}

/// Wraps a single-turn job fixture as a one-turn `RestoredSession` keyed by the job id.
pub(super) fn conversation(
    mut job: serde_json::Value,
) -> Box<crate::session_restore::RestoredSession> {
    let final_response = job
        .as_object_mut()
        .and_then(|o| o.remove("result"))
        .and_then(|r| {
            r.get("final_response")
                .and_then(|v| v.as_str())
                .map(str::to_owned)
        })
        .unwrap_or_default();
    let turn: crate::domain::AgentRecord = serde_json::from_value(job).unwrap();
    let status = match turn.state.as_str() {
        "running" | "queued" => pb::SessionStatus::Running,
        "failed" => pb::SessionStatus::Error,
        _ => pb::SessionStatus::Idle,
    };
    let account_id = if turn.request.account_id.is_empty() {
        "default".to_owned()
    } else {
        turn.request.account_id.clone()
    };
    Box::new(crate::session_restore::RestoredSession {
        session: pb::Session {
            id: turn.id.clone(),
            workspace_id: "ws_test".into(),
            title: turn.request.task.clone(),
            status: status as i32,
            isolation: pb::SessionIsolation::SharedDir as i32,
            profile_id: if turn.request.chat_only {
                "chat".into()
            } else {
                "coding".into()
            },
            model: Some(pb::ModelSelection {
                account_id: account_id.clone(),
                model: turn.request.model.clone(),
                thinking: turn.request.thinking.clone(),
            }),
            policy_override: turn.request.policy_override.as_ref().map(|p| p.to_proto()),
            active_run_id: turn.is_active().then(|| turn.id.clone()),
            worktree_path: None,
            worktree_branch: None,
            last_seq: 2,
            pending_interactions: 0,
            created_at_ms: turn.created_at,
            updated_at_ms: turn.updated_at,
            temporary: turn.request.is_temporary(),
        },
        workspace: turn.request.workspace,
        account_id,
        last_seq: 2,
        truncated: false,
        turns: vec![crate::session_restore::RestoredTurn {
            run_id: Some(turn.id),
            state: turn.state,
            prompt: turn.request.task,
            steered_prompts: Vec::new(),
            activities: Vec::new(),
            final_response,
            files_changed: Vec::new(),
            model: turn.request.model,
            usage: None,
            error: turn.error.map(|e| e.to_string()),
            created_at_ms: turn.created_at,
        }],
    })
}
pub(super) use crate::cli::PromptOptions;
pub(super) use crate::rpc::{
    client::{RpcRequest, RpcResponse},
    pb,
};
pub(super) use crate::tui::transcript::{clip, Entry};
pub(super) use crate::tui::worker::{Command, RpcTag, TurnFinished, Update};
pub(super) use crossterm::event::{self, KeyCode, KeyModifiers, MouseButton, MouseEventKind};
pub(super) use serde_json::json;
pub(super) use std::sync::mpsc;
pub(super) use std::time::{Duration, Instant};

pub(super) struct NoopSink;
impl EffectSink for NoopSink {
    fn send_command(&mut self, _command: Command) -> std::result::Result<(), String> {
        Ok(())
    }
    fn write_terminal(&mut self, _sequence: &str) -> std::result::Result<(), String> {
        Ok(())
    }
}

pub(super) fn apply(state: &mut State, update: Update) -> bool {
    state.update(update, &mut NoopSink)
}

pub(super) fn unwrap_rpc(cmd: Command) -> (RpcTag, RpcRequest) {
    match cmd {
        Command::Rpc { tag, req, .. } => (tag, *req),
        _ => panic!("expected Command::Rpc"),
    }
}

pub(super) fn pb_account(id: &str, provider: &str, state: &str) -> pb::AccountStatus {
    pb::AccountStatus {
        id: id.into(),
        provider: provider.into(),
        state: state.into(),
        ..Default::default()
    }
}

pub(super) fn pb_provider(
    id: &str,
    name: &str,
    transport: pb::ProviderTransport,
) -> pb::ProviderInfo {
    pb::ProviderInfo {
        id: id.into(),
        name: name.into(),
        transport: transport as i32,
        ..Default::default()
    }
}

pub(super) fn pb_catalog_models(mode_ids: &[&str]) -> pb::ModelCatalog {
    pb::ModelCatalog {
        models: mode_ids
            .iter()
            .map(|id| pb::ModelOption {
                mode_id: (*id).into(),
                label: (*id).into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

pub(super) fn pb_web_usage_update(
    account_id: &str,
    seq: u64,
    server_id: &str,
    limits: &[(&str, f64, &str)],
) -> Update {
    pb_web_usage_update_mode(account_id, seq, false, server_id, limits)
}

pub(super) fn pb_web_usage_update_mode(
    account_id: &str,
    seq: u64,
    full_transcript: bool,
    server_id: &str,
    limits: &[(&str, f64, &str)],
) -> Update {
    Update::rpc(
        RpcTag::Usage {
            account_id: account_id.into(),
            seq,
            full_transcript,
        },
        Ok(RpcResponse::GetAccountUsage(pb::AccountUsage {
            account_id: account_id.into(),
            quota: Some(pb::account_usage::Quota::Web(pb::WebUsage {
                account_id: account_id.into(),
                server_id: server_id.into(),
                limits: limits
                    .iter()
                    .map(|(label, pct, reset)| pb::WebUsageLimit {
                        label: (*label).into(),
                        used_percent: Some(*pct),
                        reset: (!reset.is_empty()).then(|| (*reset).to_owned()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })),
            ..Default::default()
        })),
    )
}

pub(super) fn apply_web_usage(
    state: &mut State,
    account_id: &str,
    server_id: &str,
    limits: &[(&str, f64, &str)],
) -> bool {
    let seq = state.next_usage_seq();
    apply(
        state,
        pb_web_usage_update(account_id, seq, server_id, limits),
    )
}

pub(super) fn ev(seq: u64, payload: pb::session_event::Payload) -> Update {
    Update::SessionEvent(pb::SessionEvent {
        session_id: String::new(),
        seq: seq as i64,
        at_ms: seq as i64,
        ephemeral: false,
        payload: Some(payload),
    })
}

pub(super) fn ev_stage(seq: u64, run_id: &str, stage: &str, detail: &str) -> Update {
    ev(
        seq,
        pb::session_event::Payload::StageUpdate(pb::StageUpdate {
            run_id: run_id.into(),
            stage: stage.into(),
            detail: detail.into(),
        }),
    )
}

pub(super) fn ev_text_delta(seq: u64, run_id: &str, text: &str) -> Update {
    ev(
        seq,
        pb::session_event::Payload::TextDelta(pb::TextDelta {
            run_id: run_id.into(),
            text: text.into(),
            ..Default::default()
        }),
    )
}

pub(super) fn ev_assistant_msg(seq: u64, run_id: &str, text: &str) -> Update {
    ev(
        seq,
        pb::session_event::Payload::ItemAdded(pb::TimelineItem {
            id: format!("itm_{seq}"),
            session_id: String::new(),
            seq: seq as i64,
            run_id: Some(run_id.into()),
            created_at_ms: seq as i64,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(text.into())),
                    }],
                    ..Default::default()
                },
            )),
        }),
    )
}

pub(super) fn ev_tool_started(
    seq: u64,
    run_id: &str,
    step: u32,
    index: usize,
    tool: &str,
    args: serde_json::Value,
) -> Update {
    ev(
        seq,
        pb::session_event::Payload::ToolStarted(pb::ToolStarted {
            run_id: run_id.into(),
            step,
            call_id: format!("s{step}_c{index}"),
            tool_name: tool.into(),
            args_json: args.to_string(),
            parent_call_id: None,
        }),
    )
}

pub(super) fn ev_tool_finished(
    seq: u64,
    run_id: &str,
    step: u32,
    index: usize,
    ok: bool,
    output: &str,
    elapsed_ms: u64,
) -> Update {
    ev(
        seq,
        pb::session_event::Payload::ToolFinished(pb::ToolFinished {
            run_id: run_id.into(),
            call_id: format!("s{step}_c{index}"),
            ok,
            output: output.into(),
            elapsed_ms,
            output_truncated: false,
            parent_call_id: None,
            summary: None,
        }),
    )
}

pub(super) fn ev_approval(
    seq: u64,
    id: &str,
    step: usize,
    source: Option<&str>,
    calls: &[(&str, serde_json::Value)],
) -> Update {
    let proposed: Vec<pb::ProposedToolCall> = calls
        .iter()
        .enumerate()
        .map(|(idx, (tool, args))| pb::ProposedToolCall {
            call_id: format!("s{step}_c{idx}"),
            tool_name: (*tool).into(),
            args_json: args.to_string(),
            escalation_kind: pb::EscalationKind::ToolExecution as i32,
            ..Default::default()
        })
        .collect();
    let always_allow = crate::agent::compute_always_allow_hint(
        &proposed,
        &crate::agent::sandbox::ShellCommandRules::default(),
    );
    ev(
        seq,
        pb::session_event::Payload::InteractionRequested(pb::Interaction {
            id: id.into(),
            prompt: Some(pb::interaction::Prompt::ToolApproval(
                pb::ToolApprovalPrompt {
                    calls: proposed,
                    source_label: source.map(str::to_owned),
                    parent_call_id: None,
                    subagent_id: None,
                    step: step as u32,
                    subagent_mode: None,
                    always_allow,
                },
            )),
            ..Default::default()
        }),
    )
}

pub(super) fn ev_approval_resolved(seq: u64, id: &str, approved: bool) -> Update {
    ev(
        seq,
        pb::session_event::Payload::InteractionResolved(pb::Interaction {
            id: id.into(),
            resolution: Some(pb::InteractionResolution {
                decision: Some(pb::interaction_resolution::Decision::ToolApproval(
                    pb::ToolApprovalDecision {
                        action: if approved {
                            pb::ApprovalAction::AllowOnce as i32
                        } else {
                            pb::ApprovalAction::Deny as i32
                        },
                        ..Default::default()
                    },
                )),
                ..Default::default()
            }),
            ..Default::default()
        }),
    )
}

pub(super) fn ev_subagent(seq: u64, id: &str, label: &str, phase: &str, detail: &str) -> Update {
    let phase_enum = match phase {
        "started" => pb::SubagentPhase::Started,
        "fallback" => pb::SubagentPhase::Fallback,
        "synthesizing" => pb::SubagentPhase::Synthesizing,
        "completed" => pb::SubagentPhase::Completed,
        "failed" => pb::SubagentPhase::Failed,
        _ => pb::SubagentPhase::Step,
    };
    ev(
        seq,
        pb::session_event::Payload::SubagentStatus(pb::SubagentStatus {
            subagent_id: id.into(),
            label: label.into(),
            phase: phase_enum as i32,
            detail: (!detail.is_empty()).then(|| detail.into()),
            ..Default::default()
        }),
    )
}

pub(super) fn pb_finished(state: &str, final_response: &str) -> Update {
    Update::Finished(TurnFinished {
        state: state.into(),
        final_response: final_response.into(),
        ..Default::default()
    })
}
