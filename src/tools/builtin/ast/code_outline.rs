use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};
use crate::tree_sitter_diff::extract_symbols;

use super::super::fs::read_text;
use super::{ast_source_files, render_outline, AST_MAX_DIR_FILES, AST_OUTPUT_BUDGET_CHARS};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodeOutlineArgs {
    /// Source file or directory relative to workspace root.
    pub path: String,
}

pub struct CodeOutlineTool;

impl TypedTool for CodeOutlineTool {
    type Args = CodeOutlineArgs;

    fn meta(&self) -> ToolMeta {
        catalog::CODE_OUTLINE.into()
    }

    fn run(&self, args: CodeOutlineArgs, ctx: &ToolContext) -> ToolResult {
        let start = ctx.resolve_workspace_path(&args.path)?;

        if start.is_file() {
            let source = read_text(&start)?;
            let (lang, symbols) = extract_symbols(&start, &source).map_err(ToolError::exec)?;
            let lines: Vec<&str> = source.lines().collect();
            let header = format!(
                "{} ({}, {} lines, {} definitions)",
                ctx.rel_to_root(&start),
                lang.as_str(),
                lines.len(),
                symbols.len()
            );
            if symbols.is_empty() {
                return Ok(ToolResponse::text(format!(
                    "{header}\nNo definitions found."
                )));
            }
            // Fold nested levels until the outline fits, instead of a blind head/tail cut.
            let deepest = symbols.iter().map(|s| s.depth).max().unwrap_or(0);
            let mut max_depth = deepest;
            let mut body = render_outline(&symbols, &lines, max_depth);
            while body.len() > AST_OUTPUT_BUDGET_CHARS && max_depth > 0 {
                max_depth -= 1;
                body = render_outline(&symbols, &lines, max_depth);
            }
            let note = if max_depth < deepest {
                "[nested definitions folded as (+N) to fit; use find_symbol for a member]\n"
            } else {
                ""
            };
            return Ok(ToolResponse::text(format!(
                "{header}\n{note}{}",
                body.trim_end()
            )));
        }

        let (files, capped) = ast_source_files(ctx, &start);
        let mut out = String::new();
        let mut shown = 0usize;
        for file in &files {
            if ctx.is_cancelled() || out.len() > AST_OUTPUT_BUDGET_CHARS {
                break;
            }
            let Ok(source) = read_text(file) else {
                continue;
            };
            let Ok((_, symbols)) = extract_symbols(file, &source) else {
                continue;
            };
            let lines: Vec<&str> = source.lines().collect();
            out.push_str(&format!(
                "{} ({} lines)\n",
                ctx.rel_to_root(file),
                lines.len()
            ));
            out.push_str(&render_outline(&symbols, &lines, 0));
            shown += 1;
        }
        if shown == 0 {
            return Ok(ToolResponse::text(format!(
                "No supported source files under '{}'.",
                args.path
            )));
        }
        if shown < files.len() {
            out.push_str(&format!(
                "[{} more file(s) not shown; pass a narrower path]\n",
                files.len() - shown
            ));
        }
        if capped {
            out.push_str(&format!(
                "[only the first {AST_MAX_DIR_FILES} files were scanned]\n"
            ));
        }
        Ok(ToolResponse::text(out.trim_end().to_owned()))
    }
}
