//! Shell command and background process tools (`shell` pack).

pub mod process;
pub mod run_shell;

pub use process::{
    ProcessOutputArgs, ProcessOutputTool, StartProcessArgs, StartProcessTool, StopProcessArgs,
    StopProcessTool,
};
pub use run_shell::{RunShellArgs, ShellTool};

use std::path::PathBuf;

use crate::agent::events::OutputStream;
use crate::tools::{ToolContext, ToolError, ToolOutputFn};

pub(crate) const SHELL_STREAM_MAX_BYTES: usize = 64 * 1024;

pub(crate) fn resolve_cwd(cwd: Option<&str>, ctx: &ToolContext) -> Result<PathBuf, ToolError> {
    match cwd {
        Some(sub) if !sub.trim().is_empty() => ctx.resolve_workspace_path(sub),
        _ => Ok(ctx.workspace_root.clone()),
    }
}

pub(crate) fn require_shell(ctx: &ToolContext) -> Result<(), ToolError> {
    if ctx.policy.has_pack(crate::core::model::PACK_SHELL) {
        Ok(())
    } else {
        Err(ToolError::denied(
            "shell tools are disabled by current policy",
        ))
    }
}

pub(crate) fn non_empty_command(command: &str) -> Result<&str, ToolError> {
    if command.trim().is_empty() {
        return Err(ToolError::invalid("'command' must not be empty"));
    }
    Ok(command)
}

fn slice_utf8_max_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn emit_stream_buf(
    cb: &ToolOutputFn,
    stream: OutputStream,
    buf: &mut String,
    emitted_bytes: &mut usize,
) {
    if buf.is_empty() {
        return;
    }
    let remaining = SHELL_STREAM_MAX_BYTES.saturating_sub(*emitted_bytes);
    if remaining == 0 {
        buf.clear();
        return;
    }
    let chunk = slice_utf8_max_bytes(buf, remaining);
    if !chunk.is_empty() {
        cb(stream, chunk);
        *emitted_bytes += chunk.len();
    }
    buf.clear();
}
