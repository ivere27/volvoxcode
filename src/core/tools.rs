//! ToolPack-based ToolRegistry builder and Core tools (`ask_user`, `knowledge`, `schedule`).
use crate::{
    agent::{
        AgentConfig, AgentEvent, AgentTool, CodingAgent, EventSink, RunControl,
        SharedApprovalPolicy, ToolApprovalGate, ToolContext, ToolRegistry,
    },
    core::{
        event_bus::SessionEventBus,
        interaction_gate::InteractionGate,
        model::{
            enabled_tool_names, PACK_DELEGATE, PACK_INTERACT, PACK_KNOWLEDGE, PACK_SCHEDULE,
            PACK_SHELL,
        },
        orchestrator::{
            spawn_approval_bridge, BackendFactory, BoxedBackend, ProviderSessionLifecycle,
            RunBackendSpec, RuntimeToolBridges,
        },
    },
    domain::{id, now_ms},
    rpc::pb,
    store::Store,
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Instant};

// =============================================================================
// 1. `interact` ToolPack: ask_user
// =============================================================================

pub struct AskUserTool {
    gate: Arc<InteractionGate>,
    runtime: tokio::runtime::Handle,
    workspace_id: String,
    session_id: String,
    run_id: String,
}

impl AskUserTool {
    pub fn new(
        gate: Arc<InteractionGate>,
        runtime: tokio::runtime::Handle,
        workspace_id: String,
        session_id: String,
        run_id: String,
    ) -> Self {
        Self {
            gate,
            runtime,
            workspace_id,
            session_id,
            run_id,
        }
    }
}

impl AgentTool for AskUserTool {
    fn name(&self) -> &'static str {
        "ask_user"
    }

    fn description(&self) -> &'static str {
        "Ask the human user a structured question (with optional multiple-choice options) across all connected channels (TUI, App, Telegram, Slack) and wait for their reply."
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "question": { "type": "string", "description": "The question to display to the user." },
                "options": {
                    "type": "array",
                    "description": "Optional clickable choices.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "label": { "type": "string" },
                            "description": { "type": "string" }
                        },
                        "required": ["id", "label"]
                    }
                },
                "multi_select": { "type": "boolean" },
                "allow_free_text": { "type": "boolean" }
            },
            "required": ["question"]
        })
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<String, String> {
        let question = args
            .get("question")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing required 'question' string".to_string())?
            .to_string();
        let options: Vec<pb::QuestionOption> = args
            .get("options")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .enumerate()
                    .filter_map(|(i, v)| {
                        let label = v.get("label").and_then(Value::as_str)?;
                        let id = v
                            .get("id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("opt_{}", i + 1));
                        let description = v
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        Some(pb::QuestionOption {
                            id,
                            label: label.to_string(),
                            description,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let multi_select = args
            .get("multi_select")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let allow_free_text = args
            .get("allow_free_text")
            .and_then(Value::as_bool)
            .unwrap_or(true);

        let prompt = pb::interaction::Prompt::UserQuestion(pb::UserQuestionPrompt {
            question,
            options,
            multi_select,
            allow_free_text,
        });

        let resolved = self
            .runtime
            .block_on(self.gate.request_and_wait(
                &self.workspace_id,
                &self.session_id,
                &self.run_id,
                prompt,
                &ctx.cancel,
            ))
            .map_err(|e| e.message)?;

        match resolved.resolution.and_then(|r| r.decision) {
            Some(pb::interaction_resolution::Decision::UserQuestion(ans)) => {
                Ok(serde_json::to_string(&json!({
                    "selected_option_ids": ans.selected_option_ids,
                    "free_text": ans.free_text,
                }))
                .unwrap_or_default())
            }
            _ => Err("interaction resolved without user question answer".into()),
        }
    }

    fn is_read_only(&self) -> bool {
        false
    }
}

// =============================================================================
// 2. `knowledge` ToolPack: search_knowledge, save_note, list_notes
// =============================================================================

pub struct SearchKnowledgeTool {
    store: Store,
    workspace_id: String,
}

impl AgentTool for SearchKnowledgeTool {
    fn name(&self) -> &'static str {
        "search_knowledge"
    }
    fn description(&self) -> &'static str {
        "Full-text search across workspace notes and indexed knowledge sources."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "description": "Search query keywords." },
                "source": { "type": "string", "description": "Optional specific knowledge source." },
                "limit": { "type": "integer", "description": "Max excerpts to return (default 8)." }
            },
            "required": ["query"]
        })
    }
    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'query'".to_string())?;
        let default_source = format!("ws:{}:notes", self.workspace_id);
        let source = match args.get("source").and_then(Value::as_str) {
            Some(src) if !src.trim().is_empty() => {
                let trimmed = src.trim();
                if let Some(rest) = trimmed.strip_prefix("ws:") {
                    let target_ws = rest.split(':').next().unwrap_or("");
                    if target_ws != self.workspace_id {
                        return Err(format!(
                            "access denied: cannot search knowledge belonging to workspace '{target_ws}'"
                        ));
                    }
                }
                Some(trimmed)
            }
            _ => Some(default_source.as_str()),
        };
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8) as usize;
        let excerpts =
            crate::knowledge::query(&self.store, query, source, limit).map_err(|e| e.message)?;
        if excerpts.is_empty() {
            return Ok("No matching knowledge excerpts found.".into());
        }
        let formatted: Vec<String> = excerpts
            .into_iter()
            .map(|e| format!("{}:\n{}", e.citation, e.text))
            .collect();
        Ok(formatted.join("\n\n---\n\n"))
    }
    fn is_read_only(&self) -> bool {
        true
    }
}

pub struct SaveNoteTool {
    store: Store,
    workspace_id: String,
}

impl AgentTool for SaveNoteTool {
    fn name(&self) -> &'static str {
        "save_note"
    }
    fn description(&self) -> &'static str {
        "Save or update a persistent Markdown note in this workspace (indexed for search and synced to spaces/<ws_id>/notes/*.md)."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "slug": { "type": "string", "description": "URL/filename-safe identifier (e.g. 'project-decisions')." },
                "title": { "type": "string", "description": "Human-readable title." },
                "content": { "type": "string", "description": "Markdown body." },
                "tags": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["slug", "content"]
        })
    }
    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let slug = args
            .get("slug")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'slug'".to_string())?
            .to_string();
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content = args
            .get("content")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'content'".to_string())?
            .to_string();
        let tags = args
            .get("tags")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let saved = self
            .store
            .save_note(pb::SaveNoteRequest {
                workspace_id: self.workspace_id.clone(),
                slug,
                title,
                content,
                tags,
            })
            .map_err(|e| e.message)?;
        Ok(format!(
            "Saved note '{}' (slug: {}) in workspace {}",
            saved.title, saved.slug, saved.workspace_id
        ))
    }
    fn is_read_only(&self) -> bool {
        false
    }
}

pub struct ListNotesTool {
    store: Store,
    workspace_id: String,
}

impl AgentTool for ListNotesTool {
    fn name(&self) -> &'static str {
        "list_notes"
    }
    fn description(&self) -> &'static str {
        "List all saved Markdown notes in the current workspace."
    }
    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    fn execute(&self, _args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let notes = self
            .store
            .list_notes(&self.workspace_id)
            .map_err(|e| e.message)?;
        if notes.is_empty() {
            return Ok("No notes saved in this workspace.".into());
        }
        let lines: Vec<String> = notes
            .into_iter()
            .map(|n| format!("- {} ({}) tags={:?}", n.slug, n.title, n.tags))
            .collect();
        Ok(lines.join("\n"))
    }
    fn is_read_only(&self) -> bool {
        true
    }
}

// =============================================================================
// 3. `schedule` ToolPack: create_trigger, list_triggers, cancel_trigger
// =============================================================================

pub struct CreateTriggerTool {
    store: Store,
    workspace_id: String,
    session_id: String,
}

impl AgentTool for CreateTriggerTool {
    fn name(&self) -> &'static str {
        "create_trigger"
    }
    fn description(&self) -> &'static str {
        "Create a recurring Cron or Webhook autonomous trigger in this workspace."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "Short label for this trigger." },
                "cron_expr": { "type": "string", "description": "Standard 5-field UTC cron expression, e.g. '0 9 * * 1-5'." },
                "webhook_slug": { "type": "string", "description": "Webhook slug for POST /webhooks/<slug>." },
                "prompt_template": { "type": "string", "description": "Prompt to execute when triggered." },
                "reuse_current_session": { "type": "boolean", "description": "If true, runs in this session; otherwise creates a fresh session." }
            },
            "required": ["name", "prompt_template"]
        })
    }
    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let name = args
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'name'".to_string())?
            .to_string();
        let prompt_template = args
            .get("prompt_template")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'prompt_template'".to_string())?
            .to_string();
        let schedule = if let Some(cron) = args.get("cron_expr").and_then(Value::as_str) {
            pb::upsert_trigger_request::Schedule::CronExpr(cron.to_string())
        } else if let Some(slug) = args.get("webhook_slug").and_then(Value::as_str) {
            pb::upsert_trigger_request::Schedule::WebhookSlug(slug.to_string())
        } else {
            return Err("provide either 'cron_expr' or 'webhook_slug'".into());
        };
        let target_session_id = if args
            .get("reuse_current_session")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            Some(self.session_id.clone())
        } else {
            None
        };
        let saved = self
            .store
            .upsert_trigger(pb::UpsertTriggerRequest {
                id: None,
                workspace_id: self.workspace_id.clone(),
                target_session_id,
                name,
                enabled: true,
                prompt_template,
                schedule: Some(schedule),
                webhook_secret_ref: args
                    .get("webhook_secret_ref")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                notify_binding_ids: Vec::new(),
            })
            .map_err(|e| e.message)?;
        Ok(format!("Created trigger {} ({})", saved.id, saved.name))
    }
    fn is_read_only(&self) -> bool {
        false
    }
}

pub struct ListTriggersTool {
    store: Store,
    workspace_id: String,
}

impl AgentTool for ListTriggersTool {
    fn name(&self) -> &'static str {
        "list_triggers"
    }
    fn description(&self) -> &'static str {
        "List autonomous triggers configured for this workspace."
    }
    fn parameters_schema(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }
    fn execute(&self, _args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let triggers = self
            .store
            .list_triggers(Some(&self.workspace_id))
            .map_err(|e| e.message)?;
        if triggers.is_empty() {
            return Ok("No triggers configured in this workspace.".into());
        }
        let lines: Vec<String> = triggers
            .into_iter()
            .map(|t| {
                format!(
                    "- {} [{}] enabled={} schedule={:?}",
                    t.id, t.name, t.enabled, t.schedule
                )
            })
            .collect();
        Ok(lines.join("\n"))
    }
    fn is_read_only(&self) -> bool {
        true
    }
}

pub struct CancelTriggerTool {
    store: Store,
    workspace_id: String,
}

impl AgentTool for CancelTriggerTool {
    fn name(&self) -> &'static str {
        "cancel_trigger"
    }
    fn description(&self) -> &'static str {
        "Delete an autonomous trigger by ID."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "trigger_id": { "type": "string" }
            },
            "required": ["trigger_id"]
        })
    }
    fn execute(&self, args: &Value, _ctx: &ToolContext) -> Result<String, String> {
        let id = args
            .get("trigger_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "missing 'trigger_id'".to_string())?;
        let existing = self.store.get_trigger(id).map_err(|e| e.message)?;
        if existing.workspace_id != self.workspace_id {
            return Err(format!(
                "access denied: trigger '{id}' belongs to another workspace"
            ));
        }
        self.store.delete_trigger(id).map_err(|e| e.message)?;
        Ok(format!("Deleted trigger {id}"))
    }
    fn is_read_only(&self) -> bool {
        false
    }
}

// =============================================================================
// 4. Multi-Provider Subagent Delegation Tool (PACK_DELEGATE)
// =============================================================================

pub struct SpawnAgentContext {
    pub store: Store,
    pub gate: Arc<InteractionGate>,
    pub session_bus: Arc<SessionEventBus>,
    pub backend_factory: BackendFactory,
    pub bridges: Option<Arc<RuntimeToolBridges>>,
    pub shared_policy: SharedApprovalPolicy,
    pub runtime: tokio::runtime::Handle,
    pub workspace: pb::Workspace,
    pub session: pb::Session,
    pub profile: pb::AgentProfile,
    pub parent_model: Option<pb::ModelSelection>,
    pub parent_policy: pb::ExecutionPolicy,
    pub workspace_root: PathBuf,
    pub run_id: String,
}

pub struct SpawnAgentTool {
    ctx: Arc<SpawnAgentContext>,
}

impl SpawnAgentTool {
    pub fn new(ctx: SpawnAgentContext) -> Self {
        Self { ctx: Arc::new(ctx) }
    }
}

impl AgentTool for SpawnAgentTool {
    fn name(&self) -> &str {
        "spawn_agent"
    }
    fn description(&self) -> &str {
        "Delegate a focused sub-task to an isolated subagent. Optionally specify account_id, model, and thinking to invoke a different LLM provider/model in the same workspace."
    }
    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Clear, self-contained task description for the subagent."
                },
                "label": {
                    "type": "string",
                    "description": "Short display label (e.g. 'Security Reviewer', 'Gemini Researcher')."
                },
                "account_id": {
                    "type": "string",
                    "description": "Optional provider account_id to run this subagent on (enables multi-provider delegation)."
                },
                "model": {
                    "type": "string",
                    "description": "Optional model override for the target provider."
                },
                "thinking": {
                    "type": "string",
                    "description": "Optional thinking/reasoning level override."
                },
                "max_steps": {
                    "type": "integer",
                    "description": "Maximum tool steps for the subagent (default: 6, max: 20)."
                },
                "read_only": {
                    "type": "boolean",
                    "description": "If true (default), restrict subagent to read-only filesystem and knowledge tools."
                }
            },
            "required": ["task"]
        })
    }
    fn execute(&self, args: &Value, tool_ctx: &ToolContext) -> Result<String, String> {
        let task = args
            .get("task")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "spawn_agent requires a non-empty 'task'".to_string())?
            .to_string();
        let label = args
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Subagent")
            .to_string();
        let read_only = args
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_steps = args
            .get("max_steps")
            .and_then(Value::as_u64)
            .unwrap_or(6)
            .clamp(1, 20) as usize;

        let mut model_selection = self.ctx.parent_model.clone().unwrap_or(pb::ModelSelection {
            account_id: String::new(),
            model: None,
            thinking: None,
        });
        if let Some(acct) = args
            .get("account_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model_selection.account_id = acct.to_string();
        }
        if let Some(model) = args
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model_selection.model = Some(model.to_string());
        }
        if let Some(thinking) = args
            .get("thinking")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            model_selection.thinking = Some(thinking.to_string());
        }

        let subagent_id = id("sub");
        let started = Instant::now();
        self.ctx.session_bus.publish(pb::SessionEvent {
            session_id: self.ctx.session.id.clone(),
            seq: 0,
            at_ms: now_ms(),
            ephemeral: true,
            payload: Some(pb::session_event::Payload::SubagentProgress(
                pb::SubagentProgress {
                    run_id: self.ctx.run_id.clone(),
                    subagent_id: subagent_id.clone(),
                    label: label.clone(),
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

        // Use an isolated one-shot child spec so subagents never read or mutate the parent
        // Session's `provider_session_id` and release their temporary browser session on Drop.
        let mut child_session = self.ctx.session.clone();
        child_session.id = subagent_id.clone();
        child_session.temporary = true;

        let child_account_id = model_selection.account_id.clone();
        let child_spec = RunBackendSpec {
            workspace: self.ctx.workspace.clone(),
            session: child_session,
            profile: self.ctx.profile.clone(),
            model_selection: Some(model_selection),
            temporary: true,
            lifecycle: ProviderSessionLifecycle::OneShotSubagent,
        };
        let backend = (self.ctx.backend_factory)(&child_spec).map_err(|e| e.message)?;

        // Monotonically attenuate parent ExecutionPolicy for child subagents (`child <= parent`).
        let child_exec_policy =
            crate::agent::sandbox::ExecutionPolicy::from_proto(&self.ctx.parent_policy)
                .attenuate_for_subagent(read_only);
        let child_shared_exec_policy =
            crate::agent::sandbox::SharedExecutionPolicy::new(child_exec_policy.clone());
        let child_policy = child_exec_policy.to_proto();
        let child_registry = build_tool_registry_for_policy(
            &child_policy,
            self.ctx.store.clone(),
            Arc::clone(&self.ctx.gate),
            self.ctx.runtime.clone(),
            &self.ctx.workspace.id,
            &self.ctx.session.id,
            &self.ctx.run_id,
            None,
        );

        let allow_shell = !read_only
            && child_exec_policy
                .capabilities
                .enabled_packs
                .iter()
                .any(|p| p == PACK_SHELL);
        let child_approval_policy = SharedApprovalPolicy::new(
            crate::agent::ToolApprovalPolicy::from_execution_policy(&child_exec_policy),
        );
        let child_gate = ToolApprovalGate::default();
        let child_events = {
            let rt = self.ctx.runtime.clone();
            let ix_gate = Arc::clone(&self.ctx.gate);
            let store = self.ctx.store.clone();
            let bus = Arc::clone(&self.ctx.session_bus);
            let gate_c = child_gate.clone();
            let policy_c = child_approval_policy.clone();
            let exec_policy_c = child_shared_exec_policy.clone();
            let ws_id = self.ctx.workspace.id.clone();
            let ses_id = self.ctx.session.id.clone();
            let run_id = self.ctx.run_id.clone();
            let sub_id = subagent_id.clone();
            let sub_label = label.clone();
            let cancel_c = tool_ctx.cancel.clone();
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
                // Intentionally not bridged from nested subagents (exhaustive match catches new
                // `AgentEvent` variants at compile time):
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
            workspace_root: self.ctx.workspace_root.clone(),
            max_steps,
            allow_shell,
            temp_chat: false,
            execution_policy: child_shared_exec_policy,
            approval_policy: child_approval_policy.clone(),
            ..AgentConfig::default()
        };
        let control = RunControl {
            cancel: tool_ctx.cancel.clone(),
            approvals: child_gate,
            approval_policy: child_approval_policy,
            events: child_events,
            ..RunControl::default()
        };
        let mut agent =
            CodingAgent::with_registry(BoxedBackend(backend), child_registry, child_config);
        if let Some(bridges) = &self.ctx.bridges {
            agent = agent
                .with_browser_fetch(bridges.browser_fetch_fn(child_account_id.clone()))
                .with_browser_control(
                    bridges.browser_control_fn(child_account_id, format!("sub:{subagent_id}")),
                );
        }
        let result = agent.run(&task, &control);
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match result {
            Ok(res) => {
                let ok = res.status == crate::agent::AgentStatus::Completed;
                self.ctx.session_bus.publish(pb::SessionEvent {
                    session_id: self.ctx.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentProgress(
                        pb::SubagentProgress {
                            run_id: self.ctx.run_id.clone(),
                            subagent_id: subagent_id.clone(),
                            label: label.clone(),
                            phase: "completed".into(),
                            detail: format!("{} steps ({} ms)", res.steps.len(), elapsed_ms),
                        },
                    )),
                });
                if let Ok(item) = self.ctx.store.append_timeline_item(pb::TimelineItem {
                    id: String::new(),
                    session_id: self.ctx.session.id.clone(),
                    seq: 0,
                    run_id: Some(self.ctx.run_id.clone()),
                    created_at_ms: now_ms(),
                    body: Some(pb::timeline_item::Body::SubagentSummary(
                        pb::SubagentSummaryItem {
                            subagent_id,
                            label,
                            task: task.clone(),
                            ok,
                            summary: res.final_response.clone(),
                            files_changed: res.files_changed,
                            elapsed_ms,
                        },
                    )),
                }) {
                    self.ctx.session_bus.publish_item(item);
                }
                Ok(res.final_response)
            }
            Err(err) => {
                self.ctx.session_bus.publish(pb::SessionEvent {
                    session_id: self.ctx.session.id.clone(),
                    seq: 0,
                    at_ms: now_ms(),
                    ephemeral: true,
                    payload: Some(pb::session_event::Payload::SubagentProgress(
                        pb::SubagentProgress {
                            run_id: self.ctx.run_id.clone(),
                            subagent_id,
                            label,
                            phase: "failed".into(),
                            detail: err.clone(),
                        },
                    )),
                });
                Err(err)
            }
        }
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn is_read_only_call(&self, args: &Value) -> bool {
        args.get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }
}

// =============================================================================
// 5. Policy-Driven ToolRegistry Assembly
// =============================================================================

#[allow(clippy::too_many_arguments)]
pub fn build_tool_registry_for_policy(
    policy: &pb::ExecutionPolicy,
    store: Store,
    gate: Arc<InteractionGate>,
    runtime: tokio::runtime::Handle,
    workspace_id: &str,
    session_id: &str,
    run_id: &str,
    delegate_ctx: Option<SpawnAgentContext>,
) -> ToolRegistry {
    let allowed = enabled_tool_names(policy);
    let enabled_packs: &[String] = policy
        .capabilities
        .as_ref()
        .map(|c| c.enabled_packs.as_slice())
        .unwrap_or(&[]);
    let mut registry = ToolRegistry::new();

    // Retain only allowed built-in coding/browser tools
    if !allowed.is_empty() {
        let mut coding = ToolRegistry::with_builtin_coding_tools();
        let all_names: Vec<String> = coding.tool_names().into_iter().collect();
        for name in all_names {
            if !allowed.contains(&name) {
                coding.remove(&name);
            }
        }
        registry = coding;
    }

    if enabled_packs.iter().any(|p| p == PACK_DELEGATE) {
        if let Some(dctx) = delegate_ctx {
            registry.register(Box::new(SpawnAgentTool::new(dctx)));
        }
    }

    if enabled_packs.iter().any(|p| p == PACK_INTERACT) {
        registry.register(Box::new(AskUserTool::new(
            gate,
            runtime,
            workspace_id.to_string(),
            session_id.to_string(),
            run_id.to_string(),
        )));
    }
    if enabled_packs.iter().any(|p| p == PACK_KNOWLEDGE) {
        registry.register(Box::new(SearchKnowledgeTool {
            store: store.clone(),
            workspace_id: workspace_id.to_string(),
        }));
        registry.register(Box::new(SaveNoteTool {
            store: store.clone(),
            workspace_id: workspace_id.to_string(),
        }));
        registry.register(Box::new(ListNotesTool {
            store: store.clone(),
            workspace_id: workspace_id.to_string(),
        }));
    }
    if enabled_packs.iter().any(|p| p == PACK_SCHEDULE) {
        registry.register(Box::new(CreateTriggerTool {
            store: store.clone(),
            workspace_id: workspace_id.to_string(),
            session_id: session_id.to_string(),
        }));
        registry.register(Box::new(ListTriggersTool {
            store: store.clone(),
            workspace_id: workspace_id.to_string(),
        }));
        registry.register(Box::new(CancelTriggerTool {
            store,
            workspace_id: workspace_id.to_string(),
        }));
    }

    registry
}
