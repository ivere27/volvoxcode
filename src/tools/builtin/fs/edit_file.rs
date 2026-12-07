use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

use super::MAX_TEXT_FILE_BYTES;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EditFileArgs {
    /// File path relative to workspace root.
    pub path: String,
    /// Exact existing text block to find.
    pub old_text: String,
    /// Replacement text block.
    pub new_text: String,
    /// If true, replace all occurrences instead of requiring a unique match.
    pub replace_all: Option<bool>,
}

pub struct EditFileTool;

impl TypedTool for EditFileTool {
    type Args = EditFileArgs;

    fn meta(&self) -> ToolMeta {
        catalog::EDIT_FILE.into()
    }

    fn run(&self, args: EditFileArgs, ctx: &ToolContext) -> ToolResult {
        if args.old_text.is_empty() {
            return Err(ToolError::invalid(
                "'old_text' must not be empty (use write_file to overwrite or create files)",
            ));
        }
        let replace_all = args.replace_all.unwrap_or(false);
        let jail = ctx.jail()?;
        let (_, original) = jail.read_text(&args.path, MAX_TEXT_FILE_BYTES)?;

        let count = original.matches(&args.old_text).count();
        if count == 0 {
            return Err(ToolError::exec(format!(
                "'old_text' not found in '{}'. Read the file first to verify exact lines and indentation.",
                args.path
            )));
        }
        if count > 1 && !replace_all {
            return Err(ToolError::exec(format!(
                "'old_text' matched {count} locations in '{}'. Include more surrounding context lines or set \"replace_all\": true.",
                args.path
            )));
        }

        let updated = if replace_all {
            original.replace(&args.old_text, &args.new_text)
        } else {
            original.replacen(&args.old_text, &args.new_text, 1)
        };

        let path =
            jail.write_text_atomic(&args.path, &updated, Some(&original), MAX_TEXT_FILE_BYTES)?;
        ctx.record_change(&path);

        Ok(ToolResponse::text(format!(
            "Edited '{}' ({} replacement(s), -{} / +{} lines).",
            args.path,
            if replace_all { count } else { 1 },
            args.old_text.lines().count(),
            args.new_text.lines().count()
        )))
    }
}
