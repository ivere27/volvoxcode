use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};
use crate::tree_sitter_diff::{find_references_in_files, split_name_path};

use super::super::fs::read_text;
use super::{ast_source_files, AST_MAX_DIR_FILES};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindReferencesArgs {
    /// Symbol name or Parent/member (e.g. 'execute' or 'Grep::execute').
    pub name: String,
    /// File or directory to search (default: workspace root).
    pub path: Option<String>,
    /// Include references inside tests (default false).
    pub include_tests: Option<bool>,
    /// Max references to return (default 20, max 50).
    pub max_results: Option<u64>,
}

pub struct FindReferencesTool;

impl TypedTool for FindReferencesTool {
    type Args = FindReferencesArgs;

    fn meta(&self) -> ToolMeta {
        catalog::FIND_REFERENCES.into()
    }

    fn run(&self, args: FindReferencesArgs, ctx: &ToolContext) -> ToolResult {
        let parts = split_name_path(&args.name);
        let Some(&leaf) = parts.last() else {
            return Err(ToolError::invalid("'name' must not be empty"));
        };
        let include_tests = args.include_tests.unwrap_or(false);
        let max = args.max_results.unwrap_or(20).clamp(1, 50) as usize;
        let start = ctx.resolve_workspace_path(args.path.as_deref().unwrap_or("."))?;
        let (file_paths, capped) = ast_source_files(ctx, &start);

        let mut sources: Vec<(PathBuf, String)> = Vec::new();
        for fp in file_paths {
            if ctx.is_cancelled() {
                break;
            }
            let Ok(src) = read_text(&fp) else { continue };
            if !src.contains(leaf) {
                continue;
            }
            sources.push((PathBuf::from(ctx.rel_to_root(&fp)), src));
        }
        let refs = find_references_in_files(&args.name, &sources, include_tests, max);
        if refs.is_empty() {
            let mut msg = format!("No references to '{}' found.", args.name);
            if capped {
                msg.push_str(" [file limit reached; narrow path]");
            }
            return Ok(ToolResponse::text(msg));
        }

        let mut files_count = 0usize;
        let mut body = String::new();
        let mut cur_file: Option<&Path> = None;
        for r in &refs {
            if cur_file != Some(r.file.as_path()) {
                files_count += 1;
                cur_file = Some(r.file.as_path());
                body.push_str(&r.file.to_string_lossy().replace('\\', "/"));
                body.push('\n');
            }
            let scope = r.enclosing_sig.as_deref().unwrap_or("module");
            body.push_str(&format!("  {} [{scope}]  {}\n", r.line, r.call_line));
        }
        let mut out = format!(
            "Found {} reference(s) to '{}' in {files_count} file(s):\n{body}",
            refs.len(),
            args.name
        );
        if refs.len() >= max {
            out.push_str("[limit reached; pass a narrower path or increase max_results]\n");
        }
        if capped {
            out.push_str(&format!(
                "[only the first {AST_MAX_DIR_FILES} files were scanned]\n"
            ));
        }
        Ok(ToolResponse::text(out.trim_end().to_owned()))
    }
}
