use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
    DEFAULT_MAX_OUTPUT_CHARS,
};

use super::MAX_TEXT_FILE_BYTES;

const DEFAULT_READ_LINES: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadFileArgs {
    /// File path relative to workspace root.
    pub path: String,
    /// Optional 1-based start line.
    pub start_line: Option<u64>,
    /// Optional 1-based inclusive end line.
    pub end_line: Option<u64>,
}

pub struct ReadFileTool;

impl TypedTool for ReadFileTool {
    type Args = ReadFileArgs;

    fn meta(&self) -> ToolMeta {
        catalog::READ_FILE.into()
    }

    fn run(&self, args: ReadFileArgs, ctx: &ToolContext) -> ToolResult {
        let raw_path = args.path.as_str();
        let jail = ctx.jail()?;
        let (path, content) = jail.read_text(raw_path, MAX_TEXT_FILE_BYTES).map_err(|e| {
            let msg = e.into_tool_error();
            if msg.contains("denied") || msg.contains("escalation") {
                ToolError::denied(msg)
            } else {
                ToolError::exec(format!(
                    "read '{raw_path}': {msg} (binary or non-UTF-8 files are not supported)"
                ))
            }
        })?;

        let total = content.lines().count();
        if total == 0 {
            return Ok(ToolResponse::text(format!(
                "File '{raw_path}' is empty (0 lines)."
            )));
        }

        let start = args.start_line.unwrap_or(1).max(1) as usize;
        if start > total {
            return Err(ToolError::invalid(format!(
                "start_line {start} exceeds file length ({total} lines)"
            )));
        }
        let end = args
            .end_line
            .unwrap_or((start + DEFAULT_READ_LINES - 1) as u64)
            .max(start as u64)
            .min(total as u64)
            .min((start.saturating_add(DEFAULT_READ_LINES - 1)) as u64) as usize;

        let mut numbered = Vec::with_capacity(end - start + 1);
        for (idx, line) in content
            .lines()
            .skip(start - 1)
            .take(end - start + 1)
            .enumerate()
        {
            numbered.push(format!("{:>4} | {}", start + idx, line));
        }
        let body = numbered.join("\n");
        let mut out = format!("File: {raw_path} (lines {start}..={end} of {total})\n{body}");
        if end < total {
            out.push_str(&format!(
                "\n... [{} more line(s); call read_file with start_line={}]",
                total - end,
                end + 1
            ));
        }
        if ctx.dedup_reads && out.chars().count() <= DEFAULT_MAX_OUTPUT_CHARS {
            let hash = crate::domain::digest(body.as_bytes());
            let short = hash[..12].to_owned();
            if ctx.check_and_update_read_cache(path, start, end, hash) {
                return Ok(ToolResponse::text(format!(
                    "File: {raw_path} (lines {start}..={end} of {total}) [unchanged since earlier read in this session; sha256={short}]"
                )));
            }
        }
        Ok(ToolResponse::text(out))
    }
}
