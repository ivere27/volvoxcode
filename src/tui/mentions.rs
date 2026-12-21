//! Asynchronous workspace `@` mention search, fuzzy ranking, and popup state.
use super::{
    editor::Editor,
    preferences::{RecentMention, RecentMentionKind, MAX_PINNED_RECENT_MENTIONS},
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex,
    },
    thread::{self, JoinHandle},
    time::Instant,
};

pub(super) const VISIBLE_MATCH_ROWS: usize = 7;
pub(super) const POPUP_ROWS: usize = 1 + VISIBLE_MATCH_ROWS + 1 + 1;
pub(super) const MAX_STORED_MATCHES: usize = 100;
const MAX_WALK_ENTRIES: usize = 25_000;
const MAX_WALK_DEPTH: usize = 16;
const HOME_WALK_DEPTH: usize = 2;

use crate::input::IGNORED_DIRS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MentionKind {
    File,
    Dir,
    Git,
    Url,
}

impl MentionKind {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Dir => "Dir",
            Self::Git => "Git",
            Self::Url => "URL",
        }
    }
}

pub(super) fn url_mention_match(query: &str) -> Option<MentionMatch> {
    if !crate::input::is_http_url_mention(query) {
        return None;
    }
    let detail = match crate::input::validate_remote_url_mention(query) {
        Ok(_) => "fetch & attach on submit".to_owned(),
        Err(err) => format!("Invalid URL: {err}"),
    };
    Some(MentionMatch {
        display: query.to_owned(),
        kind: MentionKind::Url,
        detail,
        score: 500_000,
        recent: false,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MentionMatch {
    /// Path relative to workspace (or `~/...` or `git:diff`), with trailing `/` for dirs.
    pub display: String,
    pub kind: MentionKind,
    /// Absolute disk path or short description displayed on the right.
    pub detail: String,
    pub score: i64,
    /// True when pinned at the top of the popup from recently used `@` mentions.
    pub recent: bool,
}

impl MentionMatch {
    pub(super) fn format_insertion(&self, trailing_space: bool) -> String {
        match self.kind {
            MentionKind::Dir => format!("@[{}", self.display),
            MentionKind::File | MentionKind::Git | MentionKind::Url => {
                if trailing_space {
                    format!("@[{}] ", self.display)
                } else {
                    format!("@[{}]", self.display)
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct MentionQuery {
    /// Byte offset of `@` in `editor.text`.
    pub start: usize,
    /// Byte offset of cursor in `editor.text`.
    pub end: usize,
    /// Normalized query after `@` or `@[`.
    pub query: String,
    /// Whether the token started with `@[`.
    pub bracketed: bool,
}

#[derive(Clone, Debug)]
pub(super) struct MentionPopup {
    pub start: usize,
    pub end: usize,
    pub query: String,
    pub bracketed: bool,
    pub request_id: u64,
    pub loading: bool,
    pub matches: Vec<MentionMatch>,
    pub total: usize,
    pub selected: usize,
    pub scroll: usize,
    pub started_at: Instant,
}

impl MentionPopup {
    pub(super) fn new(parsed: &MentionQuery, request_id: u64, prev: Option<&Self>) -> Self {
        let keep_previous = prev.is_some();
        let git_prefix = parsed.query.strip_prefix("git:");
        let git_prefix_lower = git_prefix.map(str::to_ascii_lowercase);
        let previous_matches = prev
            .map(|p| {
                p.matches
                    .iter()
                    .filter_map(|m| {
                        if let (Some(raw_git), Some(low_git)) =
                            (git_prefix, git_prefix_lower.as_deref())
                        {
                            if m.kind != MentionKind::Git {
                                return None;
                            }
                            let has_plus = low_git.ends_with('+');
                            let query_core = low_git.strip_suffix('+').unwrap_or(low_git);
                            let raw_query_core = raw_git.strip_suffix('+').unwrap_or(raw_git);
                            if let Some((base_disp, ps)) = m.display.split_once(' ') {
                                let base_suffix =
                                    base_disp.strip_prefix("git:").unwrap_or(base_disp);
                                let base_core =
                                    base_suffix.strip_suffix('+').unwrap_or(base_suffix);
                                let (q_base, q_ps) = match low_git.split_once(' ') {
                                    Some((b, p)) => (b, Some(p.trim())),
                                    None => (low_git, None),
                                };
                                let q_base_has_plus = q_base.ends_with('+');
                                let q_base_core = q_base.strip_suffix('+').unwrap_or(q_base);
                                let base_matches = base_core == q_base_core;
                                let ps_matches = match q_ps {
                                    None => true,
                                    Some("") => true,
                                    Some(f) => fuzzy_score(f, ps).is_some(),
                                };
                                if base_matches && ps_matches {
                                    let mut updated = m.clone();
                                    updated.recent = false;
                                    updated.display = if q_base_has_plus {
                                        format!("git:{base_core}+ {ps}")
                                    } else {
                                        format!("git:{base_core} {ps}")
                                    };
                                    Some(updated)
                                } else {
                                    None
                                }
                            } else {
                                match m.display.as_str() {
                                    "git:diff" | "git:diff+" | "git:staged" | "git:staged+" => {
                                        let suffix = m.display.strip_prefix("git:").unwrap();
                                        let matches = if has_plus && query_core.is_empty() {
                                            suffix.ends_with('+')
                                        } else {
                                            suffix.starts_with(low_git)
                                        };
                                        if matches {
                                            let mut updated = m.clone();
                                            if !low_git.is_empty() {
                                                updated.recent = false;
                                            }
                                            Some(updated)
                                        } else {
                                            None
                                        }
                                    }
                                    "git:head" | "git:head+" => {
                                        let matches =
                                            query_core.is_empty() || "head".starts_with(query_core);
                                        if matches {
                                            let mut updated = m.clone();
                                            if !low_git.is_empty() {
                                                updated.recent = false;
                                            }
                                            if !(low_git.is_empty() && m.recent) {
                                                updated.display = if has_plus {
                                                    "git:head+".to_owned()
                                                } else {
                                                    "git:head".to_owned()
                                                };
                                            }
                                            Some(updated)
                                        } else {
                                            None
                                        }
                                    }
                                    _ => {
                                        let sha =
                                            m.display.strip_prefix("git:").unwrap_or(&m.display);
                                        let sha_core = sha.strip_suffix('+').unwrap_or(sha);
                                        let subject = commit_subject_from_detail(&m.detail);
                                        let matches = if query_core.is_empty() {
                                            true
                                        } else {
                                            sha_core.to_ascii_lowercase().starts_with(query_core)
                                                || (!subject.is_empty()
                                                    && fuzzy_score(raw_query_core, subject)
                                                        .is_some())
                                        };
                                        if matches {
                                            let mut updated = m.clone();
                                            if !low_git.is_empty() {
                                                updated.recent = false;
                                            }
                                            // Preserve pinned recent commit `+` suffix while loading `@git:`
                                            // without blocking `@git:+` -> `@git:` backspace on non-recent commits.
                                            if !(low_git.is_empty() && m.recent) {
                                                updated.display = if has_plus {
                                                    format!("git:{sha_core}+")
                                                } else {
                                                    format!("git:{sha_core}")
                                                };
                                            }
                                            Some(updated)
                                        } else {
                                            None
                                        }
                                    }
                                }
                            }
                        } else {
                            let is_builtin_git = matches!(
                                m.display.as_str(),
                                "git:diff" | "git:diff+" | "git:staged" | "git:staged+"
                            );
                            if m.kind == MentionKind::Url {
                                return None;
                            }
                            if m.kind == MentionKind::Git && !is_builtin_git {
                                if parsed.query.is_empty() && m.recent {
                                    return Some(m.clone());
                                }
                                return None;
                            }
                            if parsed.query.is_empty() {
                                Some(m.clone())
                            } else if fuzzy_score(&parsed.query, &m.display).is_some() {
                                let mut updated = m.clone();
                                updated.recent = false;
                                Some(updated)
                            } else {
                                None
                            }
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let total = if keep_previous {
            previous_matches.len()
        } else {
            0
        };
        Self {
            start: parsed.start,
            end: parsed.end,
            query: parsed.query.clone(),
            bracketed: parsed.bracketed,
            request_id,
            loading: true,
            matches: previous_matches,
            total,
            selected: 0,
            scroll: 0,
            started_at: prev.map_or_else(Instant::now, |p| p.started_at),
        }
    }

    pub(super) fn apply_results(
        &mut self,
        request_id: u64,
        query: &str,
        matches: Vec<MentionMatch>,
        total: usize,
    ) -> bool {
        if request_id != self.request_id || query != self.query {
            return false;
        }
        self.loading = false;
        self.matches = matches;
        self.total = total;
        self.selected = self.selected.min(self.matches.len().saturating_sub(1));
        self.clamp_scroll();
        true
    }

    pub(super) fn move_selection(&mut self, up: bool) {
        if self.matches.is_empty() {
            return;
        }
        if up {
            self.selected = self.selected.saturating_sub(1);
        } else {
            self.selected = (self.selected + 1).min(self.matches.len().saturating_sub(1));
        }
        self.clamp_scroll();
    }

    pub(super) fn clamp_scroll(&mut self) {
        if self.matches.len() <= VISIBLE_MATCH_ROWS {
            self.scroll = 0;
            return;
        }
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + VISIBLE_MATCH_ROWS {
            self.scroll = self.selected + 1 - VISIBLE_MATCH_ROWS;
        }
        let max_scroll = self.matches.len().saturating_sub(VISIBLE_MATCH_ROWS);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub(super) fn visible_slice(&self) -> &[MentionMatch] {
        let start = self.scroll.min(self.matches.len());
        let end = (start + VISIBLE_MATCH_ROWS).min(self.matches.len());
        &self.matches[start..end]
    }

    pub(super) fn hidden_above(&self) -> usize {
        self.scroll
    }

    pub(super) fn hidden_below(&self) -> usize {
        let shown_end = (self.scroll + self.visible_slice().len()).min(self.total);
        self.total.saturating_sub(shown_end)
    }

    pub(super) fn has_overflow_row(&self) -> bool {
        self.hidden_above() > 0 || self.hidden_below() > 0
    }

    pub(super) fn visible_window(&self, total_rows: usize) -> (&[MentionMatch], usize) {
        if total_rows <= 1 || self.matches.is_empty() {
            return (&[], 0);
        }
        let has_hint = total_rows >= 3;
        let avail = total_rows - 1 - usize::from(has_hint);
        let visible_all = self.visible_slice();
        let has_overflow = self.has_overflow_row() && avail >= 2;
        let item_slots = if has_overflow {
            avail.saturating_sub(1)
        } else {
            avail
        }
        .min(VISIBLE_MATCH_ROWS);
        let local_offset = if visible_all.len() <= item_slots {
            0
        } else {
            let rel_sel = self.selected.saturating_sub(self.scroll);
            rel_sel.saturating_sub(item_slots.saturating_sub(1))
        };
        let end = visible_all.len().min(local_offset + item_slots);
        (&visible_all[local_offset..end], local_offset)
    }

    /// Fixed terminal rows reserved for this popup (divider + 5 item slots + overflow slot + hint)
    /// so the composer prompt row above never shifts as match counts change.
    pub(super) fn desired_rows(&self) -> usize {
        POPUP_ROWS
    }
}

pub(super) fn parse_at_cursor(editor: &Editor) -> Option<MentionQuery> {
    if editor.is_folded_paste_at_cursor() {
        return None;
    }
    let prefix = &editor.text[..editor.cursor];
    // Slash commands at index 0 use inline command completion instead of the mention panel.
    if prefix.starts_with('/') && !prefix.contains(char::is_whitespace) {
        return None;
    }
    let line_start = prefix.rfind('\n').map_or(0, |idx| idx + 1);
    let line_prefix = &prefix[line_start..];

    for (rel_i, ch) in line_prefix.char_indices().rev() {
        if ch != '@' {
            continue;
        }
        let before = line_prefix[..rel_i].chars().next_back();
        let after = &line_prefix[rel_i + 1..];
        if let Some(inner) = after.strip_prefix('[') {
            if !crate::input::is_bracketed_mention_boundary(before) {
                continue;
            }
            if inner.contains(['\n', '\r']) {
                return None;
            }
            // Check whether this `@[` was already closed before the cursor.
            let mut depth = 0usize;
            let mut closed = false;
            for c in inner.chars() {
                match c {
                    '[' => depth += 1,
                    ']' => {
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                        depth -= 1;
                    }
                    _ => {}
                }
            }
            if closed {
                return None;
            }
            return Some(MentionQuery {
                start: line_start + rel_i,
                end: editor.cursor,
                query: inner.to_owned(),
                bracketed: true,
            });
        }
        let at_pos = line_start + rel_i;
        if !editor.is_literal_at(at_pos) && crate::input::is_mention_boundary(before) {
            if after.starts_with('@') || after.contains(char::is_whitespace) {
                return None;
            }
            return Some(MentionQuery {
                start: at_pos,
                end: editor.cursor,
                query: after.to_owned(),
                bracketed: false,
            });
        }
    }
    None
}

pub(super) fn fuzzy_score(query: &str, candidate: &str) -> Option<i64> {
    if query.is_empty() {
        let depth = candidate.matches('/').count() as i64;
        return Some(1_000 - depth * 12 - candidate.chars().count() as i64);
    }
    let q_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q_lower.is_empty() {
        return Some(0);
    }
    let c_orig: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = c_orig.iter().flat_map(|ch| ch.to_lowercase()).collect();
    if c_lower.len() < q_lower.len() {
        return None;
    }
    let basename_start = candidate
        .trim_end_matches('/')
        .rfind('/')
        .map_or(0, |byte_idx| candidate[..=byte_idx].chars().count());

    let mut qi = 0usize;
    let mut score: i64 = 0;
    let mut prev_match: Option<usize> = None;
    let mut all_in_basename = true;

    for (ci, &ch) in c_lower.iter().enumerate() {
        if qi < q_lower.len() && ch == q_lower[qi] {
            if ci < basename_start {
                all_in_basename = false;
            }
            score += 10;
            if ci >= basename_start {
                score += 8;
            }
            let is_boundary = ci == 0
                || matches!(c_orig[ci - 1], '/' | '\\' | '_' | '-' | '.' | ' ' | ':')
                || (c_orig[ci - 1].is_lowercase() && c_orig[ci].is_uppercase());
            if is_boundary {
                score += 14;
            }
            if let Some(prev) = prev_match {
                if ci == prev + 1 {
                    score += 18;
                } else {
                    score -= ((ci - prev - 1) as i64).min(8);
                }
            }
            prev_match = Some(ci);
            qi += 1;
        }
    }

    if qi != q_lower.len() {
        return None;
    }

    let q_str: String = q_lower.iter().collect();
    let c_str: String = c_lower.iter().collect();
    let base_str: String = c_lower[basename_start..].iter().collect();

    if c_str == q_str {
        score += 140;
    } else if base_str.trim_end_matches('/') == q_str {
        score += 110;
    } else if base_str.starts_with(&q_str) {
        score += 80;
    } else if base_str.contains(&q_str) {
        score += 45;
    } else if c_str.starts_with(&q_str) {
        score += 55;
    } else if c_str.contains(&q_str) {
        score += 25;
    }

    if all_in_basename {
        score += 15;
    }

    let depth = candidate.trim_end_matches('/').matches('/').count() as i64;
    score -= depth * 3 + (c_orig.len() as i64);
    Some(score)
}

#[derive(Clone, Debug)]
struct GitCommitInfo {
    sha: String,
    timestamp: i64,
    refs: String,
    subject: String,
}

fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn format_relative_time(age_secs: i64) -> String {
    let age = age_secs.max(0);
    if age < 3_600 {
        format!("{}m", (age / 60).max(0))
    } else if age < 86_400 {
        format!("{}h", age / 3_600)
    } else if age < 14 * 86_400 {
        format!("{}d", age / 86_400)
    } else {
        format!("{}w", age / (7 * 86_400))
    }
}

fn normalize_git_refs(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    trimmed.replace("HEAD -> ", "HEAD, ")
}

fn format_commit_detail(info: &GitCommitInfo, now_secs: i64) -> String {
    let rel = format_relative_time(now_secs.saturating_sub(info.timestamp));
    let refs = normalize_git_refs(&info.refs);
    match (!refs.is_empty(), !info.subject.is_empty()) {
        (true, true) => format!("{rel}  ({refs})  {}", info.subject),
        (true, false) => format!("{rel}  ({refs})"),
        (false, true) => format!("{rel}  {}", info.subject),
        (false, false) => rel,
    }
}

fn format_head_detail(info: &GitCommitInfo, now_secs: i64) -> String {
    let rel = format_relative_time(now_secs.saturating_sub(info.timestamp));
    if info.subject.is_empty() {
        format!("{}  {rel}", info.sha)
    } else {
        format!("{}  {rel}  {}", info.sha, info.subject)
    }
}

/// Extract the commit subject portion from a formatted commit detail string so
/// optimistic popup filtering matches only against commit subjects (never time or ref labels).
fn commit_subject_from_detail(detail: &str) -> &str {
    let mut rest = detail;
    if let Some((first, after)) = rest.split_once("  ") {
        let is_rel = first
            .strip_suffix(['m', 'h', 'd', 'w'])
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        if is_rel {
            rest = after;
        }
    }
    if rest.starts_with('(') {
        if let Some((_, after)) = rest.split_once(")  ") {
            return after;
        }
        if rest.ends_with(')') {
            return "";
        }
    }
    // If detail was `"{rel}"` only (empty subject, no refs)
    let is_only_rel = rest
        .strip_suffix(['m', 'h', 'd', 'w'])
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if is_only_rel {
        return "";
    }
    rest
}

fn parse_git_commit_line(line: &str) -> Option<GitCommitInfo> {
    let mut parts = line.splitn(4, '\t');
    let sha = parts.next()?.trim();
    if sha.is_empty() {
        return None;
    }
    let timestamp = parts
        .next()
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0);
    let refs: String = parts
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let subject: String = parts
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    Some(GitCommitInfo {
        sha: sha.to_owned(),
        timestamp,
        refs,
        subject,
    })
}

fn recent_git_commits(workspace: &Path, limit: usize) -> Vec<GitCommitInfo> {
    let limit_arg = limit.to_string();
    let Ok(output) = std::process::Command::new("git")
        .current_dir(workspace)
        .args(["log", "-n", &limit_arg, "--format=%h%x09%ct%x09%D%x09%s"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse_git_commit_line)
        .collect()
}

fn is_hex_commit_sha(rev: &str) -> bool {
    rev.len() >= 4 && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn git_rev_parse_commit(workspace: &Path, rev: &str) -> Option<String> {
    if rev.is_empty() || rev.starts_with('-') || rev.chars().any(char::is_control) {
        return None;
    }
    let normalized = crate::input::normalize_git_rev(rev);
    let verified = std::process::Command::new("git")
        .current_dir(workspace)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{normalized}^{{commit}}"),
        ])
        .output()
        .ok()?;
    if !verified.status.success() {
        return None;
    }
    let full_sha = String::from_utf8_lossy(&verified.stdout).trim().to_owned();
    if full_sha.is_empty() || !full_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(full_sha)
}

fn git_is_ancestor_of_head(workspace: &Path, sha: &str) -> bool {
    std::process::Command::new("git")
        .current_dir(workspace)
        .args(["merge-base", "--is-ancestor", sha, "HEAD"])
        .status()
        .is_ok_and(|s| s.success())
}

fn resolve_git_ref_entry(workspace: &Path, rev: &str) -> Option<GitCommitInfo> {
    let full_sha = git_rev_parse_commit(workspace, rev)?;
    let logged = std::process::Command::new("git")
        .current_dir(workspace)
        .args([
            "log",
            "-n",
            "1",
            "--format=%h%x09%ct%x09%D%x09%s",
            &full_sha,
        ])
        .output()
        .ok()?;
    if !logged.status.success() {
        return None;
    }
    String::from_utf8_lossy(&logged.stdout)
        .lines()
        .find_map(parse_git_commit_line)
}

fn resolve_git_commit_entry(workspace: &Path, rev: &str) -> Option<GitCommitInfo> {
    if !is_hex_commit_sha(rev) {
        return None;
    }
    resolve_git_ref_entry(workspace, rev)
}

fn split_git_spec_plus<'a>(workspace: &Path, spec: &'a str) -> (&'a str, bool) {
    if let Some(rev) = spec.strip_suffix('+') {
        if !rev.is_empty() && git_rev_parse_commit(workspace, rev).is_some() {
            return (rev, true);
        }
    }
    (spec, false)
}

fn resolve_git_mention_spec_entry(workspace: &Path, spec: &str) -> Option<GitCommitInfo> {
    let (rev, _) = split_git_spec_plus(workspace, spec);
    resolve_git_ref_entry(workspace, rev)
}

const GIT_GLOB_PREVIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);
const GIT_GLOB_PREVIEW_MAX_STDOUT: usize = 256 * 1024;
const MAX_GIT_GLOB_PREVIEW_FILES: usize = 50;

struct GitGlobPreview {
    files: Vec<String>,
    total_matched: usize,
    truncated: bool,
    timed_out: bool,
}

fn git_glob_preview_files(
    workspace: &Path,
    base: &str,
    raw_pathspec: &str,
) -> Option<GitGlobPreview> {
    let ps = crate::input::validate_git_pathspec(raw_pathspec).ok()?;
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(workspace);
    if let Some(flag) = crate::input::git_pathspec_mode_flag(Some(&ps)) {
        cmd.arg(flag);
    }
    cmd.args(["-c", "core.quotePath=false"]);
    let base_lower = base.to_ascii_lowercase();
    match base_lower.as_str() {
        "diff" | "diff+" => {
            cmd.args(["diff", "--name-only", "--relative", "--", &ps]);
        }
        "staged" | "staged+" => {
            cmd.args(["diff", "--cached", "--name-only", "--relative", "--", &ps]);
        }
        _ => {
            let rev = base.strip_suffix('+').unwrap_or(base);
            if rev.is_empty() || rev.starts_with('-') || rev.chars().any(char::is_control) {
                return None;
            }
            let normalized = crate::input::normalize_git_rev(rev);
            cmd.args([
                "show",
                "--name-only",
                "--relative",
                "--format=",
                "-m",
                "--first-parent",
                normalized.as_ref(),
                "--",
                &ps,
            ]);
        }
    }
    let output = crate::tree_sitter_diff::run_cmd_with_timeout(
        cmd,
        GIT_GLOB_PREVIEW_TIMEOUT,
        Some(GIT_GLOB_PREVIEW_MAX_STDOUT),
    )
    .ok()?;
    if output.timed_out {
        return Some(GitGlobPreview {
            files: Vec::new(),
            total_matched: 0,
            truncated: true,
            timed_out: true,
        });
    }
    if !output.status.is_some_and(|s| s.success()) {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut files = Vec::new();
    let mut total_matched = 0usize;
    let mut lines = stdout.lines().peekable();
    while let Some(line) = lines.next() {
        // When stdout hit the byte cap, drop the potentially partial final line.
        if output.truncated && lines.peek().is_none() {
            break;
        }
        let path = line.trim();
        if path.is_empty() {
            continue;
        }
        total_matched += 1;
        if files.len() < MAX_GIT_GLOB_PREVIEW_FILES {
            files.push(path.to_owned());
        }
    }
    Some(GitGlobPreview {
        files,
        total_matched,
        truncated: output.truncated,
        timed_out: false,
    })
}

fn git_diff_changed_dirs(workspace: &Path, staged: bool) -> (usize, Vec<(String, usize)>) {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(workspace)
        .args(["diff", "--name-only", "--relative"]);
    if staged {
        cmd.arg("--cached");
    }
    let Ok(output) = cmd.output() else {
        return (0, Vec::new());
    };
    if !output.status.success() {
        return (0, Vec::new());
    }
    let mut total_files = 0usize;
    let mut dir_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let path = line.trim();
        if path.is_empty() {
            continue;
        }
        total_files += 1;
        if let Some((dir, _)) = path.rsplit_once('/') {
            if !dir.is_empty() {
                *dir_counts.entry(format!("{dir}/")).or_insert(0) += 1;
            }
        }
    }
    let mut dirs: Vec<(String, usize)> = dir_counts.into_iter().collect();
    dirs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    dirs.truncate(8);
    (total_files, dirs)
}

pub(super) fn builtin_git_mention_detail(display: &str) -> Option<&'static str> {
    let base = display.split_whitespace().next().unwrap_or(display);
    match base {
        "git:diff" => Some("Unstaged git diff"),
        "git:diff+" => Some("Unstaged git diff with tree-sitter AST context"),
        "git:staged" => Some("Staged git diff"),
        "git:staged+" => Some("Staged git diff with tree-sitter AST context"),
        _ => None,
    }
}

pub(super) fn recent_mention_from_resolved(
    workspace: &Path,
    display: &str,
) -> Option<RecentMention> {
    if display.is_empty() {
        return None;
    }
    if display.starts_with("thoughts:") || crate::input::is_http_url_mention(display) {
        return None;
    }
    if let Some(spec) = display.strip_prefix("git:") {
        let mut stored_display = display.to_owned();
        let detail = if let Some(desc) = builtin_git_mention_detail(display) {
            desc.to_owned()
        } else {
            let (target_spec, opt_ps) = match spec.split_once(char::is_whitespace) {
                Some((head, tail)) => (head, Some(tail.trim())),
                None => (spec, None),
            };
            let (rev, has_plus) = split_git_spec_plus(workspace, target_spec);
            if is_hex_commit_sha(rev) {
                if let (Some(target_sha), Some(head_sha)) = (
                    git_rev_parse_commit(workspace, rev),
                    git_rev_parse_commit(workspace, "HEAD"),
                ) {
                    if target_sha == head_sha {
                        let base = if has_plus { "git:head+" } else { "git:head" };
                        stored_display = match opt_ps.filter(|p| !p.is_empty()) {
                            Some(ps) => format!("{base} {ps}"),
                            None => base.to_owned(),
                        };
                    }
                }
            }
            resolve_git_ref_entry(workspace, rev)
                .map(|info| info.subject)
                .unwrap_or_default()
        };
        return Some(RecentMention {
            display: stored_display,
            kind: RecentMentionKind::Git,
            detail,
        });
    }
    let abs = crate::input::expand_home_path(display).unwrap_or_else(|| workspace.join(display));
    Some(RecentMention {
        display: display.to_owned(),
        kind: RecentMentionKind::File,
        detail: abs.display().to_string(),
    })
}

fn resolve_valid_recent_matches(
    workspace: &Path,
    recent: &[RecentMention],
    git_only: bool,
    limit: usize,
) -> Vec<MentionMatch> {
    let mut out = Vec::with_capacity(limit);
    for item in recent {
        if out.len() >= limit {
            break;
        }
        if item.display.is_empty() {
            continue;
        }
        match item.kind {
            RecentMentionKind::File => {
                if git_only {
                    continue;
                }
                let abs = crate::input::expand_home_path(&item.display)
                    .unwrap_or_else(|| workspace.join(&item.display));
                if !abs.is_file() {
                    continue;
                }
                let detail = if item.detail.is_empty() {
                    abs.display().to_string()
                } else {
                    item.detail.clone()
                };
                out.push(MentionMatch {
                    display: item.display.clone(),
                    kind: MentionKind::File,
                    detail,
                    score: 500_000 - out.len() as i64,
                    recent: true,
                });
            }
            RecentMentionKind::Git => {
                let detail = if let Some(desc) = builtin_git_mention_detail(&item.display) {
                    desc.to_owned()
                } else {
                    let Some(spec) = item.display.strip_prefix("git:") else {
                        continue;
                    };
                    if spec.is_empty() {
                        continue;
                    }
                    let target_spec = spec.split_whitespace().next().unwrap_or(spec);
                    let (rev, _) = split_git_spec_plus(workspace, target_spec);
                    if is_hex_commit_sha(rev) {
                        let Some(full_sha) = git_rev_parse_commit(workspace, rev) else {
                            continue;
                        };
                        if !git_is_ancestor_of_head(workspace, &full_sha) {
                            continue;
                        }
                    }
                    let Some(info) = resolve_git_mention_spec_entry(workspace, target_spec) else {
                        continue;
                    };
                    if info.subject.is_empty() {
                        item.detail.clone()
                    } else {
                        info.subject
                    }
                };
                out.push(MentionMatch {
                    display: item.display.clone(),
                    kind: MentionKind::Git,
                    detail,
                    score: 500_000 - out.len() as i64,
                    recent: true,
                });
            }
        }
    }
    out
}

fn prepend_pinned_recents(
    results: &mut Vec<MentionMatch>,
    total: &mut usize,
    pinned: Vec<MentionMatch>,
) {
    if pinned.is_empty() {
        return;
    }
    let before = results.len();
    results.retain(|m| !pinned.iter().any(|p| p.display == m.display));
    let removed = before - results.len();
    let added_new = pinned.len().saturating_sub(removed);
    *total += added_new;
    let mut merged = Vec::with_capacity(pinned.len() + results.len());
    merged.extend(pinned);
    merged.append(results);
    merged.truncate(MAX_STORED_MATCHES);
    *results = merged;
}

#[cfg(test)]
pub(super) fn search_mentions(
    workspace: &Path,
    query: &str,
    cancel_counter: Option<&AtomicU64>,
    request_id: u64,
) -> Option<(Vec<MentionMatch>, usize)> {
    search_mentions_with_recent(workspace, query, &[], cancel_counter, request_id)
}

pub(super) fn search_mentions_with_recent(
    workspace: &Path,
    query: &str,
    recent: &[RecentMention],
    cancel_counter: Option<&AtomicU64>,
    request_id: u64,
) -> Option<(Vec<MentionMatch>, usize)> {
    let is_cancelled =
        || cancel_counter.is_some_and(|counter| counter.load(Ordering::Relaxed) != request_id);
    if is_cancelled() {
        return None;
    }

    if let Some(url_match) = url_mention_match(query) {
        return Some((vec![url_match], 1));
    }

    let include_hidden = query.starts_with('.') || query.contains("/.");
    let mut results: Vec<MentionMatch> = Vec::new();

    if let Some(git_prefix) = query.strip_prefix("git:") {
        // Git glob preview: `@[git:staged+ *.md`, `@[git:diff **/*.md`, `@[git:head+ docs/*.md`, etc.
        if let Some((raw_base, raw_rest)) = git_prefix.split_once(' ') {
            let ps = raw_rest.trim();
            if !raw_base.is_empty() && !ps.is_empty() && crate::input::is_glob_pattern(ps) {
                if let Some(preview) = git_glob_preview_files(workspace, raw_base, ps) {
                    if is_cancelled() {
                        return None;
                    }
                    let detail = if preview.timed_out {
                        "timed out".to_owned()
                    } else if preview.truncated {
                        format!("{}+ files · partial", preview.total_matched)
                    } else if preview.total_matched == 1 {
                        "1 file".to_owned()
                    } else {
                        format!("{} files", preview.total_matched)
                    };
                    let mut matches = Vec::with_capacity(1 + preview.files.len());
                    matches.push(MentionMatch {
                        display: format!("git:{raw_base} {ps}"),
                        kind: MentionKind::Git,
                        detail,
                        score: 300_000,
                        recent: false,
                    });
                    for (idx, file_path) in preview.files.into_iter().enumerate() {
                        matches.push(MentionMatch {
                            display: format!("git:{raw_base} {file_path}"),
                            kind: MentionKind::Git,
                            detail: "matched".to_owned(),
                            score: 299_000 - idx as i64,
                            recent: false,
                        });
                    }
                    let total = 1 + preview.total_matched;
                    return Some((matches, total));
                }
            }
        }

        let (prefix_core, has_plus) = if let Some(p) = git_prefix.strip_suffix('+') {
            (p, true)
        } else {
            (git_prefix, false)
        };
        let git_prefix_lower = git_prefix.to_ascii_lowercase();
        let prefix_core_lower = prefix_core.to_ascii_lowercase();
        for (idx, (name, suffix, desc)) in [
            ("git:diff", "diff", "Unstaged git diff"),
            (
                "git:diff+",
                "diff+",
                "Unstaged git diff with tree-sitter AST context",
            ),
            ("git:staged", "staged", "Staged git diff"),
            (
                "git:staged+",
                "staged+",
                "Staged git diff with tree-sitter AST context",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            if suffix.starts_with(&git_prefix_lower)
                || (has_plus && prefix_core.is_empty() && suffix.ends_with('+'))
            {
                results.push(MentionMatch {
                    display: name.to_owned(),
                    kind: MentionKind::Git,
                    detail: desc.to_owned(),
                    score: 200_000 - idx as i64,
                    recent: false,
                });
            }
        }

        let (exact_diff_base, dir_filter) = match git_prefix_lower.split_once(' ') {
            Some((base, rest)) if matches!(base, "diff" | "diff+" | "staged" | "staged+") => {
                (Some(base), Some(rest.trim()))
            }
            None if matches!(
                git_prefix_lower.as_str(),
                "diff" | "diff+" | "staged" | "staged+"
            ) =>
            {
                (Some(git_prefix_lower.as_str()), None)
            }
            _ => (None, None),
        };
        if let Some(base) = exact_diff_base {
            let staged = base.starts_with("staged");
            let (total_files, dirs) = git_diff_changed_dirs(workspace, staged);
            if total_files > 0 {
                if dir_filter.is_none() {
                    if let Some(exact) = results
                        .iter_mut()
                        .find(|m| m.display.eq_ignore_ascii_case(&format!("git:{base}")))
                    {
                        let label = if total_files == 1 { "file" } else { "files" };
                        exact.detail = format!("{} ({total_files} {label})", exact.detail);
                    }
                }
                for (idx, (dir, count)) in dirs.into_iter().enumerate() {
                    if let Some(filter) = dir_filter {
                        if !filter.is_empty() && fuzzy_score(filter, &dir).is_none() {
                            continue;
                        }
                    }
                    let label = if count == 1 { "file" } else { "files" };
                    results.push(MentionMatch {
                        display: format!("git:{base} {dir}"),
                        kind: MentionKind::Git,
                        detail: format!("{count} {label}"),
                        score: 199_900 - idx as i64,
                        recent: false,
                    });
                }
            }
        }

        let commits = recent_git_commits(workspace, 20);
        if is_cancelled() {
            return None;
        }
        let now_secs = unix_now_secs();
        if let Some(head_info) = commits.first() {
            if prefix_core_lower.is_empty() || "head".starts_with(&prefix_core_lower) {
                results.push(MentionMatch {
                    display: if has_plus {
                        "git:head+".to_owned()
                    } else {
                        "git:head".to_owned()
                    },
                    kind: MentionKind::Git,
                    detail: format_head_detail(head_info, now_secs),
                    score: 199_000,
                    recent: false,
                });
            }
        }
        let is_hex = !prefix_core_lower.is_empty()
            && prefix_core_lower.chars().all(|c| c.is_ascii_hexdigit());
        let mut matched_recent_sha = false;
        for (idx, info) in commits.into_iter().enumerate() {
            let score = if prefix_core_lower.is_empty()
                || (is_hex
                    && info
                        .sha
                        .to_ascii_lowercase()
                        .starts_with(&prefix_core_lower))
            {
                matched_recent_sha = true;
                Some(100_000 - idx as i64)
            } else if !prefix_core.is_empty() && !info.subject.is_empty() {
                fuzzy_score(prefix_core, &info.subject)
                    .map(|subj_score| 1_200 + subj_score.clamp(-400, 500) - idx as i64)
            } else {
                None
            };
            if let Some(score) = score {
                let display = if has_plus {
                    format!("git:{}+", info.sha)
                } else {
                    format!("git:{}", info.sha)
                };
                results.push(MentionMatch {
                    display,
                    kind: MentionKind::Git,
                    detail: format_commit_detail(&info, now_secs),
                    score,
                    recent: false,
                });
            }
        }

        if is_hex && !matched_recent_sha {
            if let Some(old_info) = resolve_git_commit_entry(workspace, prefix_core) {
                let display = if has_plus {
                    format!("git:{}+", old_info.sha)
                } else {
                    format!("git:{}", old_info.sha)
                };
                if !results.iter().any(|m| m.display == display) {
                    results.push(MentionMatch {
                        display,
                        kind: MentionKind::Git,
                        detail: format_commit_detail(&old_info, now_secs),
                        score: 100_000,
                        recent: false,
                    });
                }
            }
        }

        results.sort_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| a.display.len().cmp(&b.display.len()))
                .then_with(|| a.display.cmp(&b.display))
        });
        let mut total = results.len();
        if git_prefix.is_empty() && !recent.is_empty() {
            let pinned =
                resolve_valid_recent_matches(workspace, recent, true, MAX_PINNED_RECENT_MENTIONS);
            prepend_pinned_recents(&mut results, &mut total, pinned);
        }
        results.truncate(MAX_STORED_MATCHES);
        return Some((results, total));
    }

    // Glob preview: when the user types `*` or `?` in a non-virtual mention query.
    if !query.starts_with("thoughts:") && crate::input::is_glob_pattern(query) {
        let cancel_pair = cancel_counter.map(|c| (c, request_id));
        let preview = crate::input::preview_glob(workspace, query, cancel_pair)?;
        let count = preview.total_matched;
        let detail = if count > crate::input::MAX_FILES {
            if preview.truncated {
                format!("{count}+ files · over limit")
            } else {
                format!("{count} files · over limit")
            }
        } else if preview.truncated {
            format!("{count}+ files · partial")
        } else if count == 1 {
            "1 file".to_owned()
        } else {
            format!("{count} files")
        };
        let mut matches = Vec::with_capacity(1 + preview.files.len());
        matches.push(MentionMatch {
            display: query.to_owned(),
            kind: MentionKind::File,
            detail,
            score: 300_000,
            recent: false,
        });
        for (idx, rel_path) in preview.files.into_iter().enumerate() {
            matches.push(MentionMatch {
                display: rel_path,
                kind: MentionKind::File,
                detail: "matched".to_owned(),
                score: 299_000 - idx as i64,
                recent: false,
            });
        }
        let total = 1 + count;
        return Some((matches, total));
    }

    if !query.starts_with("~/") {
        for (name, desc) in [
            ("git:diff", "Unstaged git diff"),
            (
                "git:diff+",
                "Unstaged git diff with tree-sitter AST context",
            ),
            ("git:staged", "Staged git diff"),
            (
                "git:staged+",
                "Staged git diff with tree-sitter AST context",
            ),
            ("thoughts:last", "Most recent stored CoT reasoning"),
        ] {
            if let Some(score) = fuzzy_score(query, name) {
                results.push(MentionMatch {
                    display: name.to_owned(),
                    kind: MentionKind::Git,
                    detail: desc.to_owned(),
                    score: score - if query.is_empty() { 40 } else { 0 },
                    recent: false,
                });
            }
        }
    }

    let (walk_root, prefix, max_depth, is_home_mode) = if let Some(tail) = query.strip_prefix("~/")
    {
        let home = crate::input::home_dir()?;
        let (dir_tail, _) = tail.rsplit_once('/').unwrap_or(("", tail));
        let root = if dir_tail.is_empty() {
            home
        } else {
            home.join(dir_tail)
        };
        let pfx = if dir_tail.is_empty() {
            "~/".to_owned()
        } else {
            format!("~/{dir_tail}/")
        };
        (root, pfx, HOME_WALK_DEPTH, true)
    } else if let Some((dir_part, _)) = query.rsplit_once('/') {
        let candidate_dir = workspace.join(dir_part);
        if !dir_part.is_empty() && candidate_dir.is_dir() {
            (candidate_dir, format!("{dir_part}/"), MAX_WALK_DEPTH, false)
        } else {
            (
                workspace.to_path_buf(),
                String::new(),
                MAX_WALK_DEPTH,
                false,
            )
        }
    } else {
        (
            workspace.to_path_buf(),
            String::new(),
            MAX_WALK_DEPTH,
            false,
        )
    };

    // When drilling into a workspace directory (`@[proto/`), expose a single `<dir>/*` glob entry at the top.
    if !is_home_mode && query.ends_with('/') && !prefix.is_empty() {
        let glob_pattern = format!("{prefix}*");
        let cancel_pair = cancel_counter.map(|c| (c, request_id));
        let count = crate::input::preview_glob_count(workspace, &glob_pattern, cancel_pair)?;
        if count > 0 {
            let detail = if count > crate::input::MAX_FILES {
                format!("{count} files · over limit")
            } else if count == 1 {
                "1 file".to_owned()
            } else {
                format!("{count} files")
            };
            results.push(MentionMatch {
                display: glob_pattern,
                kind: MentionKind::File,
                detail,
                score: 300_000,
                recent: false,
            });
        }
    }

    let mut queue: VecDeque<(PathBuf, String, usize)> = VecDeque::new();
    queue.push_back((walk_root, prefix, 0));
    let mut visited = 0usize;

    while let Some((dir, rel_prefix, depth)) = queue.pop_front() {
        if is_cancelled() {
            return None;
        }
        if visited >= MAX_WALK_ENTRIES || depth >= max_depth {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in read_dir {
            visited += 1;
            if visited.is_multiple_of(128) && is_cancelled() {
                return None;
            }
            if visited > MAX_WALK_ENTRIES {
                break;
            }
            let Ok(entry) = entry_res else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(['\n', '\r']) {
                continue;
            }
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let is_dir = file_type.is_dir();
            if is_dir
                && !is_home_mode
                && rel_prefix.is_empty()
                && IGNORED_DIRS.contains(&name.as_str())
            {
                // Allow explicit subdirectory traversal if user typed e.g. `target/`, skip otherwise.
                if !query.starts_with(&name) {
                    continue;
                }
            } else if is_dir && IGNORED_DIRS.contains(&name.as_str()) {
                continue;
            }

            let display = if is_dir {
                format!("{rel_prefix}{name}/")
            } else {
                format!("{rel_prefix}{name}")
            };

            if let Some(score) = fuzzy_score(query, &display) {
                let abs_path = entry.path();
                results.push(MentionMatch {
                    display: display.clone(),
                    kind: if is_dir {
                        MentionKind::Dir
                    } else {
                        MentionKind::File
                    },
                    detail: abs_path.display().to_string(),
                    score: if is_dir && !query.ends_with('/') {
                        score - 4
                    } else {
                        score
                    },
                    recent: false,
                });
            }

            if is_dir && depth + 1 < max_depth {
                queue.push_back((entry.path(), format!("{rel_prefix}{name}/"), depth + 1));
            }
        }
    }

    if is_cancelled() {
        return None;
    }

    results.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| a.display.len().cmp(&b.display.len()))
            .then_with(|| a.display.cmp(&b.display))
    });
    let mut total = results.len();
    if query.is_empty() && !recent.is_empty() {
        let pinned =
            resolve_valid_recent_matches(workspace, recent, false, MAX_PINNED_RECENT_MENTIONS);
        prepend_pinned_recents(&mut results, &mut total, pinned);
    }
    results.truncate(MAX_STORED_MATCHES);
    Some((results, total))
}

#[derive(Clone, Debug)]
struct SearchJob {
    id: u64,
    workspace: PathBuf,
    query: String,
    recent: Vec<RecentMention>,
}

/// Coalesced background `@` mention searcher so stale queries abort immediately
/// and never stall UI rendering or RPC calls.
pub(super) struct MentionSearchHandle {
    pending: Arc<(Mutex<Option<SearchJob>>, Condvar)>,
    latest_id: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MentionSearchHandle {
    pub(super) fn spawn(updates: tokio::sync::mpsc::Sender<super::worker::Update>) -> Self {
        let pending = Arc::new((Mutex::new(None::<SearchJob>), Condvar::new()));
        let latest_id = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        let pending_worker = Arc::clone(&pending);
        let latest_worker = Arc::clone(&latest_id);
        let shutdown_worker = Arc::clone(&shutdown);

        let thread = thread::spawn(move || loop {
            let job = {
                let (lock, cv) = &*pending_worker;
                let mut guard = match lock.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                while guard.is_none() && !shutdown_worker.load(Ordering::Relaxed) {
                    guard = match cv.wait(guard) {
                        Ok(g) => g,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                }
                if shutdown_worker.load(Ordering::Relaxed) {
                    break;
                }
                guard.take()
            };
            let Some(job) = job else {
                continue;
            };
            if latest_worker.load(Ordering::Relaxed) != job.id {
                continue;
            }
            if let Some((matches, total)) = search_mentions_with_recent(
                &job.workspace,
                &job.query,
                &job.recent,
                Some(&latest_worker),
                job.id,
            ) {
                if latest_worker.load(Ordering::Relaxed) == job.id {
                    let _ = updates.try_send(super::worker::Update::MentionMatches {
                        id: job.id,
                        query: job.query,
                        matches,
                        total,
                    });
                }
            }
        });

        Self {
            pending,
            latest_id,
            shutdown,
            thread: Some(thread),
        }
    }

    pub(super) fn schedule(
        &self,
        id: u64,
        workspace: PathBuf,
        query: String,
        recent: Vec<RecentMention>,
    ) {
        self.latest_id.store(id, Ordering::Relaxed);
        let (lock, cv) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(SearchJob {
                id,
                workspace,
                query,
                recent,
            });
            cv.notify_one();
        }
    }
}

impl Drop for MentionSearchHandle {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.latest_id.store(u64::MAX, Ordering::Relaxed);
        let (lock, cv) = &*self.pending;
        if let Ok(mut guard) = lock.lock() {
            *guard = None;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    struct TempWorkspace {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl std::ops::Deref for TempWorkspace {
        type Target = PathBuf;

        fn deref(&self) -> &Self::Target {
            &self.path
        }
    }

    impl AsRef<Path> for TempWorkspace {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    impl AsRef<std::ffi::OsStr> for TempWorkspace {
        fn as_ref(&self) -> &std::ffi::OsStr {
            self.path.as_os_str()
        }
    }

    fn temp_workspace(tag: &str) -> TempWorkspace {
        let dir = tempfile::Builder::new()
            .prefix(&format!("volvoxcode-mentions-{tag}-"))
            .tempdir()
            .unwrap();
        let path = dir.path().to_path_buf();
        TempWorkspace { _dir: dir, path }
    }

    #[test]
    fn parse_at_cursor_recognizes_mentions_and_ignores_emails_and_commands() {
        let mut editor = Editor::default();
        editor.set("@dd".into());
        assert_eq!(
            parse_at_cursor(&editor),
            Some(MentionQuery {
                start: 0,
                end: 3,
                query: "dd".into(),
                bracketed: false,
            })
        );

        editor.set("read @src/main".into());
        assert_eq!(
            parse_at_cursor(&editor),
            Some(MentionQuery {
                start: 5,
                end: 14,
                query: "src/main".into(),
                bracketed: false,
            })
        );

        editor.set("email a@b.com".into());
        assert_eq!(parse_at_cursor(&editor), None);

        editor.set("/status @file".into());
        assert!(parse_at_cursor(&editor).is_some());
        editor.set("/help".into());
        assert_eq!(parse_at_cursor(&editor), None);

        editor.set("check @[a b".into());
        assert_eq!(
            parse_at_cursor(&editor),
            Some(MentionQuery {
                start: 6,
                end: 11,
                query: "a b".into(),
                bracketed: true,
            })
        );

        // Deleting closing `]` immediately re-opens the popup for `@[src/input.rs`.
        editor.set("@[src/input.rs]".into());
        assert_eq!(parse_at_cursor(&editor), None);
        editor.backspace();
        assert_eq!(
            parse_at_cursor(&editor),
            Some(MentionQuery {
                start: 0,
                end: 14,
                query: "src/input.rs".into(),
                bracketed: true,
            })
        );

        // Editing `@[...]` inside an unfolded paste is allowed, while bare `@` inside paste is ignored.
        editor.set(String::new());
        editor.paste("Review @[old.txt] and @bare");
        editor.cursor = "Review @[old.txt".len();
        assert_eq!(
            parse_at_cursor(&editor),
            Some(MentionQuery {
                start: 7,
                end: 16,
                query: "old.txt".into(),
                bracketed: true,
            })
        );
        editor.cursor = editor.text.len();
        assert_eq!(parse_at_cursor(&editor), None);

        editor.set("check @file done".into());
        assert_eq!(parse_at_cursor(&editor), None);
    }

    #[test]
    fn fuzzy_search_ranks_short_and_boundary_matches_and_skips_ignored_dirs() {
        let root = temp_workspace("fuzzy");
        fs::write(root.join("README.md"), "# root").unwrap();
        fs::create_dir_all(root.join("providers")).unwrap();
        fs::write(root.join("providers/README.md"), "# providers").unwrap();
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::write(root.join("docs/building.md"), "# docs").unwrap();
        fs::create_dir_all(root.join("target/debug")).unwrap();
        fs::write(root.join("target/debug/dd_ignored.md"), "ignored").unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git/HEAD"), "ref").unwrap();

        let (matches, total) = search_mentions(&root, "dd", None, 1).unwrap();
        assert!(total >= 3);
        assert_eq!(matches[0].display, "README.md");
        assert!(matches.iter().any(|m| m.display == "providers/README.md"));
        assert!(matches.iter().any(|m| m.display == "docs/building.md"));
        assert!(!matches.iter().any(|m| m.display.contains("target/debug")));
        assert!(!matches.iter().any(|m| m.display.contains(".git")));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_abort_returns_none_when_generation_advances() {
        let root = temp_workspace("cancel");
        fs::write(root.join("alpha.txt"), "a").unwrap();
        let latest = AtomicU64::new(2);
        assert!(search_mentions(&root, "alpha", Some(&latest), 1).is_none());
        assert!(search_mentions(&root, "alpha", Some(&latest), 2).is_some());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn async_mention_handle_delivers_latest_results() {
        let root = temp_workspace("async");
        fs::write(root.join("alpha_file.rs"), "").unwrap();
        fs::write(root.join("beta_file.rs"), "").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let handle = MentionSearchHandle::spawn(tx);
        handle.schedule(1, root.clone(), "beta".into(), Vec::new());

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let update = rt
            .block_on(async { tokio::time::timeout(Duration::from_secs(2), rx.recv()).await })
            .expect("timed out waiting for async mention matches")
            .expect("expected async mention matches");
        match update {
            super::super::worker::Update::MentionMatches {
                id,
                query,
                matches,
                total,
            } => {
                assert_eq!(id, 1);
                assert_eq!(query, "beta");
                assert_eq!(total, 1);
                assert_eq!(matches[0].display, "beta_file.rs");
            }
            _ => panic!("unexpected update variant"),
        }
        drop(handle);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_mentions_lists_recent_git_commits_in_chronological_order() {
        let root = temp_workspace("git-commits");
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);

        fs::write(root.join("a.txt"), "1\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "-m", "first commit subject"]);
        let sha1 = run_out(&["rev-parse", "--short", "HEAD"]);

        fs::write(root.join("a.txt"), "2\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "-m", "second commit subject"]);
        let sha2 = run_out(&["rev-parse", "--short", "HEAD"]);

        let (matches, _) = search_mentions(&root, "git:", None, 1).unwrap();
        let displays: Vec<_> = matches.iter().map(|m| m.display.as_str()).collect();
        assert_eq!(
            displays,
            vec![
                "git:diff",
                "git:diff+",
                "git:staged",
                "git:staged+",
                "git:head",
                &format!("git:{sha2}"),
                &format!("git:{sha1}"),
            ]
        );
        // First screen (VISIBLE_MATCH_ROWS = 7) exposes commits alongside builtin diff + git:head.
        const { assert!(VISIBLE_MATCH_ROWS >= 7) };
        assert_eq!(matches[4].kind, MentionKind::Git);
        assert!(matches[4].detail.contains(&sha2));
        assert!(matches[4].detail.contains("second commit subject"));
        assert_eq!(matches[5].kind, MentionKind::Git);
        assert!(matches[5].detail.contains("(HEAD, "));
        assert!(matches[5].detail.contains("second commit subject"));
        assert!(matches[6].detail.contains("first commit subject"));

        // `@git:h` prioritizes `git:head` at the top.
        let (h_matches, _) = search_mentions(&root, "git:h", None, 1).unwrap();
        assert_eq!(h_matches[0].display, "git:head");
        // Fuzzy search matches commit subject only, never ref labels like `HEAD`.
        let (head_matches, _) = search_mentions(&root, "git:HEAD", None, 1).unwrap();
        assert_eq!(head_matches.len(), 1);
        assert_eq!(head_matches[0].display, "git:head");

        // Prefix filtering on commit hash preserves matches.
        let prefix = format!("git:{}", &sha1[..3]);
        let (filtered, _) = search_mentions(&root, &prefix, None, 1).unwrap();
        assert!(filtered.iter().any(|m| m.display == format!("git:{sha1}")));

        // Filtering with trailing + preserves commit matches with + in display.
        let plus_prefix = format!("git:{}+", &sha1[..3]);
        let (plus_filtered, _) = search_mentions(&root, &plus_prefix, None, 1).unwrap();
        assert!(plus_filtered
            .iter()
            .any(|m| m.display == format!("git:{sha1}+")));

        // Hex digits like a/e/f must not falsely float git:diff or git:staged above commits;
        // 'd' matches git:diff by prefix only (not git:staged).
        for hex_ch in ["a", "e", "f"] {
            let (hex_matches, _) =
                search_mentions(&root, &format!("git:{hex_ch}"), None, 1).unwrap();
            assert!(
                !hex_matches.iter().any(|m| matches!(
                    m.display.as_str(),
                    "git:diff" | "git:diff+" | "git:staged" | "git:staged+"
                )),
                "git:{hex_ch} should not include git:diff or git:staged, got {:?}",
                hex_matches.iter().map(|m| &m.display).collect::<Vec<_>>()
            );
        }
        let (d_matches, _) = search_mentions(&root, "git:d", None, 1).unwrap();
        assert!(d_matches.iter().any(|m| m.display == "git:diff"));
        assert!(d_matches.iter().any(|m| m.display == "git:diff+"));
        assert!(!d_matches.iter().any(|m| m.display == "git:staged"));

        // Subject search finds commits by commit message, while SHA prefix matches rank higher.
        let (subj_matches, _) = search_mentions(&root, "git:second", None, 1).unwrap();
        assert_eq!(subj_matches.len(), 1);
        assert_eq!(subj_matches[0].display, format!("git:{sha2}"));

        // Optimistic popup cache filtering drops git:staged immediately on @git:e and keeps subject matches.
        let popup_base = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 5,
                query: "git:".into(),
                bracketed: false,
            },
            1,
            None,
        );
        let mut popup_base = popup_base;
        popup_base.apply_results(1, "git:", matches, 6);
        let popup_e = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 6,
                query: "git:e".into(),
                bracketed: false,
            },
            2,
            Some(&popup_base),
        );
        assert!(!popup_e.matches.iter().any(|m| matches!(
            m.display.as_str(),
            "git:diff" | "git:diff+" | "git:staged" | "git:staged+"
        )));
        assert!(popup_e
            .matches
            .iter()
            .any(|m| m.display == format!("git:{sha2}")));

        // @git:+ includes git:diff+ and git:staged+ at the top, along with recent commits with +
        let (plus_matches, _) = search_mentions(&root, "git:+", None, 1).unwrap();
        assert!(plus_matches.iter().any(|m| m.display == "git:diff+"));
        assert!(plus_matches.iter().any(|m| m.display == "git:staged+"));
        assert!(!plus_matches.iter().any(|m| m.display == "git:diff"));
        assert!(!plus_matches.iter().any(|m| m.display == "git:staged"));
        assert!(plus_matches
            .iter()
            .any(|m| m.display == format!("git:{sha1}+")));
        assert!(plus_matches
            .iter()
            .any(|m| m.display == format!("git:{sha2}+")));

        // Optimistic popup cache filtering synchronizes + suffix on commit display when user appends +
        let popup_plus = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 10,
                query: "git:first+".into(),
                bracketed: false,
            },
            3,
            Some(&popup_base),
        );
        assert!(popup_plus
            .matches
            .iter()
            .any(|m| m.display == format!("git:{sha1}+")));
        assert!(!popup_plus
            .matches
            .iter()
            .any(|m| m.display == format!("git:{sha1}")));

        // Unmatched slash names don't error or leak filesystem matches.
        let (slash_matches, _) = search_mentions(&root, "git:feat/login", None, 1).unwrap();
        assert!(slash_matches.is_empty());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_mentions_skips_empty_commit_messages_and_resolves_commits_older_than_window() {
        let root = temp_workspace("git-old-empty");
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);

        // Oldest commit (will fall outside the 20-commit recent window).
        fs::write(root.join("a.txt"), "0\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "-m", "very old ancestor"]);
        let old_short = run_out(&["rev-parse", "--short", "HEAD"]);

        for i in 1..=20 {
            fs::write(root.join("a.txt"), format!("{i}\n")).unwrap();
            run_out(&["add", "a.txt"]);
            run_out(&["commit", "-m", &format!("commit {i}")]);
        }

        // Empty-message commit sits at HEAD inside the recent 20 window.
        fs::write(root.join("a.txt"), "empty\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "--allow-empty-message", "-m", ""]);
        let empty_short = run_out(&["rev-parse", "--short", "HEAD"]);

        let (base_matches, _) = search_mentions(&root, "git:", None, 1).unwrap();
        let empty_entry = base_matches
            .iter()
            .find(|m| m.display == format!("git:{empty_short}"))
            .expect("empty commit present in @git: base list");
        assert_eq!(commit_subject_from_detail(&empty_entry.detail), "");
        assert!(!base_matches
            .iter()
            .any(|m| m.display == format!("git:{old_short}")));

        // Empty-message commit must not match "commit" in either search_mentions or MentionPopup::new.
        let (subj_matches, _) = search_mentions(&root, "git:commit", None, 1).unwrap();
        assert!(!subj_matches
            .iter()
            .any(|m| m.display == format!("git:{empty_short}")));

        let mut popup = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 5,
                query: "git:".into(),
                bracketed: false,
            },
            1,
            None,
        );
        popup.apply_results(1, "git:", base_matches, 22);
        let filtered_popup = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 11,
                query: "git:commit".into(),
                bracketed: false,
            },
            2,
            Some(&popup),
        );
        if !empty_short.to_ascii_lowercase().starts_with("commit") {
            assert!(!filtered_popup
                .matches
                .iter()
                .any(|m| m.display == format!("git:{empty_short}")));
        }

        // Unambiguous >=4-hex prefix of a commit >20 commits ago still resolves via git rev-parse.
        let (old_matches, _) =
            search_mentions(&root, &format!("git:{old_short}"), None, 1).unwrap();
        assert_eq!(old_matches.len(), 1);
        assert_eq!(old_matches[0].display, format!("git:{old_short}"));
        assert!(old_matches[0].detail.contains("very old ancestor"));

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_mentions_pins_top_two_recent_items_deduped_and_skips_stale() {
        let root = temp_workspace("recent-pins");
        fs::write(root.join("alpha.rs"), "fn a() {}\n").unwrap();
        fs::write(root.join("beta.rs"), "fn b() {}\n").unwrap();
        fs::write(root.join("gamma.rs"), "fn g() {}\n").unwrap();
        fs::write(root.join("zeta.rs"), "fn z() {}\n").unwrap();

        let recents = vec![
            // Stale deleted file must be skipped automatically
            RecentMention {
                display: "deleted.rs".into(),
                kind: RecentMentionKind::File,
                detail: root.join("deleted.rs").display().to_string(),
            },
            // Valid #1 recent -> pinned at index 0
            RecentMention {
                display: "zeta.rs".into(),
                kind: RecentMentionKind::File,
                detail: root.join("zeta.rs").display().to_string(),
            },
            // Valid #2 recent -> pinned at index 1
            RecentMention {
                display: "git:diff+".into(),
                kind: RecentMentionKind::Git,
                detail: "Unstaged git diff with tree-sitter AST context".into(),
            },
            // Valid #3 recent -> beyond top-2 pin limit, stays in normal order
            RecentMention {
                display: "gamma.rs".into(),
                kind: RecentMentionKind::File,
                detail: root.join("gamma.rs").display().to_string(),
            },
        ];

        let (matches, total) = search_mentions_with_recent(&root, "", &recents, None, 1).unwrap();
        assert_eq!(matches[0].display, "zeta.rs");
        assert!(matches[0].recent);
        assert_eq!(matches[1].display, "git:diff+");
        assert!(matches[1].recent);
        // Must not duplicate pinned items lower in the list, and 3rd recent is not pinned
        assert_eq!(matches.iter().filter(|m| m.display == "zeta.rs").count(), 1);
        assert_eq!(
            matches.iter().filter(|m| m.display == "git:diff+").count(),
            1
        );
        assert!(!matches.iter().any(|m| m.display == "deleted.rs"));
        assert_eq!(matches.iter().filter(|m| m.recent).count(), 2);
        assert_eq!(total, matches.len());

        // Under `@git:`, only recent Git items (up to 2) pin at the top
        let (git_matches, _) =
            search_mentions_with_recent(&root, "git:", &recents, None, 2).unwrap();
        assert_eq!(git_matches[0].display, "git:diff+");
        assert!(git_matches[0].recent);
        assert_eq!(
            git_matches
                .iter()
                .filter(|m| m.display == "git:diff+")
                .count(),
            1
        );

        // Under non-empty filter query, normal fuzzy search applies without unrelated pins
        let (alpha_matches, _) =
            search_mentions_with_recent(&root, "alpha", &recents, None, 3).unwrap();
        assert_eq!(alpha_matches.len(), 1);
        assert_eq!(alpha_matches[0].display, "alpha.rs");
        assert!(!alpha_matches[0].recent);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn search_mentions_total_not_overcounted_when_pinned_file_ranks_past_cap() {
        let root = temp_workspace("recent-total-cap");
        // Create 110 files so zzz_last.rs sorts after MAX_STORED_MATCHES (100).
        for i in 0..109 {
            fs::write(root.join(format!("f_{i:03}.rs")), "fn f() {}\n").unwrap();
        }
        fs::write(root.join("zzz_last.rs"), "fn z() {}\n").unwrap();

        let (_, baseline_total) = search_mentions_with_recent(&root, "", &[], None, 1).unwrap();
        assert_eq!(baseline_total, 110 + 5); // 110 files + 4 builtin git:* + 1 builtin thoughts:last entries

        let recents = vec![RecentMention {
            display: "zzz_last.rs".into(),
            kind: RecentMentionKind::File,
            detail: root.join("zzz_last.rs").display().to_string(),
        }];
        let (matches, pinned_total) =
            search_mentions_with_recent(&root, "", &recents, None, 2).unwrap();
        assert_eq!(matches.len(), MAX_STORED_MATCHES);
        assert_eq!(matches[0].display, "zzz_last.rs");
        assert!(matches[0].recent);
        assert_eq!(
            pinned_total, baseline_total,
            "pinning a file ranked beyond MAX_STORED_MATCHES must not overcount total"
        );

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn mention_popup_optimistic_filtering_avoids_recent_commit_flicker() {
        let mut base = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 1,
                query: String::new(),
                bracketed: false,
            },
            1,
            None,
        );
        base.apply_results(
            1,
            "",
            vec![
                MentionMatch {
                    display: "git:abc1234+".into(),
                    kind: MentionKind::Git,
                    detail: "fix parser".into(),
                    score: 500_000,
                    recent: true,
                },
                MentionMatch {
                    display: "alpha.rs".into(),
                    kind: MentionKind::File,
                    detail: "/ws/alpha.rs".into(),
                    score: 990,
                    recent: false,
                },
                MentionMatch {
                    display: "git:diff+".into(),
                    kind: MentionKind::Git,
                    detail: "Unstaged git diff with tree-sitter AST context".into(),
                    score: 950,
                    recent: false,
                },
            ],
            3,
        );

        // 1. Typing `@a` drops pinned recent commit immediately (non-`git:` searches don't return commits).
        let typed_a = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 2,
                query: "a".into(),
                bracketed: false,
            },
            2,
            Some(&base),
        );
        assert!(!typed_a
            .matches
            .iter()
            .any(|m| m.display.starts_with("git:abc1234")));
        assert!(typed_a.matches.iter().any(|m| m.display == "alpha.rs"));

        // 2. Typing `@git:` preserves `+` on pinned recent `git:abc1234+` while loading.
        let typed_git = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 5,
                query: "git:".into(),
                bracketed: false,
            },
            3,
            Some(&base),
        );
        let pinned = typed_git
            .matches
            .iter()
            .find(|m| m.display == "git:abc1234+")
            .expect("pinned git:abc1234+ should retain + while loading @git:");
        assert!(pinned.recent);

        // 3. Backspacing from `@git:+` to `@git:` still strips `+` on non-recent commits.
        let mut plus_popup = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 6,
                query: "git:+".into(),
                bracketed: false,
            },
            4,
            None,
        );
        plus_popup.apply_results(
            4,
            "git:+",
            vec![MentionMatch {
                display: "git:def5678+".into(),
                kind: MentionKind::Git,
                detail: "other commit".into(),
                score: 100_000,
                recent: false,
            }],
            1,
        );
        let backspaced_git = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 5,
                query: "git:".into(),
                bracketed: false,
            },
            5,
            Some(&plus_popup),
        );
        assert_eq!(backspaced_git.matches[0].display, "git:def5678");
    }

    #[test]
    fn recent_git_mentions_support_literal_plus_branches_and_symbolic_refs() {
        let root = temp_workspace("recent-git-refs");
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        fs::write(root.join("code.rs"), "fn main() {}\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "-m", "plus branch commit"]);
        run_out(&["branch", "c++"]);

        let m_plus_branch = recent_mention_from_resolved(&root, "git:c++").unwrap();
        assert_eq!(m_plus_branch.detail, "plus branch commit");
        let m_head_plus = recent_mention_from_resolved(&root, "git:HEAD+").unwrap();
        assert_eq!(m_head_plus.detail, "plus branch commit");

        let recents = vec![m_plus_branch, m_head_plus];
        let (matches, _) = search_mentions_with_recent(&root, "git:", &recents, None, 1).unwrap();
        assert_eq!(matches[0].display, "git:c++");
        assert!(matches[0].recent);
        assert_eq!(matches[0].detail, "plus branch commit");
        assert_eq!(matches[1].display, "git:HEAD+");
        assert!(matches[1].recent);
        assert_eq!(matches[1].detail, "plus branch commit");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recent_git_mentions_canonicalize_head_sha_and_hide_amended_commits() {
        let root = temp_workspace("recent-git-amend");
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        fs::write(root.join("code.rs"), "fn v1() {}\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "-m", "initial commit"]);
        let head_before = run_out(&["rev-parse", "--short", "HEAD"]);

        // Selecting current HEAD commit by SHA stores symbolic `git:head` / `git:head+`.
        let head_recent =
            recent_mention_from_resolved(&root, &format!("git:{head_before}")).unwrap();
        assert_eq!(head_recent.display, "git:head");
        let head_plus_recent =
            recent_mention_from_resolved(&root, &format!("git:{head_before}+")).unwrap();
        assert_eq!(head_plus_recent.display, "git:head+");

        // Also simulate a legacy recent entry saved directly as the pre-amend SHA.
        let stale_sha_recent = RecentMention {
            display: format!("git:{head_before}"),
            kind: RecentMentionKind::Git,
            detail: "initial commit".into(),
        };

        // Amend HEAD.
        fs::write(root.join("code.rs"), "fn v2() {}\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "--amend", "-m", "amended commit"]);

        let recents = vec![stale_sha_recent, head_recent];
        let (matches, _) = search_mentions_with_recent(&root, "git:", &recents, None, 1).unwrap();
        // Pre-amend SHA is hidden from recent; `git:head` resolves to the new amended commit.
        assert!(!matches
            .iter()
            .any(|m| m.recent && m.display == format!("git:{head_before}")));
        assert_eq!(matches[0].display, "git:head");
        assert!(matches[0].recent);
        assert_eq!(matches[0].detail, "amended commit");

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn glob_preview_and_directory_drilldown_glob_entry_report_counts_and_limits() {
        let root = temp_workspace("glob-preview");
        fs::create_dir_all(root.join("proto/sub")).unwrap();
        fs::write(root.join("proto/a.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("proto/b.proto"), "syntax = \"proto3\";").unwrap();
        fs::write(root.join("proto/sub/c.proto"), "syntax = \"proto3\";").unwrap();

        // `@[proto/*` previews direct match count AND lists the matched files below it.
        let (preview, total) = search_mentions(&root, "proto/*", None, 1).unwrap();
        assert_eq!(total, 3);
        assert_eq!(preview.len(), 3);
        assert_eq!(preview[0].display, "proto/*");
        assert_eq!(preview[0].detail, "2 files");
        assert_eq!(preview[1].display, "proto/a.proto");
        assert_eq!(preview[1].detail, "matched");
        assert_eq!(preview[2].display, "proto/b.proto");
        assert_eq!(preview[2].detail, "matched");

        // `@[proto/` directory drill-down exposes `proto/*` at the top.
        let (drill, _) = search_mentions(&root, "proto/", None, 2).unwrap();
        assert_eq!(drill[0].display, "proto/*");
        assert_eq!(drill[0].detail, "2 files");

        // Over-limit glob shows `· over limit` and caps previewed files at MAX_GLOB_PREVIEW_FILES.
        fs::create_dir_all(root.join("big")).unwrap();
        for i in 0..=crate::input::MAX_FILES {
            fs::write(root.join(format!("big/f_{i:02}.txt")), "x").unwrap();
        }
        let (over, over_total) = search_mentions(&root, "big/*", None, 3).unwrap();
        assert_eq!(over[0].display, "big/*");
        assert_eq!(over[0].detail, "31 files · over limit");
        assert_eq!(over.len(), 1 + crate::input::MAX_GLOB_PREVIEW_FILES);
        assert_eq!(over_total, 1 + 31);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn git_diff_drilldown_lists_changed_directories_by_file_count_and_formats_bracketed_pathspec() {
        let root = temp_workspace("git-diff-drilldown");
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        fs::create_dir_all(root.join("proto")).unwrap();
        fs::create_dir_all(root.join("src/tui")).unwrap();
        fs::write(root.join("proto/a.proto"), "1\n").unwrap();
        fs::write(root.join("src/tui/a.rs"), "1\n").unwrap();
        fs::write(root.join("src/tui/b.rs"), "1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);

        // Modify 2 files in src/tui/ and 1 file in proto/
        fs::write(root.join("proto/a.proto"), "2\n").unwrap();
        fs::write(root.join("src/tui/a.rs"), "2\n").unwrap();
        fs::write(root.join("src/tui/b.rs"), "2\n").unwrap();

        let (matches, _) = search_mentions(&root, "git:diff", None, 1).unwrap();
        assert_eq!(matches[0].display, "git:diff");
        assert!(matches[0].detail.contains("(3 files)"));
        let tui_dir = matches
            .iter()
            .find(|m| m.display == "git:diff src/tui/")
            .expect("expected src/tui/ drilldown");
        assert_eq!(tui_dir.detail, "2 files");
        assert_eq!(tui_dir.format_insertion(true), "@[git:diff src/tui/] ");
        let proto_dir = matches
            .iter()
            .find(|m| m.display == "git:diff proto/")
            .expect("expected proto/ drilldown");
        assert_eq!(proto_dir.detail, "1 file");
        // src/tui/ (2 files) ranks before proto/ (1 file)
        let tui_idx = matches
            .iter()
            .position(|m| m.display == "git:diff src/tui/")
            .unwrap();
        let proto_idx = matches
            .iter()
            .position(|m| m.display == "git:diff proto/")
            .unwrap();
        assert!(tui_idx < proto_idx);

        // Subdirectory workspace (`-C src`) must return `--relative` paths (`tui/`, not `src/tui/`).
        let (sub_matches, _) = search_mentions(&root.join("src"), "git:diff", None, 2).unwrap();
        assert!(sub_matches.iter().any(|m| m.display == "git:diff tui/"));
        assert!(!sub_matches.iter().any(|m| m.display == "git:diff src/tui/"));

        // Optimistic popup filtering keeps `+` before pathspec (`git:diff+ proto/`, not `git:diff proto/+`)
        // and does not falsely match `git:head` against commit SHA/time metadata.
        let mut popup_diff = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 9,
                query: "git:diff".into(),
                bracketed: true,
            },
            1,
            None,
        );
        popup_diff.apply_results(
            1,
            "git:diff",
            vec![
                MentionMatch {
                    display: "git:diff".into(),
                    kind: MentionKind::Git,
                    detail: "Unstaged git diff (3 files)".into(),
                    score: 200_000,
                    recent: false,
                },
                MentionMatch {
                    display: "git:diff proto/".into(),
                    kind: MentionKind::Git,
                    detail: "1 file".into(),
                    score: 199_900,
                    recent: false,
                },
                MentionMatch {
                    display: "git:head".into(),
                    kind: MentionKind::Git,
                    detail: "abc1234  2h  fix parser".into(),
                    score: 199_000,
                    recent: false,
                },
            ],
            3,
        );
        let popup_diff_plus = MentionPopup::new(
            &MentionQuery {
                start: 0,
                end: 10,
                query: "git:diff+".into(),
                bracketed: true,
            },
            2,
            Some(&popup_diff),
        );
        assert!(popup_diff_plus
            .matches
            .iter()
            .any(|m| m.display == "git:diff+ proto/"));
        assert!(!popup_diff_plus
            .matches
            .iter()
            .any(|m| m.display == "git:diff proto/+"));
        assert!(!popup_diff_plus
            .matches
            .iter()
            .any(|m| m.display.starts_with("git:head")));

        // Recent mentions: commit+pathspec canonicalizes HEAD SHA and survives validation; `thoughts:` is not stored as file.
        let head_sha = {
            let out = std::process::Command::new("git")
                .args(["rev-parse", "--short", "HEAD"])
                .current_dir(&root)
                .output()
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let scoped_recent =
            recent_mention_from_resolved(&root, &format!("git:{head_sha} proto/")).unwrap();
        assert_eq!(scoped_recent.display, "git:head proto/");
        assert!(recent_mention_from_resolved(&root, "thoughts:last").is_none());
        let valid_recents = resolve_valid_recent_matches(&root, &[scoped_recent], true, 2);
        assert_eq!(valid_recents.len(), 1);
        assert_eq!(valid_recents[0].display, "git:head proto/");

        // Glob preview honors cancellation counter.
        let cancel = AtomicU64::new(99);
        assert!(search_mentions(&root, "proto/*", Some(&cancel), 1).is_none());

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn parse_at_cursor_keeps_popup_after_typed_at_and_pasted_path_but_ignores_pasted_at() {
        let mut editor = Editor::default();
        editor.insert("@");
        assert!(editor.paste("a/b/c.d"));
        let parsed = parse_at_cursor(&editor).expect("popup should stay active for typed @");
        assert_eq!(parsed.start, 0);
        assert_eq!(parsed.end, 8);
        assert_eq!(parsed.query, "a/b/c.d");
        assert!(!parsed.bracketed);

        let mut pasted_at = Editor::default();
        assert!(pasted_at.paste("@a/b/c.d"));
        assert!(
            parse_at_cursor(&pasted_at).is_none(),
            "@ inside pasted text must not open mention popup"
        );
    }

    #[test]
    fn git_glob_preview_lists_matching_files_for_diff_staged_and_commit() {
        let root = temp_workspace("git-glob-preview");
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        fs::create_dir_all(root.join("docs/sub")).unwrap();
        fs::write(root.join("A.md"), "v1\n").unwrap();
        fs::write(root.join("docs/B.md"), "v1\n").unwrap();
        fs::write(root.join("docs/sub/C.md"), "v1\n").unwrap();
        fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);

        // Unstaged changes
        fs::write(root.join("A.md"), "v2\n").unwrap();
        fs::write(root.join("docs/B.md"), "v2\n").unwrap();
        fs::write(root.join("docs/sub/C.md"), "v2\n").unwrap();
        fs::write(root.join("main.rs"), "fn main() { let _ = 1; }\n").unwrap();

        let (diff_root_md, total) = search_mentions(&root, "git:diff *.md", None, 1).unwrap();
        assert_eq!(total, 2);
        assert_eq!(diff_root_md[0].display, "git:diff *.md");
        assert_eq!(diff_root_md[0].detail, "1 file");
        assert_eq!(diff_root_md[1].display, "git:diff A.md");
        assert_eq!(diff_root_md[1].detail, "matched");

        // Staged changes
        run(&["add", "."]);
        let (staged_all_md, total_all) =
            search_mentions(&root, "git:staged+ **/*.md", None, 2).unwrap();
        assert_eq!(total_all, 4);
        assert_eq!(staged_all_md[0].display, "git:staged+ **/*.md");
        assert_eq!(staged_all_md[0].detail, "3 files");
        let listed: Vec<&str> = staged_all_md[1..]
            .iter()
            .map(|m| m.display.as_str())
            .collect();
        assert_eq!(
            listed,
            vec![
                "git:staged+ A.md",
                "git:staged+ docs/B.md",
                "git:staged+ docs/sub/C.md",
            ]
        );

        let (staged_docs_md, _) = search_mentions(&root, "git:staged+ docs/*.md", None, 3).unwrap();
        assert_eq!(staged_docs_md[0].detail, "1 file");
        assert_eq!(staged_docs_md[1].display, "git:staged+ docs/B.md");

        // Commit changes
        run(&["commit", "-m", "update markdown"]);
        let (head_docs_md, _) = search_mentions(&root, "git:head+ docs/**/*.md", None, 4).unwrap();
        assert_eq!(head_docs_md[0].display, "git:head+ docs/**/*.md");
        assert_eq!(head_docs_md[0].detail, "2 files");
        let head_listed: Vec<&str> = head_docs_md[1..]
            .iter()
            .map(|m| m.display.as_str())
            .collect();
        assert_eq!(
            head_listed,
            vec!["git:head+ docs/B.md", "git:head+ docs/sub/C.md"]
        );

        fs::remove_dir_all(&root).unwrap();
    }
}
