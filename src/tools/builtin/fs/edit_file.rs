use std::collections::BTreeSet;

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
        let (resolved_path, original) = jail.read_text(&args.path, MAX_TEXT_FILE_BYTES)?;

        let outcome = match apply_edit(&original, &args.old_text, &args.new_text, replace_all) {
            Ok(outcome) => outcome,
            Err(EditFailure::MultipleMatches { count, lines }) => {
                ctx.invalidate_read_cache(&resolved_path);
                return Err(ToolError::exec(format!(
                    "'old_text' matched {count} locations in '{}' (lines {}). Include more surrounding context lines or set \"replace_all\": true.",
                    args.path,
                    format_line_list(&lines)
                )));
            }
            Err(EditFailure::NotFound) => {
                ctx.invalidate_read_cache(&resolved_path);
                return Err(ToolError::exec(diagnose_not_found(
                    &original,
                    &args.old_text,
                    &args.path,
                )));
            }
        };

        let path = jail.write_text_atomic(
            &args.path,
            &outcome.updated,
            Some(&original),
            MAX_TEXT_FILE_BYTES,
        )?;
        ctx.record_change(&path);

        let note = match outcome.match_kind {
            MatchKind::Exact => "",
            MatchKind::EolNormalized => " [matched via line-ending normalization]",
            MatchKind::TrailingWhitespaceNormalized => {
                " [matched ignoring trailing whitespace]"
            }
            MatchKind::IndentationNormalized => " [matched ignoring indentation]",
        };

        // Report logical line counts of the requested edit blocks (matches prior contract even on fallback).
        Ok(ToolResponse::text(format!(
            "Edited '{}' ({} replacement(s), -{} / +{} lines).{note}",
            args.path,
            outcome.replacements,
            args.old_text.lines().count(),
            args.new_text.lines().count()
        )))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchKind {
    Exact,
    EolNormalized,
    TrailingWhitespaceNormalized,
    IndentationNormalized,
}

struct EditOutcome {
    updated: String,
    replacements: usize,
    match_kind: MatchKind,
}

enum EditFailure {
    NotFound,
    MultipleMatches { count: usize, lines: Vec<usize> },
}

#[derive(Debug, Clone, Copy)]
struct LineSpan<'a> {
    /// Byte offset where this line starts in `original`.
    start: usize,
    /// Byte offset where this line ends, excluding `\r\n` or `\n`.
    end_excl_nl: usize,
    /// Byte offset where this line ends, including `\r\n` or `\n`.
    end_incl_nl: usize,
    /// Line text without `\r\n` or `\n`.
    text: &'a str,
}

fn split_line_spans(text: &str) -> Vec<LineSpan<'_>> {
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end_excl_nl = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            let end_incl_nl = i + 1;
            spans.push(LineSpan {
                start,
                end_excl_nl,
                end_incl_nl,
                text: &text[start..end_excl_nl],
            });
            start = end_incl_nl;
        }
        i += 1;
    }
    if start < bytes.len() {
        let end_excl_nl = if bytes[bytes.len() - 1] == b'\r' {
            bytes.len() - 1
        } else {
            bytes.len()
        };
        spans.push(LineSpan {
            start,
            end_excl_nl,
            end_incl_nl: bytes.len(),
            text: &text[start..end_excl_nl],
        });
    }
    spans
}

fn split_logical_lines(text: &str) -> (Vec<&str>, bool) {
    let (body, had_trailing_nl) = if let Some(stripped) = text.strip_suffix("\r\n") {
        (stripped, true)
    } else if let Some(stripped) = text.strip_suffix('\n') {
        (stripped, true)
    } else {
        (text, false)
    };
    let lines = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    (lines, had_trailing_nl)
}

fn detect_eol(text: &str) -> &'static str {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count().saturating_sub(crlf);
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

fn convert_eol(text: &str, eol: &str) -> String {
    let lf = text.replace("\r\n", "\n");
    if eol == "\r\n" {
        lf.replace('\n', "\r\n")
    } else {
        lf
    }
}

fn byte_offset_to_line(text: &str, byte_offset: usize) -> usize {
    text[..byte_offset.min(text.len())]
        .bytes()
        .filter(|&b| b == b'\n')
        .count()
        + 1
}

fn match_lines_for_exact(original: &str, needle: &str) -> Vec<usize> {
    original
        .match_indices(needle)
        .map(|(idx, _)| byte_offset_to_line(original, idx))
        .collect()
}

fn format_line_list(lines: &[usize]) -> String {
    const MAX_SHOWN: usize = 8;
    if lines.len() <= MAX_SHOWN {
        lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        let head = lines[..MAX_SHOWN]
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        format!("{head}, ... (+{} more)", lines.len() - MAX_SHOWN)
    }
}

fn apply_edit(
    original: &str,
    old_text: &str,
    new_text: &str,
    replace_all: bool,
) -> Result<EditOutcome, EditFailure> {
    // Stage 1: Exact byte-for-byte substring match (fast path).
    let exact_lines = match_lines_for_exact(original, old_text);
    if !exact_lines.is_empty() {
        if exact_lines.len() > 1 && !replace_all {
            return Err(EditFailure::MultipleMatches {
                count: exact_lines.len(),
                lines: exact_lines,
            });
        }
        let updated = if replace_all {
            original.replace(old_text, new_text)
        } else {
            original.replacen(old_text, new_text, 1)
        };
        return Ok(EditOutcome {
            updated,
            replacements: if replace_all { exact_lines.len() } else { 1 },
            match_kind: MatchKind::Exact,
        });
    }

    // Stage 2: Line-ending (CRLF <-> LF) normalized exact match, preserving file's EOL style.
    let file_eol = detect_eol(original);
    let eol_old = convert_eol(old_text, file_eol);
    if eol_old != old_text {
        let eol_lines = match_lines_for_exact(original, &eol_old);
        if !eol_lines.is_empty() {
            if eol_lines.len() > 1 && !replace_all {
                return Err(EditFailure::MultipleMatches {
                    count: eol_lines.len(),
                    lines: eol_lines,
                });
            }
            let eol_new = convert_eol(new_text, file_eol);
            let updated = if replace_all {
                original.replace(&eol_old, &eol_new)
            } else {
                original.replacen(&eol_old, &eol_new, 1)
            };
            return Ok(EditOutcome {
                updated,
                replacements: if replace_all { eol_lines.len() } else { 1 },
                match_kind: MatchKind::EolNormalized,
            });
        }
    }

    let file_spans = split_line_spans(original);
    let (old_lines, old_had_trailing_nl) = split_logical_lines(old_text);
    if old_lines.is_empty() || old_lines.len() > file_spans.len() {
        return Err(EditFailure::NotFound);
    }

    // Stage 3: Line-by-line match ignoring trailing horizontal whitespace.
    let trailing_matches = find_line_window_matches(&file_spans, &old_lines, |a, b| {
        a.trim_end_matches([' ', '\t']) == b.trim_end_matches([' ', '\t'])
    });
    if !trailing_matches.is_empty() {
        if trailing_matches.len() > 1 && !replace_all {
            return Err(EditFailure::MultipleMatches {
                count: trailing_matches.len(),
                lines: trailing_matches.iter().map(|&idx| idx + 1).collect(),
            });
        }
        let replacement = convert_eol(new_text, file_eol);
        let updated = replace_line_windows(
            original,
            &file_spans,
            &trailing_matches,
            old_lines.len(),
            old_had_trailing_nl,
            &replacement,
        );
        return Ok(EditOutcome {
            updated,
            replacements: trailing_matches.len(),
            match_kind: MatchKind::TrailingWhitespaceNormalized,
        });
    }

    // Stage 4: Indentation-agnostic unique match (only when old_text has non-whitespace content,
    // matches a single unique location with a consistent indentation shift across all non-empty
    // lines, and automatically re-indents new_text by that exact delta).
    let has_non_empty = old_lines.iter().any(|l| !l.trim().is_empty());
    if !replace_all && has_non_empty {
        let trimmed_matches: Vec<(usize, IndentShift<'_>)> =
            find_line_window_matches(&file_spans, &old_lines, |a, b| a.trim() == b.trim())
                .into_iter()
                .filter_map(|start_idx| {
                    consistent_indent_shift(
                        &file_spans[start_idx..start_idx + old_lines.len()],
                        &old_lines,
                    )
                    .map(|shift| (start_idx, shift))
                })
                .collect();
        if trimmed_matches.len() > 1 {
            return Err(EditFailure::MultipleMatches {
                count: trimmed_matches.len(),
                lines: trimmed_matches.iter().map(|&(idx, _)| idx + 1).collect(),
            });
        }
        if let Some(&(start_idx, shift)) = trimmed_matches.first() {
            let reindented = reindent_replacement(shift, new_text, file_eol);
            let updated = replace_line_windows(
                original,
                &file_spans,
                &[start_idx],
                old_lines.len(),
                old_had_trailing_nl,
                &reindented,
            );
            return Ok(EditOutcome {
                updated,
                replacements: 1,
                match_kind: MatchKind::IndentationNormalized,
            });
        }
    }

    Err(EditFailure::NotFound)
}

fn find_line_window_matches<F>(
    file_spans: &[LineSpan<'_>],
    old_lines: &[&str],
    eq: F,
) -> Vec<usize>
where
    F: Fn(&str, &str) -> bool,
{
    let n = old_lines.len();
    let mut matches = Vec::new();
    let mut i = 0;
    while i + n <= file_spans.len() {
        let all_match = (0..n).all(|j| eq(file_spans[i + j].text, old_lines[j]));
        if all_match {
            matches.push(i);
            i += n; // non-overlapping
        } else {
            i += 1;
        }
    }
    matches
}

fn replace_line_windows(
    original: &str,
    file_spans: &[LineSpan<'_>],
    match_starts: &[usize],
    window_len: usize,
    old_had_trailing_nl: bool,
    replacement: &str,
) -> String {
    let mut out = String::with_capacity(original.len());
    let mut cursor = 0usize;
    for &start_idx in match_starts {
        let end_idx = start_idx + window_len - 1;
        let byte_start = file_spans[start_idx].start;
        let byte_end = if old_had_trailing_nl {
            file_spans[end_idx].end_incl_nl
        } else {
            file_spans[end_idx].end_excl_nl
        };
        out.push_str(&original[cursor..byte_start]);
        out.push_str(replacement);
        cursor = byte_end;
    }
    out.push_str(&original[cursor..]);
    out
}

fn leading_ws(s: &str) -> &str {
    let idx = s
        .bytes()
        .position(|b| b != b' ' && b != b'\t')
        .unwrap_or(s.len());
    &s[..idx]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndentShift<'a> {
    None,
    /// File is indented more than `old_text` by this prefix.
    Add(&'a str),
    /// File is indented less than `old_text` by this prefix.
    Remove(&'a str),
}

fn line_indent_shift<'a>(old_line: &'a str, file_line: &'a str) -> Option<IndentShift<'a>> {
    let old_ws = leading_ws(old_line);
    let file_ws = leading_ws(file_line);
    if old_ws == file_ws {
        Some(IndentShift::None)
    } else if let Some(extra) = file_ws.strip_prefix(old_ws) {
        Some(IndentShift::Add(extra))
    } else if let Some(extra) = old_ws.strip_prefix(file_ws) {
        Some(IndentShift::Remove(extra))
    } else {
        // Mixed tabs vs spaces with incompatible prefixes: refuse to guess.
        None
    }
}

/// Returns `Some(shift)` only when every non-empty line in `old_lines` has the exact same
/// indentation delta relative to `matched_spans`, protecting indentation-sensitive languages.
fn consistent_indent_shift<'a>(
    matched_spans: &[LineSpan<'a>],
    old_lines: &[&'a str],
) -> Option<IndentShift<'a>> {
    let mut expected: Option<IndentShift<'a>> = None;
    for (idx, &old_line) in old_lines.iter().enumerate() {
        if old_line.trim().is_empty() {
            continue;
        }
        let shift = line_indent_shift(old_line, matched_spans[idx].text)?;
        match expected {
            None => expected = Some(shift),
            Some(prev) if prev == shift => {}
            Some(_) => return None,
        }
    }
    expected
}

fn reindent_replacement(shift: IndentShift<'_>, new_text: &str, file_eol: &str) -> String {
    if shift == IndentShift::None {
        return convert_eol(new_text, file_eol);
    }

    let (new_lines, new_had_trailing_nl) = split_logical_lines(new_text);
    let mut shifted = Vec::with_capacity(new_lines.len());
    for line in new_lines {
        if line.trim().is_empty() {
            shifted.push(String::new());
            continue;
        }
        match shift {
            IndentShift::None => shifted.push(line.to_owned()),
            IndentShift::Add(prefix) => shifted.push(format!("{prefix}{line}")),
            IndentShift::Remove(prefix) => {
                if let Some(rest) = line.strip_prefix(prefix) {
                    shifted.push(rest.to_owned());
                } else {
                    shifted.push(line.trim_start_matches([' ', '\t']).to_owned());
                }
            }
        }
    }
    let mut joined = shifted.join(file_eol);
    if new_had_trailing_nl {
        joined.push_str(file_eol);
    }
    joined
}

fn unescape_common(s: &str) -> String {
    s.replace("\\\"", "\"")
        .replace("\\'", "'")
        .replace("\\\\", "\\")
}

fn line_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let ta = a.trim();
    let tb = b.trim();
    if ta.is_empty() && tb.is_empty() {
        return 1.0;
    }
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    if ta == tb {
        return 0.96;
    }
    if unescape_common(tb) == ta || unescape_common(ta) == tb {
        return 0.88;
    }
    // Character bigram Dice similarity for fast, dependency-free fuzzy matching.
    let chars_a: Vec<char> = ta.chars().collect();
    let chars_b: Vec<char> = tb.chars().collect();
    if chars_a.len() < 2 || chars_b.len() < 2 {
        return if chars_a == chars_b { 1.0 } else { 0.0 };
    }
    let mut bigrams_a: Vec<(char, char)> = chars_a.windows(2).map(|w| (w[0], w[1])).collect();
    let mut bigrams_b: Vec<(char, char)> = chars_b.windows(2).map(|w| (w[0], w[1])).collect();
    bigrams_a.sort_unstable();
    bigrams_b.sort_unstable();
    let (mut ia, mut ib, mut overlap) = (0usize, 0usize, 0usize);
    while ia < bigrams_a.len() && ib < bigrams_b.len() {
        match bigrams_a[ia].cmp(&bigrams_b[ib]) {
            std::cmp::Ordering::Equal => {
                overlap += 1;
                ia += 1;
                ib += 1;
            }
            std::cmp::Ordering::Less => ia += 1,
            std::cmp::Ordering::Greater => ib += 1,
        }
    }
    (2.0 * overlap as f64) / (bigrams_a.len() + bigrams_b.len()) as f64
}

fn truncate_diag_line(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let prefix: String = s.chars().take(max_chars).collect();
        format!("{prefix}...")
    }
}

fn diagnose_not_found(original: &str, old_text: &str, path: &str) -> String {
    let base = format!(
        "'old_text' not found in '{path}'. Read the file first to verify exact lines and indentation."
    );
    let file_spans = split_line_spans(original);
    let (old_lines, _) = split_logical_lines(old_text);
    if file_spans.is_empty() || old_lines.is_empty() {
        return base;
    }

    let win_len = old_lines.len().min(file_spans.len());
    let candidate_starts: Vec<usize> = if file_spans.len() <= 300 {
        (0..=file_spans.len() - win_len).collect()
    } else {
        // For larger files, collect candidate windows around anchor lines that appear in the file.
        let mut anchors: Vec<(usize, &str)> = old_lines
            .iter()
            .enumerate()
            .map(|(idx, l)| (idx, l.trim()))
            .filter(|(_, t)| t.len() >= 6)
            .collect();
        anchors.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
        anchors.truncate(6);

        let mut starts = BTreeSet::new();
        for (fi, span) in file_spans.iter().enumerate() {
            let ft = span.text.trim();
            for &(oi, anchor) in &anchors {
                let prefix_match = if anchor.chars().count() >= 12 {
                    let prefix: String = anchor.chars().take(12).collect();
                    ft.contains(&prefix)
                } else {
                    false
                };
                if ft == anchor || prefix_match {
                    let s = fi.saturating_sub(oi).min(file_spans.len() - win_len);
                    starts.insert(s);
                }
            }
        }
        starts.into_iter().collect()
    };

    let mut best_start = 0usize;
    let mut best_score = 0.0f64;
    for start in candidate_starts {
        let mut sum = 0.0f64;
        for j in 0..win_len {
            sum += line_similarity(old_lines[j], file_spans[start + j].text);
        }
        let avg = sum / win_len as f64;
        if avg > best_score {
            best_score = avg;
            best_start = start;
        }
    }

    if best_score < 0.45 {
        return base;
    }

    let start_line_1 = best_start + 1;
    let end_line_1 = best_start + win_len;
    let pct = (best_score * 100.0).round() as usize;
    let mut out = format!(
        "{base}\nClosest match at lines {start_line_1}..={end_line_1} ({pct}% similar):"
    );

    let mut shown = 0usize;
    let mut escape_hint = false;
    for j in 0..win_len {
        let expected = old_lines[j];
        let actual = file_spans[best_start + j].text;
        if expected != actual {
            if !escape_hint
                && actual.contains('\\')
                && (unescape_common(actual).trim() == expected.trim()
                    || (actual.contains("\\\"") && !expected.contains("\\\"")))
            {
                escape_hint = true;
            }
            if shown < 3 {
                let ln = best_start + j + 1;
                out.push_str(&format!(
                    "\n  line {ln}:\n    old_text: {}\n    actual:   {}",
                    truncate_diag_line(expected, 180),
                    truncate_diag_line(actual, 180)
                ));
                shown += 1;
            }
        }
    }
    if escape_hint {
        out.push_str(
            "\nHint: actual file contains literal backslashes/escaped quotes (e.g. \\\"); in JSON arguments, escape them as \\\\\\\".",
        );
    }
    out
}
