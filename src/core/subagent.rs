//! `CoreSubagentRunner`: implements [`crate::tools::SubagentRunner`] using `VolvoxCore`
//! services (attenuated `ExecutionPolicy`, one-shot child session lifecycle, live progress
//! publishing on `SessionEventBus`, and `InteractionGate` approval bridging).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crate::agent::{
    AgentConfig, AgentEvent, AgentStatus, CancelToken, CodingAgent, EventSink, RunControl,
    SharedApprovalPolicy, ToolApprovalGate, ToolApprovalPolicy,
};
use crate::core::event_bus::SessionEventBus;
use crate::core::interaction_gate::InteractionGate;
use crate::core::model::PACK_SHELL;
use crate::core::orchestrator::{
    spawn_approval_bridge, BackendFactory, BoxedBackend, ProviderSessionLifecycle, RunBackendSpec,
    RuntimeToolBridges,
};
use crate::domain::{id, now_ms};
use crate::rpc::pb;
use crate::store::Store;
use crate::tools::{
    assemble_for_policy, BuiltinRuntime, SubagentOutcome, SubagentRequest, SubagentRunner,
    ToolError,
};

pub struct CoreSubagentRunner {
    pub store: Store,
    pub gate: Arc<InteractionGate>,
    pub session_bus: Arc<SessionEventBus>,
    pub backend_factory: BackendFactory,
    pub bridges: Option<Arc<RuntimeToolBridges>>,
    pub runtime: tokio::runtime::Handle,
    pub workspace: pb::Workspace,
    pub session: pb::Session,
    pub profile: pb::AgentProfile,
    pub parent_model: Option<pb::ModelSelection>,
    pub parent_policy: crate::agent::sandbox::SharedExecutionPolicy,
    pub workspace_root: PathBuf,
    pub volvoxcode_home: Option<PathBuf>,
    pub session_tmp_dir: Option<PathBuf>,
    pub proxy_uds_path: Option<PathBuf>,
    pub proxy_tcp_port: Option<u16>,
    pub live_proxy: Option<crate::agent::sandbox::LiveNetworkProxy>,
    pub environment: Option<BTreeMap<String, String>>,
    pub run_id: String,
}

impl SubagentRunner for CoreSubagentRunner {
    fn run(
        &self,
        req: SubagentRequest,
        cancel: &CancelToken,
    ) -> Result<SubagentOutcome, ToolError> {
        let mut model_selection = self.parent_model.clone().unwrap_or(pb::ModelSelection {
            account_id: String::new(),
            model: None,
            thinking: None,
        });
        if let Some(acct) = req.account_id {
            model_selection.account_id = acct;
        }
        if let Some(model) = req.model {
            model_selection.model = Some(model);
        }
        if let Some(thinking) = req.thinking {
            model_selection.thinking = Some(thinking);
        }

        let subagent_id = id("sub");
        let started = Instant::now();
        self.session_bus.publish(pb::SessionEvent {
            session_id: self.session.id.clone(),
            seq: 0,
            at_ms: now_ms(),
            ephemeral: true,
            payload: Some(pb::session_event::Payload::SubagentProgress(
                pb::SubagentProgress {
                    run_id: self.run_id.clone(),
                    subagent_id: subagent_id.clone(),
                    label: req.label.clone(),
                    phase: "started".into(),
                    detail: if model_selection.account_id.is_empty() {
                        "default provider".into()
                    } else {
                        format!(
                            "provider={} model={}",
                            model_selection.account_id,
                            model_selection.model.as_deref().unwrap_or("default")
                        )
                    },
                },
            )),
        });

        // Isolated one-shot child spec so subagents never mutate parent's `provider_session_id`.
        let mut child_session = self.session.clone();
        child_session.id = subagent_id.clone();
        child_session.temporary = true;

        let child_account_id = model_selection.account_id.clone();
        let child_spec = RunBackendSpec {
            workspace: self.workspace.clone(),
            session: child_session,
            profile: self.profile.clone(),
            model_selection: Some(model_selection),
            temporary: true,
            lifecycle: ProviderSessionLifecycle::OneShotSubagent,
        };
        let backend =
            (self.backend_factory)(&child_spec).map_err(|e| ToolError::exec(e.message))?;

        // Monotonically attenuate live parent ExecutionPolicy for child subagents (`child <= parent`).
        let child_exec_policy = self
            .parent_policy
            .snapshot()
            .attenuate_for_subagent(req.read_only);
        let child_shared_exec_policy =
            crate::agent::sandbox::SharedExecutionPolicy::new(child_exec_policy.clone());
        let child_policy = child_exec_policy.to_proto();

        let child_browser = self
            .bridges
            .as_ref()
            .map(|b| b.browser_runtime(child_account_id, format!("sub:{subagent_id}")));
        let child_registry = assemble_for_policy(
            &child_policy,
            BuiltinRuntime {
                store: self.store.clone(),
                gate: Arc::clone(&self.gate),
                tokio_handle: self.runtime.clone(),
                workspace_id: self.workspace.id.clone(),
                session_id: self.session.id.clone(),
                run_id: self.run_id.clone(),
                browser: child_browser,
                // Subagents never receive a SubagentRunner, preventing unbounded recursion.
                subagent: None,
            },
        );

        let allow_shell = !req.read_only
            && child_exec_policy
                .capabilities
                .enabled_packs
                .iter()
                .any(|p| p == PACK_SHELL);
        let child_approval_policy = SharedApprovalPolicy::new(
            ToolApprovalPolicy::from_execution_policy(&child_exec_policy),
        );
        let child_gate = ToolApprovalGate::default();

        let child_events = {
            let rt = self.runtime.clone();
            let ix_gate = Arc::clone(&self.gate);
            let store = self.store.clone();
            let bus = Arc::clone(&self.session_bus);
            let gate_c = child_gate.clone();
            let policy_c = child_approval_policy.clone();
            let exec_policy_c = child_shared_exec_policy.clone();
            let ws_id = self.workspace.id.clone();
            let ses_id = self.session.id.clone();
            let run_id = self.run_id.clone();
            let sub_id = subagent_id.clone();
            let sub_label = req.label.clone();
            let cancel_c = cancel.clone();
            EventSink::new(move |ev| match ev {
                AgentEvent::BrowserStage { stage, detail } => {
                    bus.publish(pb::SessionEvent {
                        session_id: ses_id.clone(),
                        seq: 0,
                        at_ms: now_ms(),
                        ephemeral: true,
                        payload: Some(pb::session_event::Payload::SubagentProgress(
                            pb::SubagentProgress {
                                run_id: run_id.clone(),
                                subagent_id: sub_id.clone(),
                                label: sub_label.clone(),
                                phase: stage,
                                detail,
                            },
                        )),
                    });
                }
                AgentEvent::ToolStarted { tool, .. } => {
                    bus.publish(pb::SessionEvent {
                        session_id: ses_id.clone(),
                        seq: 0,
                        at_ms: now_ms(),
                        ephemeral: true,
                        payload: Some(pb::session_event::Payload::SubagentProgress(
                            pb::SubagentProgress {
                                run_id: run_id.clone(),
                                subagent_id: sub_id.clone(),
                                label: sub_label.clone(),
                                phase: "tool".into(),
                                detail: tool,
                            },
                        )),
                    });
                }
                AgentEvent::ToolApprovalRequested {
                    id: approval_id,
                    calls,
                    ..
                } => {
                    spawn_approval_bridge(
                        &rt,
                        &ix_gate,
                        &store,
                        &gate_c,
                        &policy_c,
                        &exec_policy_c,
                        &ws_id,
                        &ses_id,
                        &run_id,
                        approval_id,
                        calls,
                        Some(format!("subagent: {sub_label}")),
                        &cancel_c,
                    );
                }
                AgentEvent::BrowserTurn { .. }
                | AgentEvent::BrowserSession { .. }
                | AgentEvent::RequestPayload { .. }
                | AgentEvent::ModelInput { .. }
                | AgentEvent::ModelInfo { .. }
                | AgentEvent::StepUsage { .. }
                | AgentEvent::Started { .. }
                | AgentEvent::StepStarted { .. }
                | AgentEvent::ModelChunk { .. }
                | AgentEvent::ThoughtDelta { .. }
                | AgentEvent::ThoughtRedacted { .. }
                | AgentEvent::ModelResponse { .. }
                | AgentEvent::ToolApprovalResolved { .. }
                | AgentEvent::ToolOutputChunk { .. }
                | AgentEvent::ToolFinished { .. }
                | AgentEvent::SubagentStarted { .. }
                | AgentEvent::SubagentProgress { .. }
                | AgentEvent::SubagentFinished { .. }
                | AgentEvent::Steered { .. }
                | AgentEvent::Retrying { .. }
                | AgentEvent::Warning { .. }
                | AgentEvent::Finished { .. }
                | AgentEvent::Failed { .. } => {}
            })
        };

        let child_config = AgentConfig {
            environment: self.environment.clone(),
            workspace_root: self.workspace_root.clone(),
            max_steps: req.max_steps,
            allow_shell,
            temp_chat: false,
            execution_policy: child_shared_exec_policy,
            approval_policy: child_approval_policy.clone(),
            volvoxcode_home: self.volvoxcode_home.clone(),
            session_tmp_dir: self.session_tmp_dir.clone(),
            // Read-only subagents attenuate `shell_mode` to `NetworkMode::Off`, so only
            // write-enabled subagents inherit the parent's host network proxy endpoints.
            proxy_uds_path: (!req.read_only)
                .then(|| self.proxy_uds_path.clone())
                .flatten(),
            proxy_tcp_port: (!req.read_only).then_some(self.proxy_tcp_port).flatten(),
            live_proxy: (!req.read_only).then(|| self.live_proxy.clone()).flatten(),
            ..AgentConfig::default()
        };
        let control = RunControl {
            cancel: cancel.clone(),
            approvals: child_gate,
            approval_policy: child_approval_policy,
            events: child_events,
            ..RunControl::default()
        };
        let mut agent =
            CodingAgent::with_registry(BoxedBackend(backend), child_registry, child_config);
        let result = agent.run(&req.task, &control);
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(res) => {
                let ok = res.status == AgentStatus::Completed;
                self.session_bus.publish(pb::SessionEvent {
                    session_id: self.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentProgress(
                        pb::SubagentProgress {
                            run_id: self.run_id.clone(),
                            subagent_id: subagent_id.clone(),
                            label: req.label.clone(),
                            phase: "completed".into(),
                            detail: format!("{} steps ({} ms)", res.steps.len(), elapsed_ms),
                        },
                    )),
                });
                if let Ok(item) = self.store.append_timeline_item(pb::TimelineItem {
                    id: String::new(),
                    session_id: self.session.id.clone(),
                    seq: 0,
                    run_id: Some(self.run_id.clone()),
                    created_at_ms: now_ms(),
                    body: Some(pb::timeline_item::Body::SubagentSummary(
                        pb::SubagentSummaryItem {
                            subagent_id,
                            label: req.label,
                            task: req.task,
                            ok,
                            summary: res.final_response.clone(),
                            files_changed: res.files_changed.clone(),
                            elapsed_ms,
                        },
                    )),
                }) {
                    self.session_bus.publish_item(item);
                }
                Ok(SubagentOutcome {
                    summary: res.final_response,
                    files_changed: res.files_changed,
                })
            }
            Err(err) => {
                self.session_bus.publish(pb::SessionEvent {
                    session_id: self.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentProgress(
                        pb::SubagentProgress {
                            run_id: self.run_id.clone(),
                            subagent_id,
                            label: req.label,
                            phase: "failed".into(),
                            detail: err.clone(),
                        },
                    )),
                });
                Err(ToolError::exec(err))
            }
        }
    }
}
