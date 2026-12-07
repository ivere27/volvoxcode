use std::fs;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::{
    catalog, ToolContext, ToolError, ToolMeta, ToolResponse, ToolResult, TypedTool,
};

use super::collect_workspace_files;

const MAX_GREP_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_GREP_FILES: usize = 2000;
const MAX_GREP_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GrepOutputMode {
    #[default]
    Content,
    FilesWithMatches,
    Count,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GrepSearchArgs {
    /// Regex (ripgrep/Rust syntax). Smart case: case-insensitive unless the pattern has an uppercase letter.
    pub pattern: String,
    /// File or directory to search (default: workspace root).
    pub path: Option<String>,
    /// Filename/path glob filter (e.g. '*.rs').
    pub glob: Option<String>,
    /// content (default): matching lines grouped by file; files_with_matches: paths only; count: per-file match counts.
    pub output_mode: Option<GrepOutputMode>,
    /// Treat pattern as literal text (rg -F).
    pub fixed_strings: Option<bool>,
    /// Context lines around each match (0-5, default 0).
    pub context: Option<u64>,
    /// Max matching lines (files for files_with_matches/count) to return (default 50, max 200).
    pub head_limit: Option<u64>,
}

/// ripgrep `--smart-case`: case-sensitive only when the pattern contains an uppercase
/// literal. Escapes (`\S`, `\W`) and Unicode class names (`\p{Lu}`, `\pL`) are ignored.
pub fn pattern_has_uppercase(pattern: &str, fixed: bool) -> bool {
    if fixed {
        return pattern.chars().any(char::is_uppercase);
    }
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some('p' | 'P') = chars.next() {
                if chars.peek() == Some(&'{') {
                    for c2 in chars.by_ref() {
                        if c2 == '}' {
                            break;
                        }
                    }
                } else {
                    chars.next();
                }
            }
        } else if c.is_uppercase() {
            return true;
        }
    }
    false
}

/// Compiles a ripgrep-compatible regex with smart-case and literal fallback on invalid regex
/// (matching `GrepSearchTool` semantics for TUI Inspector search-match highlighting).
pub fn compile_grep_regex(pattern: &str, fixed: bool) -> Option<regex::Regex> {
    if pattern.is_empty() {
        return None;
    }
    let case_sensitive = pattern_has_uppercase(pattern, fixed);
    let build = |src: &str| {
        regex::RegexBuilder::new(src)
            .case_insensitive(!case_sensitive)
            .multi_line(true)
            .crlf(true)
            .size_limit(2 << 20)
            .build()
    };
    if fixed {
        build(&regex::escape(pattern)).ok()
    } else {
        build(pattern)
            .ok()
            .or_else(|| build(&regex::escape(pattern)).ok())
    }
}

fn clip_grep_line(line: &str) -> String {
    if line.len() <= MAX_GREP_LINE_CHARS {
        return line.to_owned();
    }
    let total = line.chars().count();
    if total <= MAX_GREP_LINE_CHARS {
        return line.to_owned();
    }
    let head: String = line.chars().take(MAX_GREP_LINE_CHARS).collect();
    format!("{head}…[+{} chars]", total - MAX_GREP_LINE_CHARS)
}

/// Renders `matches` (sorted 0-based line indices) like `rg --heading -n`:
/// `N:text` for matches, `N-text` for context, `--` between non-adjacent groups.
fn render_grep_matches(lines: &[&str], matches: &[usize], context: usize, out: &mut String) {
    let last = lines.len().saturating_sub(1);
    let mut i = 0;
    while i < matches.len() {
        let start = matches[i].saturating_sub(context);
        let mut end = (matches[i] + context).min(last);
        let mut j = i + 1;
        while j < matches.len() && matches[j].saturating_sub(context) <= end + 1 {
            end = (matches[j] + context).min(last);
            j += 1;
        }
        if i > 0 && context > 0 {
            out.push_str("--\n");
        }
        let group = &matches[i..j];
        for (ln, line) in lines.iter().enumerate().take(end + 1).skip(start) {
            let sep = if group.binary_search(&ln).is_ok() {
                ':'
            } else {
                '-'
            };
            out.push_str(&format!("{}{sep}{}\n", ln + 1, clip_grep_line(line)));
        }
        i = j;
    }
}

pub struct GrepSearchTool;

impl TypedTool for GrepSearchTool {
    type Args = GrepSearchArgs;

    fn meta(&self) -> ToolMeta {
        catalog::GREP_SEARCH.into()
    }

    fn run(&self, args: GrepSearchArgs, ctx: &ToolContext) -> ToolResult {
        if args.pattern.is_empty() {
            return Err(ToolError::invalid("'pattern' must not be empty"));
        }
        let pattern = args.pattern.as_str();
        let fixed = args.fixed_strings.unwrap_or(false);
        let case_sensitive = pattern_has_uppercase(pattern, fixed);
        let mode = args.output_mode.unwrap_or_default();
        let context = args.context.unwrap_or(0).min(5) as usize;
        let head_limit = args.head_limit.unwrap_or(50).clamp(1, 200) as usize;
        let glob = args.glob.as_deref().unwrap_or("*");
        let start = ctx.resolve_workspace_path(args.path.as_deref().unwrap_or("."))?;

        // multi_line + crlf keep `^`/`$` line-anchored, so a whole-file `is_match` is a
        // sound prefilter for the per-line scan.
        let build = |src: &str| {
            regex::RegexBuilder::new(src)
                .case_insensitive(!case_sensitive)
                .multi_line(true)
                .crlf(true)
                .size_limit(8 << 20)
                .build()
        };
        let mut note = String::new();
        let re = match build(&if fixed {
            regex::escape(pattern)
        } else {
            pattern.to_owned()
        }) {
            Ok(re) => re,
            Err(e) if !fixed => {
                let msg = e.to_string();
                let reason = msg.lines().last().unwrap_or("parse error").trim();
                note = format!("[invalid regex ({reason}); searched as literal text]\n");
                build(&regex::escape(pattern)).map_err(|e| ToolError::exec(e.to_string()))?
            }
            Err(e) => return Err(ToolError::exec(e.to_string())),
        };

        let jail = ctx.jail()?;
        let mut files = Vec::new();
        if start.is_file() {
            files.push(start);
        } else {
            collect_workspace_files(
                &ctx.canon_root(),
                &start,
                glob,
                MAX_GREP_FILES,
                &ctx.cancel,
                Some(&jail),
                &mut files,
            );
        }
        let scan_capped = files.len() >= MAX_GREP_FILES;

        let mut out = String::new();
        let (mut emitted, mut total_matches, mut file_hits) = (0usize, 0usize, 0usize);
        let mut limited = false;
        for file_path in &files {
            if ctx.is_cancelled() {
                break;
            }
            if emitted >= head_limit {
                limited = true;
                break;
            }
            if fs::metadata(file_path)
                .map(|m| m.len() > MAX_GREP_FILE_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            let Ok(content) = fs::read_to_string(file_path) else {
                continue; // skip binary or unreadable files
            };
            if !re.is_match(&content) {
                continue;
            }
            let rel = ctx.rel_to_root(file_path);
            match mode {
                GrepOutputMode::FilesWithMatches => {
                    out.push_str(&rel);
                    out.push('\n');
                    emitted += 1;
                    file_hits += 1;
                }
                GrepOutputMode::Count => {
                    let n = content.lines().filter(|l| re.is_match(l)).count();
                    if n == 0 {
                        continue;
                    }
                    out.push_str(&format!("{rel}:{n}\n"));
                    emitted += 1;
                    file_hits += 1;
                    total_matches += n;
                }
                GrepOutputMode::Content => {
                    let lines: Vec<&str> = content.lines().collect();
                    let mut matched = Vec::new();
                    for (idx, line) in lines.iter().enumerate() {
                        if re.is_match(line) {
                            if emitted + matched.len() >= head_limit {
                                limited = true;
                                break;
                            }
                            matched.push(idx);
                        }
                    }
                    if matched.is_empty() {
                        continue;
                    }
                    emitted += matched.len();
                    total_matches += matched.len();
                    file_hits += 1;
                    out.push_str(&rel);
                    out.push('\n');
                    render_grep_matches(&lines, &matched, context, &mut out);
                }
            }
        }

        let mut footer = String::new();
        if limited {
            footer.push_str(&format!(
                "[stopped at head_limit={head_limit}; more results may exist - narrow pattern/path/glob]\n"
            ));
        }
        if scan_capped {
            footer.push_str(&format!(
                "[only the first {MAX_GREP_FILES} files were scanned - narrow path/glob]\n"
            ));
        }
        if file_hits == 0 {
            return Ok(ToolResponse::text(
                format!("{note}No matches for /{pattern}/.\n{footer}")
                    .trim_end()
                    .to_owned(),
            ));
        }
        let header = match mode {
            GrepOutputMode::FilesWithMatches => format!("Found {file_hits} file(s):"),
            _ => format!("Found {total_matches} match(es) in {file_hits} file(s):"),
        };
        Ok(ToolResponse::text(
            format!("{note}{header}\n{out}{footer}")
                .trim_end()
                .to_owned(),
        ))
    }
}
