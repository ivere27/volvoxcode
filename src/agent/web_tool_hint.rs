//! Language-agnostic advisory hint when a Web chat model appears to confuse the local
//! `volvoxcode` JSON tool bridge with its built-in server-side tools.
//!
//! Design principles:
//! - **Worldwide / language-agnostic**: matches only universal ASCII protocol identifiers
//!   (such as `google:search` or registered `[TOOLS]` names), never CJK or English prose.
//! - **Advisory only (never forces an extra turn)**: the run always completes normally and
//!   surfaces a non-intrusive hint so the user decides whether to send a follow-up.

use std::collections::BTreeSet;

/// Upper bound on response length eligible for an advisory hint.
/// Longer replies are typically real explanations or analysis reports, not short refusals.
pub(crate) const MAX_HINT_RESPONSE_CHARS: usize = 1_800;

/// Maximum non-empty lines for a short unstructured reply.
const MAX_HINT_NON_EMPTY_LINES: usize = 12;

/// Universal ASCII identifiers of built-in Web chat tools that models cite verbatim
/// regardless of the user's language.
const BUILTIN_WEB_TOOL_IDS: &[&str] = &["google:search"];

/// Returns a concise user-facing advisory hint when a short, unstructured Web-provider reply
/// emitted no tool calls yet referenced either:
/// - a built-in Web chat tool identifier (`google:search`), or
/// - a registered local `[TOOLS]` identifier when no tools executed during the run.
pub(crate) fn detect_web_tool_hint(
    response: &str,
    tool_names: &BTreeSet<String>,
    any_tool_executed_in_run: bool,
) -> Option<String> {
    let trimmed = response.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_HINT_RESPONSE_CHARS {
        return None;
    }
    if looks_like_structured_report(trimmed) {
        return None;
    }

    let lower = trimmed.to_lowercase();
    let matched_builtin = BUILTIN_WEB_TOOL_IDS
        .iter()
        .copied()
        .filter_map(|id| find_token(&lower, id).map(|pos| (pos, id)))
        .min_by_key(|&(pos, id)| (pos, id))
        .map(|(_, id)| id);
    let matched_local = find_mentioned_tool(&lower, tool_names);

    let mentioned = match (matched_builtin, matched_local) {
        (Some(builtin), Some(local)) => format!("`{local}` / `{builtin}`"),
        (Some(builtin), None) => format!("`{builtin}`"),
        (None, Some(local)) if !any_tool_executed_in_run => format!("`{local}`"),
        _ => return None,
    };

    Some(format!(
        "The web model replied without calling local tools while referencing {mentioned}. \
         If it confused local [TOOLS] with built-in chat tools, send a quick follow-up such as: \
         \"Use [TOOLS] via a single ```json {{\"tool_calls\": [...]}} ``` block only for volvoxcode; do not use built-in chat search.\" \
         (or start a fresh chat)."
    ))
}

/// Intentionally suppresses replies containing fenced code blocks (` ``` `), Markdown headings,
/// tables, or more than `MAX_HINT_NON_EMPTY_LINES` lines so advisory hints stay conservative
/// and avoid false positives on normal code snippets and technical explanations.
fn looks_like_structured_report(text: &str) -> bool {
    if text.contains("```") {
        return true;
    }
    let mut non_empty_lines = 0usize;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        non_empty_lines += 1;
        if non_empty_lines > MAX_HINT_NON_EMPTY_LINES {
            return true;
        }
        if is_markdown_heading(line) || is_markdown_table_separator(line) {
            return true;
        }
    }
    false
}

fn is_markdown_heading(trimmed_line: &str) -> bool {
    let hashes = trimmed_line.bytes().take_while(|&b| b == b'#').count();
    (1..=6).contains(&hashes) && trimmed_line[hashes..].starts_with(' ')
}

fn is_markdown_table_separator(trimmed_line: &str) -> bool {
    trimmed_line.starts_with('|')
        && trimmed_line.contains("---")
        && trimmed_line
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
}

fn find_mentioned_tool<'a>(lower_text: &str, tool_names: &'a BTreeSet<String>) -> Option<&'a str> {
    tool_names
        .iter()
        .filter(|name| !name.is_empty())
        .filter_map(|name| {
            find_token(lower_text, &name.to_lowercase()).map(|pos| (pos, name.as_str()))
        })
        .min_by_key(|&(pos, name)| (pos, name))
        .map(|(_, name)| name)
}

/// Finds the first byte offset where `token` appears as a standalone identifier rather than
/// inside a larger symbol, file path (`src/read_file.rs`), member access (`obj.read_file`),
/// or namespace (`foo:google:search`).
fn find_token(haystack: &str, token: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(token) {
        let start = offset + rel;
        let end = start + token.len();
        let before_blocked = start > 0 && {
            let prev = bytes[start - 1];
            is_ident(prev) || matches!(prev, b'/' | b'\\' | b'.' | b':')
        };
        let after_blocked = end < bytes.len() && {
            let next = bytes[end];
            let next2 = bytes.get(end + 1).copied();
            is_ident(next)
                || next == b'\\'
                || (next == b'.' && next2.is_some_and(is_ident))
                || (next == b':' && next2.is_some_and(|b| is_ident(b) || b == b':'))
        };
        if !before_blocked && !after_blocked {
            return Some(start);
        }
        offset = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn default_tools() -> BTreeSet<String> {
        [
            "read_file",
            "edit_file",
            "run_shell",
            "web_fetch",
            "browser_fetch",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    #[test]
    fn hints_language_agnostically_on_builtin_or_unexecuted_local_tool_ids() {
        let tools = default_tools();
        // Works identically across arbitrary human languages using only ASCII protocol identifiers.
        let cases = [
            (
                "Only `google:search` is available; `web_fetch` cannot be called.",
                false,
                "`web_fetch` / `google:search`",
            ),
            (
                "No tengo acceso a `web_fetch`; solo existe `google:search` en este chat.",
                false,
                "`web_fetch` / `google:search`",
            ),
            (
                "このチャットには `google:search` しかありません。",
                false,
                "`google:search`",
            ),
            ("이 세션에는 `web_fetch`가 없습니다.", false, "`web_fetch`"),
            (
                "Je ne peux pas appeler `browser_fetch` ici.",
                false,
                "`browser_fetch`",
            ),
            // Even after earlier tool steps, citing `google:search` still produces a hint.
            (
                "I only have `google:search` and cannot fetch URLs directly.",
                true,
                "`google:search`",
            ),
            // Slash-paired prompt phrasing (`web_fetch/browser_fetch`) and trailing punctuation match.
            (
                "I cannot call web_fetch/browser_fetch here.",
                false,
                "`web_fetch`",
            ),
            ("web_fetch: unavailable.", false, "`web_fetch`"),
            // Exact built-in namespace token `google:search` matches even with surrounding prose.
            ("Use google:search instead.", true, "`google:search`"),
            // When multiple local tools are mentioned, report the first one appearing in the reply
            // (not merely the alphabetically earliest BTreeSet entry).
            (
                "I cannot call web_fetch or run_shell; only read_file is mentioned later.",
                false,
                "`web_fetch`",
            ),
        ];

        for (reply, had_tools, expected_ref) in cases {
            let hint = detect_web_tool_hint(reply, &tools, had_tools)
                .unwrap_or_else(|| panic!("expected hint for: {reply}"));
            assert!(
                hint.contains(expected_ref),
                "expected hint to mention {expected_ref}, got: {hint}"
            );
        }
    }

    #[test]
    fn stays_silent_on_normal_replies_post_tool_summaries_and_structured_reports() {
        let tools = default_tools();
        let silent_cases = [
            ("Hello! How can I help you today?", false),
            (
                "The function `parse_args` does not exist in `src/main.rs`.",
                false,
            ),
            ("`docker` is not installed here.", false),
            ("The helper `my_read_file_helper` is missing.", false),
            // Ordinary prose ("skill/tool"), file paths, member accesses, and extended namespaces stay silent.
            ("This is a great skill/tool for debugging.", false),
            ("This is a great skill/tool for debugging.", true),
            ("Check docs/skill/tool/README.md for details.", false),
            ("See src/web_fetch.rs and src/read_file for details.", false),
            (
                "Call module.web_fetch() or foo:google:search:v2 instead.",
                false,
            ),
            // Post-tool summary mentioning a local tool name does NOT trigger a hint.
            (
                "I checked `src/main.rs` with `read_file` and verified the fix.",
                true,
            ),
            // Structured Markdown report / table / code block never triggers a hint.
            (
                "## Review Summary\n\n`google:search` conflicts with `web_fetch`.",
                false,
            ),
            (
                "Summary:\n\n| Step | Impact |\n|---|---|\n| 1 | `google:search` vs `web_fetch` |",
                false,
            ),
            (
                "```rust\n// web_fetch is disabled in offline mode\n```\nDone.",
                false,
            ),
            (
                &format!(
                    "Detailed analysis of `web_fetch` and `google:search`: {}",
                    "explanation text. ".repeat(140)
                ),
                false,
            ),
        ];

        for (reply, had_tools) in silent_cases {
            assert!(
                detect_web_tool_hint(reply, &tools, had_tools).is_none(),
                "must stay silent for: {reply}"
            );
        }
    }
}
