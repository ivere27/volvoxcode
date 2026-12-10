use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

use super::{non_empty_command, require_shell, resolve_cwd};

const MAX_PROCESS_WAIT_SECS: u64 = 60;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StartProcessArgs {
    /// Native shell command string to start.
    pub command: String,
    /// Optional working directory relative to workspace root.
    pub cwd: Option<String>,
}

pub struct StartProcessTool;

impl TypedTool for StartProcessTool {
    type Args = StartProcessArgs;

    fn meta(&self) -> ToolMeta {
        catalog::START_PROCESS.into()
    }

    fn run(&self, args: StartProcessArgs, ctx: &ToolContext) -> ToolResult {
        require_shell(ctx)?;
        let command_str = non_empty_command(&args.command)?;
        let cwd = resolve_cwd(args.cwd.as_deref(), ctx)?;
        let policy = ctx.execution_policy.snapshot();
        let (proxy_uds_path, proxy_tcp_port) = ctx.resolve_proxy(&policy);
        let id = ctx
            .background
            .start_sandboxed(
                command_str,
                &cwd,
                &ctx.workspace_root,
                &policy,
                ctx.volvoxcode_home.as_deref(),
                ctx.session_tmp_dir.as_deref(),
                ctx.environment.as_ref(),
                proxy_uds_path.as_deref(),
                proxy_tcp_port,
            )
            .map_err(ToolError::exec)?;
        Ok(ToolResponse::text(format!(
            "Started background process #{id}: {command_str}\nUse process_output {{\"id\": {id}}} to read new output and stop_process to stop it."
        )))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProcessOutputArgs {
    /// Process id returned by start_process.
    pub id: u64,
    /// Optional: wait up to N seconds for new output or exit (max 60).
    pub wait_secs: Option<u64>,
}

pub struct ProcessOutputTool;

impl TypedTool for ProcessOutputTool {
    type Args = ProcessOutputArgs;

    fn meta(&self) -> ToolMeta {
        catalog::PROCESS_OUTPUT.into()
    }

    fn run(&self, args: ProcessOutputArgs, ctx: &ToolContext) -> ToolResult {
        let id = args.id;
        let wait = args.wait_secs.unwrap_or(0).min(MAX_PROCESS_WAIT_SECS);
        let unknown = || {
            ToolError::exec(format!(
                "unknown background process #{id}. Known: [{}]",
                ctx.background.list().join("; ")
            ))
        };
        let deadline = Instant::now() + Duration::from_secs(wait);
        loop {
            let (code, unread) = ctx.background.status(id).ok_or_else(unknown)?;
            if code.is_some() || unread || ctx.is_cancelled() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let (_, report) = ctx.background.poll(id).ok_or_else(unknown)?;
        Ok(ToolResponse::text(report))
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StopProcessArgs {
    /// Process id returned by start_process.
    pub id: u64,
}

pub struct StopProcessTool;

impl TypedTool for StopProcessTool {
    type Args = StopProcessArgs;

    fn meta(&self) -> ToolMeta {
        catalog::STOP_PROCESS.into()
    }

    fn run(&self, args: StopProcessArgs, ctx: &ToolContext) -> ToolResult {
        let id = args.id;
        if !ctx.background.kill(id) {
            return Err(ToolError::exec(format!("unknown background process #{id}")));
        }
        let tail = ctx
            .background
            .poll(id)
            .map(|(_, r)| format!("\n{r}"))
            .unwrap_or_default();
        Ok(ToolResponse::text(format!(
            "Killed background process #{id}.{tail}"
        )))
    }
}
