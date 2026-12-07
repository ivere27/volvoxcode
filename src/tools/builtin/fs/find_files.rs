use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{catalog, ToolContext, ToolMeta, ToolResponse, ToolResult, TypedTool};

use super::collect_workspace_files;

#[derive(Debug, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindFilesArgs {
    /// Glob or substring pattern to match file paths (default '*').
    pub pattern: Option<String>,
    /// Optional subdirectory inside workspace.
    pub dir: Option<String>,
    /// Max files to return (default 100, max 500).
    pub limit: Option<u64>,
}

pub struct FindFilesTool;

impl TypedTool for FindFilesTool {
    type Args = FindFilesArgs;

    fn meta(&self) -> ToolMeta {
        catalog::FIND_FILES.into()
    }

    fn run(&self, args: FindFilesArgs, ctx: &ToolContext) -> ToolResult {
        let pattern = args.pattern.as_deref().unwrap_or("*").trim();
        let sub_dir = args.dir.as_deref().unwrap_or(".");
        let limit = args.limit.unwrap_or(100).clamp(1, 500) as usize;

        let jail = ctx.jail()?;
        let start_dir = ctx.resolve_workspace_path(sub_dir)?;
        let canon_root = ctx.canon_root();
        let mut matches = Vec::new();
        collect_workspace_files(
            &canon_root,
            &start_dir,
            pattern,
            limit,
            &ctx.cancel,
            Some(&jail),
            &mut matches,
        );

        if matches.is_empty() {
            return Ok(ToolResponse::text(format!(
                "No files matched pattern '{pattern}'."
            )));
        }
        let lines: Vec<String> = matches.iter().map(|p| ctx.rel_to_root(p)).collect();
        Ok(ToolResponse::text(format!(
            "Found {} file(s):\n{}",
            lines.len(),
            lines.join("\n")
        )))
    }
}
