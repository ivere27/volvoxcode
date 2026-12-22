use std::sync::Arc;

use serde_json::Value;

use crate::agent::events::{ToolCallRequest, ToolOutput};
use crate::tools::{catalog, Tool, ToolContext, ToolError, ToolMeta, ToolResult};

use super::BrowserRuntime;

/// Private per-run marker stored in `ToolContext::run_state()` once `{"action":"help"}`
/// has been returned to the model in an earlier step of the current run.
#[derive(Clone, Copy, Default)]
struct BrowserHelpUnlocked(bool);

/// Explicitly mark `browser_control` help as acknowledged in `ctx` (useful in direct unit tests).
pub fn acknowledge_browser_help(ctx: &ToolContext) {
    ctx.run_state().set(BrowserHelpUnlocked(true));
}

/// Stateful interactive browser control tool with progressive `help` disclosure.
///
/// The initial prompt exposes only `{"action":"help"}`. Once a step finishes with an `ok`
/// `browser_control` `help` call, [`Tool::on_step_complete`] unlocks full browser actions
/// for subsequent steps of that run — keeping `CodingAgent` and `ToolContext` completely
/// decoupled from `browser_control`.
pub struct BrowserControlTool {
    runtime: Option<Arc<dyn BrowserRuntime>>,
}

impl BrowserControlTool {
    pub fn new(runtime: Option<Arc<dyn BrowserRuntime>>) -> Self {
        Self { runtime }
    }
}

impl Tool for BrowserControlTool {
    fn meta(&self) -> ToolMeta {
        catalog::BROWSER_CONTROL.into()
    }

    fn parameters_schema(&self) -> Value {
        crate::browser_control::schema()
    }

    fn initial_parameters_schema(&self) -> Value {
        if self.runtime.as_ref().is_some_and(|r| r.help_acknowledged()) {
            crate::browser_control::schema()
        } else {
            crate::browser_control::help_schema()
        }
    }

    fn execute(&self, args: &Value, ctx: &ToolContext) -> ToolResult {
        crate::browser_control::validate_args(args).map_err(ToolError::invalid)?;
        if args["action"] == "help" {
            return Ok(crate::browser_control::agent_help().into());
        }
        let unlocked = self.runtime.as_ref().is_some_and(|r| r.help_acknowledged())
            || ctx
                .run_state()
                .get_cloned::<BrowserHelpUnlocked>()
                .is_some_and(|s| s.0);
        if !unlocked {
            return Err(ToolError::exec(
                "First call browser_control with {\"action\":\"help\"} on its own and read the result before requesting browser actions. This action was not executed.",
            ));
        }
        let runtime = self.runtime.as_ref().ok_or_else(|| {
            ToolError::unavailable(
                "browser_control is unavailable in this agent context (no browser runtime attached)",
            )
        })?;
        runtime.control(args, &ctx.cancel)
    }

    fn on_step_complete(&self, batch: &[(&ToolCallRequest, &ToolOutput)], ctx: &ToolContext) {
        if batch.iter().any(|(call, out)| {
            call.tool == catalog::BROWSER_CONTROL.name && call.args["action"] == "help" && out.ok
        }) {
            acknowledge_browser_help(ctx);
        }
    }
}
