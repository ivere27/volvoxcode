//! `delegate` ToolPack: single unified `spawn_agent` backed by the [`SubagentRunner`] trait.
//!
//! Replaces the two divergent legacy `SpawnAgentTool` definitions (`agent/tools.rs` and `core/tools.rs`),
//! enforcing:
//! - Argument-aware concurrency: `read_only = true` (default) runs in parallel; `read_only = false`
//!   runs sequentially so concurrent writers never conflict on workspace files.
//! - Automatic `ctx.record_relative_changes(&outcome.files_changed)` so the parent session tracks
//!   mutated files and invalidates stale `read_file` cache entries.

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::agent::cancel::CancelToken;
use crate::tools::{
    catalog, Concurrency, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRequest {
    pub task: String,
    pub label: String,
    pub read_only: bool,
    pub max_steps: usize,
    pub account_id: Option<String>,
    pub model: Option<String>,
    pub thinking: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentOutcome {
    pub summary: String,
    pub files_changed: Vec<String>,
}

/// Runtime port executing an isolated subagent run on behalf of `spawn_agent`.
pub trait SubagentRunner: Send + Sync {
    fn run(&self, req: SubagentRequest, cancel: &CancelToken)
        -> Result<SubagentOutcome, ToolError>;
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpawnAgentArgs {
    /// Self-contained task description for the subagent, including what files/modules to inspect and what concise findings to return.
    #[schemars(length(min = 1))]
    pub task: String,
    /// Short 2-5 word role or task title shown in the live status line (e.g. 'Security Reviewer', 'Trace auth flow'; truncated to 60 chars).
    pub label: Option<String>,
    /// Optional provider account_id to run this subagent on (enables multi-provider delegation).
    pub account_id: Option<String>,
    /// Optional model override for the target provider.
    pub model: Option<String>,
    /// Optional thinking/reasoning level override.
    pub thinking: Option<String>,
    /// Maximum tool steps for the subagent (default: 6, clamped to 1..=20).
    pub max_steps: Option<u64>,
    /// When true (default), restricts the subagent to read-only exploration tools so parallel workers cannot conflict on files.
    pub read_only: Option<bool>,
}

pub struct SpawnAgentTool {
    runner: Option<Arc<dyn SubagentRunner>>,
}

impl SpawnAgentTool {
    pub fn new(runner: Option<Arc<dyn SubagentRunner>>) -> Self {
        Self { runner }
    }
}

impl TypedTool for SpawnAgentTool {
    type Args = SpawnAgentArgs;

    fn meta(&self) -> ToolMeta {
        catalog::SPAWN_AGENT.into()
    }

    fn concurrency_for(&self, args: &SpawnAgentArgs) -> Concurrency {
        if args.read_only.unwrap_or(true) {
            Concurrency::Parallel
        } else {
            Concurrency::Sequential
        }
    }

    fn run(&self, args: SpawnAgentArgs, ctx: &ToolContext) -> ToolResult {
        let Some(runner) = &self.runner else {
            return Err(ToolError::unavailable(
                "spawn_agent is unavailable in this agent context (worker sub-agents cannot recursively spawn sub-agents)",
            ));
        };
        let task = args.task.trim();
        if task.is_empty() {
            return Err(ToolError::invalid("'task' must not be empty"));
        }
        let label: String = args
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(60).collect())
            .unwrap_or_else(|| {
                task.lines()
                    .next()
                    .unwrap_or("Subagent")
                    .chars()
                    .take(36)
                    .collect()
            });
        let read_only = args.read_only.unwrap_or(true);
        let max_steps = args.max_steps.unwrap_or(6).clamp(1, 20) as usize;
        let trim_opt = |opt: Option<String>| {
            opt.and_then(|s| {
                let t = s.trim();
                (!t.is_empty()).then(|| t.to_owned())
            })
        };

        let outcome = runner.run(
            SubagentRequest {
                task: task.to_owned(),
                label,
                read_only,
                max_steps,
                account_id: trim_opt(args.account_id),
                model: trim_opt(args.model),
                thinking: trim_opt(args.thinking),
            },
            &ctx.cancel,
        )?;
        if !outcome.files_changed.is_empty() {
            ctx.record_relative_changes(&outcome.files_changed);
        }
        Ok(ToolResponse::text(outcome.summary))
    }
}
