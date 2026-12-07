//! `schedule` ToolPack: `create_trigger`, `list_triggers`, `cancel_trigger`.

use schemars::JsonSchema;
use serde::Deserialize;

use crate::rpc::pb;
use crate::store::Store;
use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

// ----------------------------------------------------------------------------
// create_trigger
// ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateTriggerArgs {
    /// Short label for this trigger.
    pub name: String,
    /// Standard 5-field UTC cron expression, e.g. '0 9 * * 1-5'.
    pub cron_expr: Option<String>,
    /// Webhook slug for POST /webhooks/<slug>.
    pub webhook_slug: Option<String>,
    /// Optional SecretStore key authenticating incoming webhook requests.
    pub webhook_secret_ref: Option<String>,
    /// Prompt to execute when triggered.
    pub prompt_template: String,
    /// If true, runs in this session; otherwise creates a fresh session.
    pub reuse_current_session: Option<bool>,
}

pub struct CreateTriggerTool {
    store: Store,
    workspace_id: String,
    session_id: String,
}

impl CreateTriggerTool {
    pub fn new(
        store: Store,
        workspace_id: impl Into<String>,
        session_id: impl Into<String>,
    ) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
            session_id: session_id.into(),
        }
    }
}

impl TypedTool for CreateTriggerTool {
    type Args = CreateTriggerArgs;

    fn meta(&self) -> ToolMeta {
        catalog::CREATE_TRIGGER.into()
    }

    fn run(&self, args: CreateTriggerArgs, _ctx: &ToolContext) -> ToolResult {
        let name = args.name.trim();
        if name.is_empty() {
            return Err(ToolError::invalid("'name' must not be empty"));
        }
        let prompt_template = args.prompt_template.trim();
        if prompt_template.is_empty() {
            return Err(ToolError::invalid("'prompt_template' must not be empty"));
        }
        let non_empty = |opt: Option<String>| {
            opt.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            })
        };
        let cron_expr = non_empty(args.cron_expr);
        let webhook_slug = non_empty(args.webhook_slug);
        let schedule = match (cron_expr, webhook_slug) {
            (Some(cron), None) => pb::upsert_trigger_request::Schedule::CronExpr(cron),
            (None, Some(slug)) => pb::upsert_trigger_request::Schedule::WebhookSlug(slug),
            (Some(_), Some(_)) => {
                return Err(ToolError::invalid(
                    "provide either 'cron_expr' or 'webhook_slug', not both",
                ));
            }
            (None, None) => {
                return Err(ToolError::invalid(
                    "provide either 'cron_expr' or 'webhook_slug'",
                ));
            }
        };
        let target_session_id = if args.reuse_current_session.unwrap_or(false) {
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
                name: name.to_owned(),
                enabled: true,
                prompt_template: prompt_template.to_owned(),
                schedule: Some(schedule),
                webhook_secret_ref: non_empty(args.webhook_secret_ref),
                notify_binding_ids: Vec::new(),
            })
            .map_err(|e| ToolError::exec(e.message))?;
        Ok(ToolResponse::text(format!(
            "Created trigger {} ({})",
            saved.id, saved.name
        )))
    }
}

// ----------------------------------------------------------------------------
// list_triggers
// ----------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListTriggersArgs {}

pub struct ListTriggersTool {
    store: Store,
    workspace_id: String,
}

impl ListTriggersTool {
    pub fn new(store: Store, workspace_id: impl Into<String>) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
        }
    }
}

impl TypedTool for ListTriggersTool {
    type Args = ListTriggersArgs;

    fn meta(&self) -> ToolMeta {
        catalog::LIST_TRIGGERS.into()
    }

    fn run(&self, _args: ListTriggersArgs, _ctx: &ToolContext) -> ToolResult {
        let triggers = self
            .store
            .list_triggers(Some(&self.workspace_id))
            .map_err(|e| ToolError::exec(e.message))?;
        if triggers.is_empty() {
            return Ok(ToolResponse::text(
                "No triggers configured in this workspace.",
            ));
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
        Ok(ToolResponse::text(lines.join("\n")))
    }
}

// ----------------------------------------------------------------------------
// cancel_trigger
// ----------------------------------------------------------------------------

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CancelTriggerArgs {
    /// ID of the trigger to delete.
    pub trigger_id: String,
}

pub struct CancelTriggerTool {
    store: Store,
    workspace_id: String,
}

impl CancelTriggerTool {
    pub fn new(store: Store, workspace_id: impl Into<String>) -> Self {
        Self {
            store,
            workspace_id: workspace_id.into(),
        }
    }
}

impl TypedTool for CancelTriggerTool {
    type Args = CancelTriggerArgs;

    fn meta(&self) -> ToolMeta {
        catalog::CANCEL_TRIGGER.into()
    }

    fn run(&self, args: CancelTriggerArgs, _ctx: &ToolContext) -> ToolResult {
        let existing = self
            .store
            .get_trigger(&args.trigger_id)
            .map_err(|e| ToolError::exec(e.message))?;
        if existing.workspace_id != self.workspace_id {
            return Err(ToolError::denied(format!(
                "trigger '{}' belongs to another workspace",
                args.trigger_id
            )));
        }
        self.store
            .delete_trigger(&args.trigger_id)
            .map_err(|e| ToolError::exec(e.message))?;
        Ok(ToolResponse::text(format!(
            "Deleted trigger {}",
            args.trigger_id
        )))
    }
}
