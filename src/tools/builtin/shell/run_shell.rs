use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::agent::events::OutputStream;
use crate::agent::process::{format_report, CapturedProcess};
use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

use super::{
    emit_stream_buf, non_empty_command, require_shell, resolve_cwd, SHELL_STREAM_MAX_BYTES,
};

const SHELL_STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(100);
const SHELL_STREAM_COALESCE_BYTES: usize = 4 * 1024;
const MAX_SHELL_TIMEOUT_SECS: u64 = 600;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RunShellArgs {
    /// Native shell command string to execute.
    pub command: String,
    /// Optional working directory relative to workspace root.
    pub cwd: Option<String>,
    /// Optional timeout override in seconds (default 60, max 600).
    pub timeout_secs: Option<u64>,
}

/// Blocking, cancellable, sandboxed shell command execution that kills the entire process tree on stop.
pub struct ShellTool;

impl TypedTool for ShellTool {
    type Args = RunShellArgs;

    fn meta(&self) -> ToolMeta {
        catalog::RUN_SHELL.into()
    }

    fn run(&self, args: RunShellArgs, ctx: &ToolContext) -> ToolResult {
        require_shell(ctx)?;
        let command_str = non_empty_command(&args.command)?;
        let cwd = resolve_cwd(args.cwd.as_deref(), ctx)?;
        let timeout = args
            .timeout_secs
            .map(|s| Duration::from_secs(s.clamp(1, MAX_SHELL_TIMEOUT_SECS)))
            .unwrap_or(ctx.shell_timeout);

        let policy = ctx.execution_policy.snapshot();
        let (proxy_uds_path, proxy_tcp_port) = ctx.resolve_proxy(&policy);
        let mut proc = CapturedProcess::spawn_sandboxed(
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

        let deadline = Instant::now() + timeout;
        let mut stdout_off = 0usize;
        let mut stderr_off = 0usize;
        let mut pending_out = String::new();
        let mut pending_err = String::new();
        let mut emitted_bytes = 0usize;
        let mut last_flush = Instant::now();

        let mut drain_stream = |proc: &CapturedProcess, force_flush: bool| {
            let Some(cb) = &ctx.on_output else {
                return;
            };
            if emitted_bytes >= SHELL_STREAM_MAX_BYTES {
                pending_out.clear();
                pending_err.clear();
                return;
            }
            loop {
                let (out_chunk, err_chunk) = proc.take_output_since(
                    &mut stdout_off,
                    &mut stderr_off,
                    SHELL_STREAM_COALESCE_BYTES,
                    force_flush,
                );
                let got_any = !out_chunk.is_empty() || !err_chunk.is_empty();
                if !out_chunk.is_empty() {
                    pending_out.push_str(&out_chunk);
                }
                if !err_chunk.is_empty() {
                    pending_err.push_str(&err_chunk);
                }
                let pending_len = pending_out.len() + pending_err.len();
                let should_flush = force_flush
                    || pending_len >= SHELL_STREAM_COALESCE_BYTES
                    || (pending_len > 0 && last_flush.elapsed() >= SHELL_STREAM_FLUSH_INTERVAL);
                if should_flush && pending_len > 0 {
                    emit_stream_buf(
                        cb,
                        OutputStream::Stdout,
                        &mut pending_out,
                        &mut emitted_bytes,
                    );
                    emit_stream_buf(
                        cb,
                        OutputStream::Stderr,
                        &mut pending_err,
                        &mut emitted_bytes,
                    );
                    last_flush = Instant::now();
                }
                if !force_flush || !got_any || emitted_bytes >= SHELL_STREAM_MAX_BYTES {
                    break;
                }
            }
        };

        loop {
            drain_stream(&proc, false);
            if let Some(code) = proc.poll_exit() {
                if proc.readers_finished() {
                    proc.join_readers();
                    drain_stream(&proc, true);
                    let (o, e) = proc.output_since(0, 0);
                    return Ok(ToolResponse::text(format_report(Some(code), &o, &e)));
                }
            }
            let stop = if ctx.is_cancelled() {
                Some(("cancelled".to_owned(), true))
            } else if Instant::now() >= deadline {
                Some((
                    format!("command timed out after {}s", timeout.as_secs()),
                    false,
                ))
            } else {
                None
            };
            if let Some((reason, was_cancelled)) = stop {
                proc.kill();
                proc.join_readers();
                drain_stream(&proc, true);
                let (o, e) = proc.output_since(0, 0);
                let msg = format!("{reason}: {command_str}\n{}", format_report(None, &o, &e));
                return Err(if was_cancelled {
                    ToolError::cancelled(msg)
                } else {
                    ToolError::exec(msg)
                });
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}
