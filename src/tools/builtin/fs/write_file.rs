use schemars::JsonSchema;
use serde::Deserialize;

use crate::agent::sandbox::JailError;
use crate::tools::{catalog, ToolContext, ToolMeta, ToolResponse, ToolResult, TypedTool};

use super::MAX_TEXT_FILE_BYTES;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteFileArgs {
    /// File path relative to workspace root.
    pub path: String,
    /// Full text content to write.
    pub content: String,
}

pub struct WriteFileTool;

impl TypedTool for WriteFileTool {
    type Args = WriteFileArgs;

    fn meta(&self) -> ToolMeta {
        catalog::WRITE_FILE.into()
    }

    fn run(&self, args: WriteFileArgs, ctx: &ToolContext) -> ToolResult {
        let jail = ctx.jail()?;
        let original = match jail.read_text(&args.path, MAX_TEXT_FILE_BYTES) {
            Ok((_, text)) => Some(text),
            Err(e @ JailError::DeniedHard(_)) | Err(e @ JailError::NeedsEscalation { .. }) => {
                return Err(e.into());
            }
            Err(JailError::Io(_)) => None,
        };
        let path = jail.write_text_atomic(
            &args.path,
            &args.content,
            original.as_deref(),
            MAX_TEXT_FILE_BYTES,
        )?;
        ctx.record_change(&path);

        Ok(ToolResponse::text(format!(
            "Wrote {} bytes ({} lines) to '{}'.",
            args.content.len(),
            args.content.lines().count(),
            args.path
        )))
    }
}
