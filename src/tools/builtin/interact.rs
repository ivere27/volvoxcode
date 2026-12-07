//! `interact` ToolPack: `ask_user`.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::core::interaction_gate::InteractionGate;
use crate::rpc::pb;
use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionOptionArg {
    /// Stable option identifier returned in `selected_option_ids`.
    pub id: String,
    /// Human-readable option label.
    pub label: String,
    /// Optional helper description shown under the option.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AskUserArgs {
    /// The question to display to the user.
    #[schemars(length(min = 1))]
    pub question: String,
    /// Optional clickable choices.
    pub options: Option<Vec<QuestionOptionArg>>,
    /// Allow selecting multiple choices (default false).
    pub multi_select: Option<bool>,
    /// Allow a free-text reply in addition to options (default true).
    pub allow_free_text: Option<bool>,
}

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

impl TypedTool for AskUserTool {
    type Args = AskUserArgs;

    fn meta(&self) -> ToolMeta {
        catalog::ASK_USER.into()
    }

    fn run(&self, args: AskUserArgs, ctx: &ToolContext) -> ToolResult {
        let options: Vec<pb::QuestionOption> = args
            .options
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(i, opt)| pb::QuestionOption {
                id: if opt.id.trim().is_empty() {
                    format!("opt_{}", i + 1)
                } else {
                    opt.id
                },
                label: opt.label,
                description: opt.description.unwrap_or_default(),
            })
            .collect();

        let prompt = pb::interaction::Prompt::UserQuestion(pb::UserQuestionPrompt {
            question: args.question,
            options,
            multi_select: args.multi_select.unwrap_or(false),
            allow_free_text: args.allow_free_text.unwrap_or(true),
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
            .map_err(|e| ToolError::exec(e.message))?;

        match resolved.resolution.and_then(|r| r.decision) {
            Some(pb::interaction_resolution::Decision::UserQuestion(ans)) => {
                Ok(ToolResponse::text(
                    serde_json::to_string(&json!({
                        "selected_option_ids": ans.selected_option_ids,
                        "free_text": ans.free_text,
                    }))
                    .unwrap_or_default(),
                ))
            }
            _ => Err(ToolError::exec(
                "interaction resolved without user question answer",
            )),
        }
    }
}
