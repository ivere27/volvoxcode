//! Tree-sitter AST navigation tools (`code_outline`, `find_symbol`, `find_references`).

pub mod code_outline;
pub mod find_references;
pub mod find_symbol;

pub use code_outline::{CodeOutlineArgs, CodeOutlineTool};
pub use find_references::{FindReferencesArgs, FindReferencesTool};
pub use find_symbol::{FindSymbolArgs, FindSymbolTool};

use std::fs;
use std::path::{Path, PathBuf};

use crate::tools::ToolContext;
use crate::tree_sitter_diff::{SupportedLanguage, Symbol, MAX_TREESITTER_FILE_BYTES};

use super::fs::collect_workspace_files;

pub(crate) const AST_OUTPUT_BUDGET_CHARS: usize = 10_000;
pub(crate) const AST_MAX_DIR_FILES: usize = 2000;
pub(crate) const MAX_OUTLINE_LINE_CHARS: usize = 160;

pub(crate) fn clip_outline_line(line: &str) -> String {
    let line = line.trim();
    if line.chars().count() <= MAX_OUTLINE_LINE_CHARS {
        return line.to_owned();
    }
    let head: String = line.chars().take(MAX_OUTLINE_LINE_CHARS).collect();
    format!("{head}…")
}

pub(crate) fn line_span(start: usize, end: usize) -> String {
    if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    }
}

/// Supported, size-bounded source files under `start` (or `start` itself).
pub(crate) fn ast_source_files(ctx: &ToolContext, start: &Path) -> (Vec<PathBuf>, bool) {
    let max_bytes = MAX_TREESITTER_FILE_BYTES as u64;
    let within_limit = |p: &Path| {
        fs::metadata(p)
            .map(|m| m.len() <= max_bytes)
            .unwrap_or(false)
    };
    let mut files = Vec::new();
    if start.is_file() {
        return (vec![start.to_path_buf()], false);
    }
    let jail = ctx.jail().ok();
    collect_workspace_files(
        &ctx.canon_root(),
        start,
        "*",
        AST_MAX_DIR_FILES,
        &ctx.cancel,
        jail.as_ref(),
        &mut files,
    );
    let capped = files.len() >= AST_MAX_DIR_FILES;
    files.retain(|p| SupportedLanguage::from_path(p).is_some() && within_limit(p));
    (files, capped)
}

/// Renders symbols as `start-end  <signature>  // <doc>`, indented by depth. Symbols deeper
/// than `max_depth` are hidden and counted on their visible ancestor as `(+N)`.
pub(crate) fn render_outline(symbols: &[Symbol], lines: &[&str], max_depth: usize) -> String {
    let mut out = String::new();
    for (i, sym) in symbols.iter().enumerate() {
        if sym.depth > max_depth {
            continue;
        }
        let hidden = if sym.depth == max_depth {
            symbols[i + 1..]
                .iter()
                .take_while(|s| s.depth > sym.depth)
                .count()
        } else {
            0
        };
        let display = sym
            .signature
            .as_deref()
            .map(clip_outline_line)
            .unwrap_or_else(|| {
                clip_outline_line(lines.get(sym.name_line - 1).copied().unwrap_or(""))
            });
        let hidden_note = if hidden > 0 {
            format!("  (+{hidden})")
        } else {
            String::new()
        };
        let doc_note = sym
            .doc
            .as_deref()
            .map(|d| format!("  // {d}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "{}{}  {}{}{}\n",
            "  ".repeat(sym.depth),
            line_span(sym.start_line, sym.end_line),
            display,
            hidden_note,
            doc_note,
        ));
    }
    out
}
