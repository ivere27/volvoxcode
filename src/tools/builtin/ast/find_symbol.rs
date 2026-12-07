use std::path::PathBuf;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};
use crate::tree_sitter_diff::{extract_symbols, split_name_path, symbol_matches, Symbol};

use super::super::fs::read_text;
use super::{
    ast_source_files, clip_outline_line, line_span, AST_MAX_DIR_FILES, AST_OUTPUT_BUDGET_CHARS,
};

const MAX_SYMBOL_MATCHES: usize = 20;
const MAX_SYMBOL_BODY_LINES: usize = 300;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindSymbolArgs {
    /// Symbol name or name path, e.g. 'execute', 'GrepSearchTool/execute' ('::' and '.' also accepted).
    pub name: String,
    /// File or directory to search (default: workspace root).
    pub path: Option<String>,
    /// Return the full numbered source of each match (default false).
    pub include_body: Option<bool>,
}

pub struct FindSymbolTool;

impl TypedTool for FindSymbolTool {
    type Args = FindSymbolArgs;

    fn meta(&self) -> ToolMeta {
        catalog::FIND_SYMBOL.into()
    }

    fn run(&self, args: FindSymbolArgs, ctx: &ToolContext) -> ToolResult {
        let query = split_name_path(&args.name);
        let Some(last) = query.last() else {
            return Err(ToolError::invalid("'name' must contain a symbol name"));
        };
        let include_body = args.include_body.unwrap_or(false);
        let start = ctx.resolve_workspace_path(args.path.as_deref().unwrap_or("."))?;
        let (files, capped) = ast_source_files(ctx, &start);
        let needle = last.to_lowercase();

        let mut parsed: Vec<(PathBuf, String, Vec<Symbol>)> = Vec::new();
        for file in files {
            if ctx.is_cancelled() {
                break;
            }
            let Ok(source) = read_text(&file) else {
                continue;
            };
            if !source.to_lowercase().contains(&needle) {
                continue;
            }
            if let Ok((_, symbols)) = extract_symbols(&file, &source) {
                parsed.push((file, source, symbols));
            }
        }

        let collect = |exact: bool| -> Vec<(usize, usize)> {
            let mut hits = Vec::new();
            for (fi, (_, _, symbols)) in parsed.iter().enumerate() {
                for (si, sym) in symbols.iter().enumerate() {
                    if symbol_matches(&sym.path, &query, exact) {
                        hits.push((fi, si));
                    }
                }
            }
            hits
        };
        let mut note = "";
        let mut hits = collect(true);
        if hits.is_empty() {
            hits = collect(false);
            note = "[no exact match; showing case-insensitive substring matches]\n";
        }
        if hits.is_empty() {
            let mut msg = format!("No definitions matching '{}'.", args.name);
            if capped {
                msg.push_str(&format!(
                    " [only the first {AST_MAX_DIR_FILES} files were scanned; pass a narrower path]"
                ));
            }
            return Ok(ToolResponse::text(msg));
        }

        let total = hits.len();
        let mut shown = 0usize;
        let mut budget_stopped = false;
        let mut out = format!("{note}Found {total} definition(s) of '{}':\n", args.name);
        for &(fi, si) in hits.iter().take(MAX_SYMBOL_MATCHES) {
            if shown > 0 && out.len() >= AST_OUTPUT_BUDGET_CHARS {
                budget_stopped = true;
                break;
            }
            let (file, source, symbols) = &parsed[fi];
            let sym = &symbols[si];
            let lines: Vec<&str> = source.lines().collect();
            let rel = ctx.rel_to_root(file);
            let span = line_span(sym.start_line, sym.end_line);
            let qualified = if sym.path.len() > 1 {
                format!("  {}", sym.qualified_name())
            } else {
                String::new()
            };
            let doc_note = sym
                .doc
                .as_deref()
                .map(|d| format!("  // {d}"))
                .unwrap_or_default();
            if include_body {
                out.push_str(&format!("{rel}:{span}{qualified}{doc_note}\n"));
                let end = sym
                    .end_line
                    .min(sym.start_line + MAX_SYMBOL_BODY_LINES - 1)
                    .min(lines.len());
                for ln in sym.start_line..=end {
                    out.push_str(&format!("{ln:>4} | {}\n", lines[ln - 1]));
                }
                if end < sym.end_line {
                    out.push_str(&format!(
                        "... [{} more line(s); call read_file with start_line={}]\n",
                        sym.end_line - end,
                        end + 1
                    ));
                }
            } else {
                let display = sym
                    .signature
                    .as_deref()
                    .map(clip_outline_line)
                    .unwrap_or_else(|| {
                        clip_outline_line(lines.get(sym.name_line - 1).copied().unwrap_or(""))
                    });
                out.push_str(&format!("{rel}:{span}{qualified}  {display}{doc_note}\n"));
            }
            shown += 1;
        }
        if budget_stopped || total > MAX_SYMBOL_MATCHES {
            out.push_str(&format!(
                "[{} more match(es) not shown; use a Parent/child name path or narrower path]\n",
                total - shown
            ));
        }
        Ok(ToolResponse::text(out.trim_end().to_owned()))
    }
}
