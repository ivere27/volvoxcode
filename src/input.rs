//! File mentions are references to native uploads, never expanded file contents.
use crate::domain::{Result, ServiceError};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    ops::Range,
    path::{Path, PathBuf},
};

pub const MAX_FILES: usize = 30;
pub const MAX_FILE_BYTES: u64 = crate::domain::MAX_ARTIFACT_BYTES;

pub(crate) const IGNORED_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    "__pycache__",
    ".next",
    ".venv",
    "venv",
    "dist",
    ".cache",
    ".hg",
    ".svn",
];

pub(crate) fn is_glob_pattern(path: &str) -> bool {
    path.contains(['*', '?'])
}

/// Match a single path segment against a glob segment supporting `*` and `?` only.
/// Character classes like `[id]` are intentionally treated as literal characters.
fn glob_match_segment(pat: &str, seg: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let s: Vec<char> = seg.chars().collect();
    let (mut pi, mut si) = (0usize, 0usize);
    let (mut star_p, mut star_s) = (None, 0usize);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_s = si;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_s += 1;
            si = star_s;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) fn glob_match_path(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let mut dp = vec![vec![false; path_segs.len() + 1]; pat_segs.len() + 1];
    dp[0][0] = true;
    for i in 1..=pat_segs.len() {
        if pat_segs[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=pat_segs.len() {
        for j in 1..=path_segs.len() {
            if pat_segs[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if dp[i - 1][j - 1] && glob_match_segment(pat_segs[i - 1], path_segs[j - 1]) {
                dp[i][j] = true;
            }
        }
    }
    dp[pat_segs.len()][path_segs.len()]
}

fn is_binary_file(path: &Path) -> bool {
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 8192];
    match f.read(&mut buf) {
        Ok(n) => buf[..n].contains(&0),
        Err(_) => false,
    }
}

pub(crate) struct GlobResolution {
    pub files: Vec<PathBuf>,
    pub total_matched: usize,
    pub skipped: usize,
}

pub(crate) struct GlobPreview {
    pub files: Vec<String>,
    pub total_matched: usize,
    pub truncated: bool,
}

const MAX_GLOB_WALK_ENTRIES: usize = 25_000;
pub(crate) const GLOB_PREVIEW_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(250);
pub(crate) const MAX_GLOB_PREVIEW_FILES: usize = MAX_FILES;

fn resolve_glob_files_internal(
    workspace: &Path,
    raw_pattern: &str,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
    preview_only: bool,
    deadline: Option<std::time::Instant>,
) -> Option<(GlobResolution, Vec<String>, bool)> {
    let is_cancelled = || {
        cancel.is_some_and(|(counter, id)| counter.load(std::sync::atomic::Ordering::Relaxed) != id)
    };
    if is_cancelled() {
        return None;
    }
    let pattern = raw_pattern.trim_start_matches("./");
    if pattern.is_empty()
        || pattern.starts_with('/')
        || pattern.starts_with("~/")
        || pattern.split('/').any(|s| s == "..")
    {
        return Some((
            GlobResolution {
                files: Vec::new(),
                total_matched: 0,
                skipped: 0,
            },
            Vec::new(),
            false,
        ));
    }
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() {
        return Some((
            GlobResolution {
                files: Vec::new(),
                total_matched: 0,
                skipped: 0,
            },
            Vec::new(),
            false,
        ));
    }
    let first_wild = pat_segs
        .iter()
        .position(|s| is_glob_pattern(s))
        .unwrap_or(pat_segs.len());
    let walk_root = if first_wild > 0 {
        let mut root = workspace.to_path_buf();
        for seg in &pat_segs[..first_wild] {
            root.push(seg);
        }
        root
    } else {
        workspace.to_path_buf()
    };
    if !walk_root.exists() {
        return Some((
            GlobResolution {
                files: Vec::new(),
                total_matched: 0,
                skipped: 0,
            },
            Vec::new(),
            false,
        ));
    }
    let has_globstar = pat_segs.contains(&"**");
    let include_hidden = pat_segs.iter().any(|s| s.starts_with('.'));
    let owned_segs: Vec<String> = pat_segs.iter().map(|s| (*s).to_owned()).collect();
    let mut builder = ignore::WalkBuilder::new(&walk_root);
    builder
        .standard_filters(false)
        .hidden(!include_hidden)
        .ignore(true)
        .parents(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false);
    if !has_globstar {
        let remaining_depth = pat_segs.len().saturating_sub(first_wild);
        builder.max_depth(Some(remaining_depth));
    }
    builder.filter_entry(move |entry| {
        if entry.depth() == 0 {
            return true;
        }
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            let name = entry.file_name().to_string_lossy();
            if IGNORED_DIRS.contains(&name.as_ref()) {
                let seg_idx = first_wild + entry.depth() - 1;
                let explicitly_named = owned_segs
                    .get(seg_idx)
                    .is_some_and(|seg| seg == name.as_ref());
                if !explicitly_named {
                    return false;
                }
            }
        }
        true
    });

    let mut matched: Vec<(String, PathBuf)> = Vec::new();
    let mut preview_rel: Vec<String> = Vec::new();
    let mut total_matched = 0usize;
    let mut skipped = 0usize;
    let mut visited = 0usize;
    let mut truncated = false;
    for entry in builder.build().flatten() {
        visited += 1;
        if visited.is_multiple_of(128) {
            if is_cancelled() {
                return None;
            }
            if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
                truncated = true;
                break;
            }
        }
        if visited > MAX_GLOB_WALK_ENTRIES {
            truncated = true;
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(workspace) else {
            continue;
        };
        let rel_str = format_rel_mention_path(rel);
        if !glob_match_path(pattern, &rel_str) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
            skipped += 1;
            continue;
        }
        // Once over MAX_FILES, skip expensive binary sniffing and canonicalization.
        if total_matched > MAX_FILES {
            total_matched += 1;
            continue;
        }
        if is_binary_file(entry.path()) {
            skipped += 1;
            continue;
        }
        total_matched += 1;
        if preview_only {
            if preview_rel.len() < MAX_GLOB_PREVIEW_FILES {
                preview_rel.push(rel_str);
            }
        } else if total_matched <= MAX_FILES {
            if let Ok(canon) = entry.path().canonicalize() {
                matched.push((rel_str, canon));
            }
        }
    }
    if is_cancelled() {
        return None;
    }
    if preview_only {
        preview_rel.sort();
        preview_rel.dedup();
        return Some((
            GlobResolution {
                files: Vec::new(),
                total_matched,
                skipped,
            },
            preview_rel,
            truncated,
        ));
    }
    if total_matched > MAX_FILES {
        return Some((
            GlobResolution {
                files: Vec::new(),
                total_matched,
                skipped,
            },
            Vec::new(),
            truncated,
        ));
    }
    matched.sort_by(|a, b| a.0.cmp(&b.0));
    let mut files = Vec::with_capacity(matched.len());
    for (_, path) in matched {
        if !files.contains(&path) {
            files.push(path);
        }
    }
    Some((
        GlobResolution {
            files,
            total_matched,
            skipped,
        },
        Vec::new(),
        truncated,
    ))
}

pub(crate) fn resolve_glob_files(workspace: &Path, raw_pattern: &str) -> GlobResolution {
    resolve_glob_files_internal(workspace, raw_pattern, None, false, None)
        .map(|(res, _, _)| res)
        .unwrap_or(GlobResolution {
            files: Vec::new(),
            total_matched: 0,
            skipped: 0,
        })
}

pub(crate) fn preview_glob(
    workspace: &Path,
    raw_pattern: &str,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> Option<GlobPreview> {
    let deadline = Some(std::time::Instant::now() + GLOB_PREVIEW_TIMEOUT);
    resolve_glob_files_internal(workspace, raw_pattern, cancel, true, deadline).map(
        |(res, files, truncated)| GlobPreview {
            files,
            total_matched: res.total_matched,
            truncated,
        },
    )
}

pub(crate) fn preview_glob_count(
    workspace: &Path,
    raw_pattern: &str,
    cancel: Option<(&std::sync::atomic::AtomicU64, u64)>,
) -> Option<usize> {
    preview_glob(workspace, raw_pattern, cancel).map(|p| p.total_matched)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AttachmentSource {
    /// Existing local file inside or outside the workspace; never deleted by cleanup.
    LocalFile(PathBuf),
    /// Temporary file created by `@git:*` or `@thoughts:*`; deleted on failure/cancel/upload.
    TempFile {
        path: PathBuf,
        name: String,
        mime: Option<&'static str>,
        cleanup_dir: Option<PathBuf>,
    },
    /// Remote HTTP(S) file fetched by the client into a temporary file during upload.
    RemoteUrl {
        url: String,
        suggested_name: String,
        slot: usize,
        token: String,
    },
}

impl AttachmentSource {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::LocalFile(p) | Self::TempFile { path: p, .. } => Some(p.as_path()),
            Self::RemoteUrl { .. } => None,
        }
    }

    pub fn is_temp(&self) -> bool {
        matches!(self, Self::TempFile { .. })
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteUrl { .. })
    }

    fn temp_from_path(path: PathBuf, mime: Option<&'static str>) -> Self {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let temp_root = std::env::temp_dir();
        let cleanup_dir = path
            .parent()
            .filter(|parent| *parent != temp_root)
            .map(Path::to_path_buf);
        Self::TempFile {
            path,
            name,
            mime,
            cleanup_dir,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct PreparedInput {
    pub text: String,
    pub display_text: String,
    pub display_literals: Vec<Range<usize>>,
    pub promotions: Vec<Range<usize>>,
    pub attachments: Vec<AttachmentSource>,
    pub warnings: Vec<String>,
    pub resolved_mentions: Vec<String>,
}

pub(crate) fn is_http_url_mention(raw: &str) -> bool {
    raw.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || raw
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
}

pub(crate) fn validate_remote_url_mention(
    raw: &str,
) -> std::result::Result<(String, String), String> {
    let parsed = crate::web::validate_http_url(raw, true)?;
    let url = parsed.as_str().split_once('#').map_or_else(
        || parsed.as_str().to_owned(),
        |(before, _)| before.to_owned(),
    );
    let suggested_name = crate::artifact_mime::suggested_name_from_url(&url);
    Ok((url, suggested_name))
}

fn alloc_slot_nonce(text: &str) -> String {
    loop {
        let candidate = format!("__vxc_slot_{}_", uuid::Uuid::new_v4().simple());
        if !text.contains(&candidate) {
            return candidate;
        }
    }
}

/// Replace all internal remote-attachment slot tokens in `message` with
/// `[Attached file: <final_name>]`, applying any renamed filenames from upload.
pub fn resolve_slot_markers(
    message: &mut String,
    attachments: &[AttachmentSource],
    renamed_slots: &[(usize, String)],
) {
    let renamed: HashMap<usize, &str> = renamed_slots
        .iter()
        .map(|(slot, name)| (*slot, name.as_str()))
        .collect();
    #[cfg(debug_assertions)]
    let mut seen_slots = std::collections::HashSet::new();
    for att in attachments {
        if let AttachmentSource::RemoteUrl {
            suggested_name,
            slot,
            token,
            ..
        } = att
        {
            #[cfg(debug_assertions)]
            debug_assert!(
                seen_slots.insert(*slot),
                "duplicate RemoteUrl slot id {slot} in attachments"
            );
            let final_name = renamed
                .get(slot)
                .copied()
                .unwrap_or(suggested_name.as_str());
            let replacement = format!("[Attached file: {final_name}]");
            if message.contains(token.as_str()) {
                *message = message.replace(token.as_str(), &replacement);
            }
        }
    }
}

/// Shifts non-overlapping byte ranges after applying sorted, non-overlapping
/// `(original_span, replacement_len)` edits, clamping results to `max_len`.
pub(crate) fn shift_ranges(
    ranges: &[Range<usize>],
    edits: &[(Range<usize>, usize)],
    max_len: usize,
) -> Vec<Range<usize>> {
    if ranges.is_empty() {
        return Vec::new();
    }
    if edits.is_empty() {
        return ranges
            .iter()
            .filter_map(|r| {
                let start = r.start.min(max_len);
                let end = r.end.min(max_len);
                (start < end).then_some(start..end)
            })
            .collect();
    }
    ranges
        .iter()
        .filter_map(|r| {
            let mut start_delta: isize = 0;
            let mut end_delta: isize = 0;
            let mut start_override: Option<usize> = None;
            let mut end_override: Option<usize> = None;
            for (span, repl_len) in edits {
                let delta = *repl_len as isize - (span.end - span.start) as isize;
                if span.end <= r.start {
                    start_delta += delta;
                } else if span.start < r.start && r.start < span.end {
                    let mapped_span_end =
                        (span.start as isize + start_delta).max(0) as usize + repl_len;
                    if r.end <= span.end {
                        return None;
                    }
                    start_override = Some(mapped_span_end);
                }
                if span.end <= r.end {
                    end_delta += delta;
                } else if span.start < r.end && r.end < span.end {
                    let mapped_span_start = (span.start as isize + end_delta).max(0) as usize;
                    end_override = Some(mapped_span_start);
                } else if span.start >= r.end {
                    break;
                }
            }
            let start = start_override
                .unwrap_or_else(|| (r.start as isize + start_delta).max(0) as usize)
                .min(max_len);
            let end = end_override
                .unwrap_or_else(|| (r.end as isize + end_delta).max(0) as usize)
                .min(max_len);
            (start < end).then_some(start..end)
        })
        .collect()
}

pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

pub(crate) fn expand_home_path(path: &str) -> Option<PathBuf> {
    path.strip_prefix("~/")
        .and_then(|tail| Some(home_dir()?.join(tail)))
}

pub(crate) fn is_mention_boundary(before: Option<char>) -> bool {
    before.is_none_or(char::is_whitespace)
}

pub(crate) fn is_bracketed_mention_boundary(before: Option<char>) -> bool {
    before.is_none_or(|c| {
        c.is_whitespace() || matches!(c, '(' | '[' | '{' | '"' | '\'' | '\u{201c}' | '\u{2018}')
    })
}

pub(crate) fn parse_bracketed_mention(
    tail: &str,
) -> std::result::Result<Option<(&str, usize)>, &'static str> {
    if !tail.starts_with("@[") {
        return Ok(None);
    }
    let inner = &tail[2..];
    let mut depth = 0usize;
    for (i, c) in inner.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                if depth == 0 {
                    return Ok(Some((&inner[..i], 2 + i + 1)));
                }
                depth -= 1;
            }
            '\n' | '\r' => break,
            _ => {}
        }
    }
    Err("unclosed bracketed attachment path")
}

pub(crate) fn find_bracketed_mention_spans(text: &str) -> Vec<Range<usize>> {
    find_bracketed_mention_spans_with_literals(text, &[])
}

pub(crate) fn find_bracketed_mention_spans_with_literals(
    text: &str,
    literals: &[Range<usize>],
) -> Vec<Range<usize>> {
    let literal_index_at =
        |position: usize| literals.iter().position(|range| range.contains(&position));
    let is_literal = |position: usize| literal_index_at(position).is_some();
    let mut spans = Vec::new();
    let mut outer_fenced = None;
    let mut active_paste: Option<usize> = None;
    let mut paste_fenced = None;
    let mut line_offset = 0;
    for line in text.split_inclusive('\n') {
        let offset = line_offset;
        line_offset += line.len();
        let trimmed = line.trim_start();
        let marker_start = offset + line.len() - trimmed.len();
        if !(marker_start..marker_start + 3).any(is_literal)
            && crate::tools::codec::toggle_fence(trimmed, &mut outer_fenced)
        {
            continue;
        }
        if outer_fenced.is_some() {
            continue;
        }
        let mut pos = 0;
        if let Some(p_idx) = literal_index_at(marker_start) {
            if (marker_start..marker_start + 3).all(|p| literal_index_at(p) == Some(p_idx)) {
                if active_paste != Some(p_idx) {
                    active_paste = Some(p_idx);
                    paste_fenced = None;
                }
                if crate::tools::codec::toggle_fence(trimmed, &mut paste_fenced) {
                    pos = literals[p_idx].end.saturating_sub(offset).min(line.len());
                    if pos >= line.len() {
                        continue;
                    }
                }
            }
        }
        let mut outer_inline = false;
        let mut paste_inline = false;
        while pos < line.len() {
            let abs_pos = offset + pos;
            let cur_paste = literal_index_at(abs_pos);
            if cur_paste != active_paste {
                active_paste = cur_paste;
                paste_fenced = None;
                paste_inline = false;
            }
            let c = line[pos..].chars().next().unwrap();
            let in_paste = cur_paste.is_some();
            if in_paste && paste_fenced.is_some() {
                pos += c.len_utf8();
                continue;
            }
            if c == '`' {
                if in_paste {
                    paste_inline = !paste_inline;
                } else {
                    outer_inline = !outer_inline;
                }
                pos += 1;
                continue;
            }
            let in_inline = if in_paste { paste_inline } else { outer_inline };
            if in_inline || c != '@' {
                pos += c.len_utf8();
                continue;
            }
            let before = line[..pos].chars().next_back();
            if !is_bracketed_mention_boundary(before) {
                pos += 1;
                continue;
            }
            if line[pos..].starts_with("@@[") {
                pos += 2;
                continue;
            }
            if let Ok(Some((inner, len))) = parse_bracketed_mention(&line[pos..]) {
                if !inner.is_empty() {
                    spans.push(offset + pos..offset + pos + len);
                }
                pos += len;
                continue;
            }
            pos += 1;
        }
    }
    spans
}

pub fn file(workspace: &Path, path: &Path) -> Result<PathBuf> {
    let path = if let Some(tail) = path.to_str().and_then(|s| s.strip_prefix("~/")) {
        home_dir().unwrap_or_default().join(tail)
    } else {
        workspace.join(path)
    };
    let path = path
        .canonicalize()
        .map_err(|e| ServiceError::invalid(format!("cannot attach {}: {e}", path.display())))?;
    let metadata = path.metadata().map_err(ServiceError::storage)?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(ServiceError::invalid(format!(
            "attachments must be regular files of at most {}",
            crate::domain::MAX_ARTIFACT_LABEL
        )));
    }
    Ok(path)
}

fn run_git_patch(
    workspace: &Path,
    args: &[&str],
    filename: &str,
    operation: &str,
    empty_err: &str,
) -> Result<PathBuf> {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(workspace).args(args);
    let temp_dir =
        std::env::temp_dir().join(format!("volvoxcode-git-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&temp_dir).map_err(ServiceError::storage)?;
    let patch_path = temp_dir.join(filename);

    let mut child = match cmd
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => {
            let _ = std::fs::remove_dir(&temp_dir);
            return Err(ServiceError::invalid(format!("git command failed: {e}")));
        }
    };

    let mut file = match std::fs::File::create(&patch_path) {
        Ok(f) => f,
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir(&temp_dir);
            return Err(ServiceError::storage(e));
        }
    };

    let cleanup = || {
        let _ = std::fs::remove_file(&patch_path);
        let _ = std::fs::remove_dir(&temp_dir);
    };

    let mut stdout = child.stdout.take().expect("stdout piped");
    let mut buffer = [0u8; 64 * 1024];
    let mut total_bytes = 0u64;
    let mut has_non_whitespace = false;
    let mut exceeded = false;

    loop {
        let n = match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                drop(file);
                cleanup();
                return Err(ServiceError::invalid(format!(
                    "failed to read {operation}: {e}"
                )));
            }
        };
        total_bytes += n as u64;
        if total_bytes > MAX_FILE_BYTES {
            exceeded = true;
            let _ = child.kill();
            break;
        }
        if !has_non_whitespace && buffer[..n].iter().any(|b| !b.is_ascii_whitespace()) {
            has_non_whitespace = true;
        }
        if let Err(e) = file.write_all(&buffer[..n]) {
            let _ = child.kill();
            let _ = child.wait();
            drop(file);
            cleanup();
            return Err(ServiceError::storage(e));
        }
    }

    if exceeded {
        let _ = child.wait();
        drop(file);
        cleanup();
        return Err(ServiceError::invalid(format!(
            "attachments must be regular files of at most {}",
            crate::domain::MAX_ARTIFACT_LABEL
        )));
    }

    if let Err(e) = file.flush() {
        let _ = child.wait();
        drop(file);
        cleanup();
        return Err(ServiceError::storage(e));
    }
    drop(file);

    let mut stderr_bytes = Vec::new();
    if let Some(mut stderr) = child.stderr.take() {
        let _ = stderr.read_to_end(&mut stderr_bytes);
    }
    let status = match child.wait() {
        Ok(status) => status,
        Err(e) => {
            cleanup();
            return Err(ServiceError::invalid(format!("git command failed: {e}")));
        }
    };

    if !status.success() {
        cleanup();
        let stderr = String::from_utf8_lossy(&stderr_bytes);
        if stderr.to_ascii_lowercase().contains("not a git repository") {
            return Err(ServiceError::invalid("not a git repository"));
        }
        return Err(ServiceError::invalid(format!(
            "{operation} failed: {}",
            stderr.trim()
        )));
    }

    if total_bytes == 0 || !has_non_whitespace {
        cleanup();
        return Err(ServiceError::invalid(empty_err));
    }

    Ok(patch_path)
}

pub(crate) fn sanitize_pathspec_slug(ps: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in ps.trim_matches('/').chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 32 {
            break;
        }
    }
    slug.trim_end_matches('-').to_owned()
}

pub(crate) fn validate_git_pathspec(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ServiceError::invalid("empty git pathspec"));
    }
    if trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.chars().any(char::is_control)
    {
        return Err(ServiceError::invalid(format!(
            "invalid git pathspec: {trimmed}"
        )));
    }
    let normalized = trimmed.trim_start_matches("./");
    if normalized.is_empty()
        || Path::new(normalized).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(ServiceError::invalid(format!(
            "invalid git pathspec: {trimmed}"
        )));
    }
    Ok(normalized.to_owned())
}

pub fn git_diff_file(workspace: &Path, staged: bool) -> Result<PathBuf> {
    git_diff_file_with_pathspec(workspace, staged, None)
}

pub(crate) fn git_pathspec_mode_flag(pathspec: Option<&str>) -> Option<&'static str> {
    let ps = pathspec?;
    if ps.starts_with(":(") {
        None
    } else if is_glob_pattern(ps) {
        Some("--glob-pathspecs")
    } else {
        Some("--literal-pathspecs")
    }
}

fn git_diff_file_with_pathspec(
    workspace: &Path,
    staged: bool,
    pathspec: Option<&str>,
) -> Result<PathBuf> {
    let suffix = pathspec
        .map(sanitize_pathspec_slug)
        .filter(|s| !s.is_empty())
        .map(|s| format!("-{s}"))
        .unwrap_or_default();
    let mut args: Vec<&str> = Vec::new();
    if let Some(flag) = git_pathspec_mode_flag(pathspec) {
        args.push(flag);
    }
    if staged {
        args.extend(["diff", "--staged", "--no-color", "--no-ext-diff"]);
    } else {
        args.extend(["diff", "--no-color", "--no-ext-diff"]);
    }
    if let Some(ps) = pathspec {
        args.push("--");
        args.push(ps);
    }
    let filename = if staged {
        format!("git-staged{suffix}.patch")
    } else {
        format!("git-diff{suffix}.patch")
    };
    let empty_err = match (staged, pathspec) {
        (true, Some(ps)) => format!("no staged git changes to attach for {ps}"),
        (true, None) => "no staged git changes to attach".to_owned(),
        (false, Some(ps)) => format!("no unstaged git changes to attach for {ps}"),
        (false, None) => "no unstaged git changes to attach".to_owned(),
    };
    run_git_patch(workspace, &args, &filename, "git diff", &empty_err)
}

pub(crate) fn normalize_git_rev(rev: &str) -> std::borrow::Cow<'_, str> {
    if rev.len() >= 4 && rev.is_char_boundary(4) && rev[..4].eq_ignore_ascii_case("head") {
        let rest = &rev[4..];
        if rest.is_empty() || matches!(rest.as_bytes()[0], b'~' | b'^' | b'@') {
            if &rev[..4] == "HEAD" {
                return std::borrow::Cow::Borrowed(rev);
            }
            return std::borrow::Cow::Owned(format!("HEAD{rest}"));
        }
    }
    std::borrow::Cow::Borrowed(rev)
}

fn resolve_git_commit(workspace: &Path, rev: &str) -> Result<String> {
    if rev.is_empty() {
        return Err(ServiceError::invalid("missing git commit id after git:"));
    }
    if rev.starts_with('-') || rev.chars().any(char::is_control) {
        return Err(ServiceError::invalid(format!("invalid git commit: {rev}")));
    }
    let normalized = normalize_git_rev(rev);
    let output = std::process::Command::new("git")
        .current_dir(workspace)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{normalized}^{{commit}}"),
        ])
        .output()
        .map_err(|e| ServiceError::invalid(format!("git command failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.to_ascii_lowercase().contains("not a git repository") {
            return Err(ServiceError::invalid("not a git repository"));
        }
        return Err(ServiceError::invalid(format!("unknown git commit: {rev}")));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sha.is_empty() || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ServiceError::invalid(format!("unknown git commit: {rev}")));
    }
    Ok(sha)
}

fn git_commit_patch_for_sha(
    workspace: &Path,
    full_sha: &str,
    pathspec: Option<&str>,
) -> Result<PathBuf> {
    let mode_flag = git_pathspec_mode_flag(pathspec);
    if let Some(ps) = pathspec {
        let mut check_args: Vec<&str> = Vec::new();
        if let Some(flag) = mode_flag {
            check_args.push(flag);
        }
        check_args.extend([
            "show",
            "--name-only",
            "--format=",
            "-m",
            "--first-parent",
            full_sha,
            "--",
            ps,
        ]);
        let check = std::process::Command::new("git")
            .current_dir(workspace)
            .args(&check_args)
            .output()
            .map_err(|e| ServiceError::invalid(format!("git command failed: {e}")))?;
        if check.status.success() && String::from_utf8_lossy(&check.stdout).trim().is_empty() {
            return Err(ServiceError::invalid(format!(
                "git commit produced empty output for {ps}"
            )));
        }
    }
    let short = &full_sha[..full_sha.len().min(12)];
    let suffix = pathspec
        .map(sanitize_pathspec_slug)
        .filter(|s| !s.is_empty())
        .map(|s| format!("-{s}"))
        .unwrap_or_default();
    let filename = format!("git-{short}{suffix}.patch");
    let mut args: Vec<&str> = Vec::new();
    if let Some(flag) = mode_flag {
        args.push(flag);
    }
    args.extend([
        "show",
        "-m",
        "--first-parent",
        "--no-color",
        "--no-ext-diff",
        full_sha,
    ]);
    if let Some(ps) = pathspec {
        args.push("--");
        args.push(ps);
    }
    let empty_err = match pathspec {
        Some(ps) => format!("git commit produced empty output for {ps}"),
        None => "git commit produced empty output".to_owned(),
    };
    run_git_patch(workspace, &args, &filename, "git show", &empty_err)
}

pub fn git_commit_file(workspace: &Path, rev: &str) -> Result<PathBuf> {
    let full_sha = resolve_git_commit(workspace, rev)?;
    git_commit_patch_for_sha(workspace, &full_sha, None)
}

pub use crate::tree_sitter_diff::{git_commit_expanded_file, git_diff_expanded_file};

pub fn cleanup_temp_attachments(attachments: &[AttachmentSource]) {
    let temp_root = std::env::temp_dir();
    for attachment in attachments {
        if let AttachmentSource::TempFile {
            path, cleanup_dir, ..
        } = attachment
        {
            let _ = std::fs::remove_file(path);
            let dir_to_remove = cleanup_dir.as_deref().or_else(|| path.parent());
            if let Some(parent) = dir_to_remove {
                if parent != temp_root {
                    let _ = std::fs::remove_dir(parent);
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum GitPatchKind {
    Diff,
    DiffPlus,
    Staged,
    StagedPlus,
    Commit(String),
    CommitPlus(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GitPatchTarget {
    kind: GitPatchKind,
    pathspec: Option<String>,
}

fn resolve_git_mention(
    workspace: &Path,
    spec: &str,
    git_cache: &mut HashMap<GitPatchTarget, PathBuf>,
    attachments: &mut Vec<AttachmentSource>,
    warnings: &mut Vec<String>,
) -> Result<AttachmentSource> {
    let (target_spec, pathspec) = match spec.split_once(char::is_whitespace) {
        Some((head, tail)) => (head, Some(validate_git_pathspec(tail)?)),
        None => (spec, None),
    };
    let kind = match target_spec {
        "diff" => GitPatchKind::Diff,
        "diff+" => GitPatchKind::DiffPlus,
        "staged" => GitPatchKind::Staged,
        "staged+" => GitPatchKind::StagedPlus,
        other => {
            let mut resolved = None;
            if let Some(rev) = other.strip_suffix('+') {
                if !rev.is_empty() {
                    if let Ok(sha) = resolve_git_commit(workspace, rev) {
                        resolved = Some(GitPatchKind::CommitPlus(sha));
                    }
                }
            }
            if let Some(kind) = resolved {
                kind
            } else {
                GitPatchKind::Commit(resolve_git_commit(workspace, other)?)
            }
        }
    };
    let target = GitPatchTarget { kind, pathspec };
    if let Some(existing) = git_cache.get(&target) {
        return Ok(AttachmentSource::temp_from_path(
            existing.clone(),
            Some("text/plain"),
        ));
    }
    let ps = target.pathspec.as_deref();
    let patch = match &target.kind {
        GitPatchKind::Diff => git_diff_file_with_pathspec(workspace, false, ps)?,
        GitPatchKind::DiffPlus => crate::tree_sitter_diff::git_diff_expanded_file_with_pathspec(
            workspace, false, ps, warnings,
        )?,
        GitPatchKind::Staged => git_diff_file_with_pathspec(workspace, true, ps)?,
        GitPatchKind::StagedPlus => crate::tree_sitter_diff::git_diff_expanded_file_with_pathspec(
            workspace, true, ps, warnings,
        )?,
        GitPatchKind::Commit(full_sha) => git_commit_patch_for_sha(workspace, full_sha, ps)?,
        GitPatchKind::CommitPlus(full_sha) => {
            crate::tree_sitter_diff::git_commit_expanded_file_with_pathspec(
                workspace, full_sha, ps, warnings,
            )?
        }
    };
    git_cache.insert(target, patch.clone());
    let temp = AttachmentSource::temp_from_path(patch, Some("text/plain"));
    if !attachments.iter().any(|a| a.path() == temp.path()) {
        attachments.push(temp.clone());
    }
    Ok(temp)
}

pub fn prepare(text: &str, workspace: &Path, explicit: &[PathBuf]) -> Result<PreparedInput> {
    prepare_with_literals(text, workspace, explicit, &[])
}

#[derive(Debug)]
struct PreparedBody {
    text: String,
    display_text: String,
    display_literals: Vec<Range<usize>>,
    promotions: Vec<Range<usize>>,
    warnings: Vec<String>,
    resolved_mentions: Vec<String>,
}

/// Pasted ranges only parse explicit `@[...]` attachments (with silent fallback on non-files);
/// bare `@target` tokens inside pasted ranges remain literal.
pub fn prepare_with_literals(
    text: &str,
    workspace: &Path,
    explicit: &[PathBuf],
    literals: &[Range<usize>],
) -> Result<PreparedInput> {
    let mut attachments = Vec::new();
    match prepare_internal(text, workspace, explicit, literals, &mut attachments) {
        Ok(body) => Ok(PreparedInput {
            text: body.text,
            display_text: body.display_text,
            display_literals: body.display_literals,
            promotions: body.promotions,
            attachments,
            warnings: body.warnings,
            resolved_mentions: body.resolved_mentions,
        }),
        Err(e) => {
            cleanup_temp_attachments(&attachments);
            Err(e)
        }
    }
}

fn format_rel_mention_path(rel: &Path) -> String {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            std::path::Component::ParentDir => parts.push("..".to_owned()),
            _ => return rel.display().to_string(),
        }
    }
    parts.join("/")
}

fn normalize_resolved_file_mention(
    workspace: &Path,
    raw_path: &str,
    canonical_file: &Path,
) -> String {
    if raw_path.starts_with("~/") {
        if let Some(canon_home) = home_dir().and_then(|h| h.canonicalize().ok()) {
            if let Ok(rel) = canonical_file.strip_prefix(&canon_home) {
                let rel_str = format_rel_mention_path(rel);
                if !rel_str.is_empty() {
                    return format!("~/{rel_str}");
                }
            }
        }
        return raw_path.to_owned();
    }
    if let Ok(canon_ws) = workspace.canonicalize() {
        if let Ok(rel) = canonical_file.strip_prefix(&canon_ws) {
            let rel_str = format_rel_mention_path(rel);
            if !rel_str.is_empty() {
                return rel_str;
            }
        }
    }
    let raw = Path::new(raw_path);
    if raw.is_relative() {
        let cleaned = format_rel_mention_path(raw);
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    canonical_file.display().to_string()
}

fn push_warning(warnings: &mut Vec<String>, warning: String) {
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct LineRangeSpec<'a> {
    base: &'a str,
    start: usize,
    end: usize,
}

/// Split a trailing `:LINE` or `:START-END` suffix when it syntactically matches a line range.
/// Returns `None` when there is no trailing numeric range suffix; returns `Some(Err(...))` when
/// the suffix looks like a line range (digits or digits-digits) but is invalid (0, reversed, overflow).
fn split_line_range_suffix(raw: &str) -> Option<Result<LineRangeSpec<'_>>> {
    let (base, suffix) = raw.rsplit_once(':')?;
    if base.is_empty() || suffix.is_empty() {
        return None;
    }
    let (start_str, end_str) = match suffix.split_once('-') {
        Some((s, e)) => (s, e),
        None => (suffix, suffix),
    };
    if start_str.is_empty()
        || end_str.is_empty()
        || !start_str.bytes().all(|b| b.is_ascii_digit())
        || !end_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let start = match start_str.parse::<usize>() {
        Ok(n) => n,
        Err(_) => {
            return Some(Err(ServiceError::invalid(format!(
                "invalid line range '{suffix}': line number is out of range"
            ))));
        }
    };
    let end = match end_str.parse::<usize>() {
        Ok(n) => n,
        Err(_) => {
            return Some(Err(ServiceError::invalid(format!(
                "invalid line range '{suffix}': line number is out of range"
            ))));
        }
    };
    if start == 0 || end == 0 {
        return Some(Err(ServiceError::invalid(format!(
            "invalid line range '{suffix}': line numbers are 1-based"
        ))));
    }
    if start > end {
        return Some(Err(ServiceError::invalid(format!(
            "invalid line range '{suffix}': start line exceeds end line"
        ))));
    }
    Some(Ok(LineRangeSpec { base, start, end }))
}

fn local_candidate_path(workspace: &Path, raw: &str) -> PathBuf {
    if let Some(tail) = raw.strip_prefix("~/") {
        home_dir().unwrap_or_default().join(tail)
    } else {
        workspace.join(raw)
    }
}

fn sliced_temp_filename(resolved_path: &Path, start: usize, end: usize) -> String {
    let range_tag = if start == end {
        format!("L{start}")
    } else {
        format!("L{start}-{end}")
    };
    let stem = resolved_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let stem = if stem.is_empty() {
        "slice"
    } else {
        stem.as_ref()
    };
    match resolved_path.extension().and_then(|e| e.to_str()) {
        Some(ext) if !ext.is_empty() => format!("{stem}-{range_tag}.{ext}"),
        _ => format!("{stem}-{range_tag}"),
    }
}

fn write_file_line_range(
    display_base: &str,
    resolved_path: &Path,
    start: usize,
    end: usize,
    writer: &mut impl Write,
) -> Result<()> {
    let f = std::fs::File::open(resolved_path)
        .map_err(|e| ServiceError::invalid(format!("cannot attach {display_base}: {e}")))?;
    let mut reader = BufReader::new(f);
    let mut line_buf = Vec::new();
    let mut line_no = 0usize;
    let width = end.to_string().len();
    let range_label = if start == end {
        start.to_string()
    } else {
        format!("{start}-{end}")
    };
    let header = format!("# {display_base}:{range_label}\n");
    let mut written_bytes = header.len() as u64;
    if written_bytes > MAX_FILE_BYTES {
        return Err(ServiceError::invalid(format!(
            "attachments must be regular files of at most {}",
            crate::domain::MAX_ARTIFACT_LABEL
        )));
    }
    writer
        .write_all(header.as_bytes())
        .map_err(ServiceError::storage)?;
    loop {
        line_buf.clear();
        let n = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| ServiceError::invalid(format!("cannot read {display_base}: {e}")))?;
        if n == 0 {
            break;
        }
        line_no += 1;
        if line_no < start {
            continue;
        }
        if line_no > end {
            break;
        }
        if line_buf.last() == Some(&b'\n') {
            line_buf.pop();
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
        }
        let text = String::from_utf8_lossy(&line_buf);
        let prefix = format!("{line_no:>width$}: ");
        written_bytes = written_bytes
            .saturating_add(prefix.len() as u64)
            .saturating_add(text.len() as u64)
            .saturating_add(1);
        if written_bytes > MAX_FILE_BYTES {
            return Err(ServiceError::invalid(format!(
                "attachments must be regular files of at most {}",
                crate::domain::MAX_ARTIFACT_LABEL
            )));
        }
        writer
            .write_all(prefix.as_bytes())
            .and_then(|()| writer.write_all(text.as_bytes()))
            .and_then(|()| writer.write_all(b"\n"))
            .map_err(ServiceError::storage)?;
    }
    if line_no < end {
        return if line_no == 0 {
            Err(ServiceError::invalid(format!(
                "line range {range_label} is outside {display_base} (file is empty)"
            )))
        } else {
            Err(ServiceError::invalid(format!(
                "line range {range_label} is outside {display_base} ({line_no} lines)"
            )))
        };
    }
    writer.flush().map_err(ServiceError::storage)?;
    Ok(())
}

fn resolve_sliced_file_mention(
    workspace: &Path,
    resolved_path: PathBuf,
    spec: LineRangeSpec<'_>,
    slice_cache: &mut HashMap<(PathBuf, usize, usize), PathBuf>,
    attachments: &mut Vec<AttachmentSource>,
) -> Result<AttachmentSource> {
    let key = (resolved_path.clone(), spec.start, spec.end);
    if let Some(existing) = slice_cache.get(&key) {
        return Ok(AttachmentSource::temp_from_path(
            existing.clone(),
            Some("text/plain"),
        ));
    }
    let display_base = normalize_resolved_file_mention(workspace, spec.base, &resolved_path);
    if is_binary_file(&resolved_path) {
        return Err(ServiceError::invalid(format!(
            "cannot attach line range from binary file {display_base}"
        )));
    }
    let temp_dir = std::env::temp_dir().join(format!(
        "volvoxcode-slice-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&temp_dir).map_err(ServiceError::storage)?;
    let filename = sliced_temp_filename(&resolved_path, spec.start, spec.end);
    let out_path = temp_dir.join(filename);
    let cleanup = || {
        let _ = std::fs::remove_file(&out_path);
        let _ = std::fs::remove_dir(&temp_dir);
    };
    let out_file = match std::fs::File::create(&out_path) {
        Ok(f) => f,
        Err(e) => {
            cleanup();
            return Err(ServiceError::storage(e));
        }
    };
    let mut writer = std::io::BufWriter::new(out_file);
    let write_res = write_file_line_range(
        &display_base,
        &resolved_path,
        spec.start,
        spec.end,
        &mut writer,
    );
    drop(writer);
    if let Err(e) = write_res {
        cleanup();
        return Err(e);
    }
    slice_cache.insert(key, out_path.clone());
    let temp = AttachmentSource::temp_from_path(out_path, Some("text/plain"));
    if !attachments.iter().any(|a| a.path() == temp.path()) {
        attachments.push(temp.clone());
    }
    Ok(temp)
}

enum MentionResolution {
    Source {
        source: AttachmentSource,
        sliced: bool,
    },
    Error {
        err: ServiceError,
        /// True for errors that should warn even in bare `@target` mentions
        /// (virtual mentions or line-range errors against an existing base file).
        warn_if_bare: bool,
        /// True when a syntactic `:START-END` / `:LINE` suffix was handled (suppresses glob fallback).
        had_line_range: bool,
    },
    LimitExceeded(ServiceError),
}

fn resolve_mention_target(
    workspace: &Path,
    path: &str,
    git_cache: &mut HashMap<GitPatchTarget, PathBuf>,
    slice_cache: &mut HashMap<(PathBuf, usize, usize), PathBuf>,
    attachments: &mut Vec<AttachmentSource>,
    warnings: &mut Vec<String>,
) -> MentionResolution {
    if let Some(spec) = path.strip_prefix("git:") {
        return match resolve_git_mention(workspace, spec, git_cache, attachments, warnings) {
            Ok(source) => MentionResolution::Source {
                source,
                sliced: false,
            },
            Err(err) => MentionResolution::Error {
                err,
                warn_if_bare: true,
                had_line_range: false,
            },
        };
    }
    if let Some(spec) = path.strip_prefix("thoughts:") {
        return match resolve_thoughts_mention(spec, attachments) {
            Ok(source) => MentionResolution::Source {
                source,
                sliced: false,
            },
            Err(err) => MentionResolution::Error {
                err,
                warn_if_bare: true,
                had_line_range: false,
            },
        };
    }
    if let Some(range_res) = split_line_range_suffix(path) {
        // Prefer an existing literal file whose name literally contains `:START-END` / `:LINE`.
        if std::fs::symlink_metadata(local_candidate_path(workspace, path)).is_ok() {
            return match file(workspace, Path::new(path)) {
                Ok(p) => MentionResolution::Source {
                    source: AttachmentSource::LocalFile(p),
                    sliced: false,
                },
                Err(err) => MentionResolution::Error {
                    err,
                    warn_if_bare: false,
                    had_line_range: true,
                },
            };
        }
        let spec = match range_res {
            Ok(spec) => spec,
            Err(err) => {
                // Only warn on bare `@...` when the base file exists, so prose like `@time:10` stays silent.
                let base = path.rsplit_once(':').map(|(b, _)| b).unwrap_or("");
                let base_exists = !base.is_empty() && local_candidate_path(workspace, base).is_file();
                return MentionResolution::Error {
                    err,
                    warn_if_bare: base_exists,
                    had_line_range: true,
                };
            }
        };
        let base_exists = local_candidate_path(workspace, spec.base).is_file();
        let resolved_base = match file(workspace, Path::new(spec.base)) {
            Ok(p) => p,
            Err(err) => {
                return MentionResolution::Error {
                    err,
                    warn_if_bare: base_exists,
                    had_line_range: true,
                };
            }
        };
        let key = (resolved_base.clone(), spec.start, spec.end);
        if !slice_cache.contains_key(&key) && attachments.len() >= MAX_FILES {
            return MentionResolution::LimitExceeded(max_files_error());
        }
        return match resolve_sliced_file_mention(
            workspace,
            resolved_base,
            spec,
            slice_cache,
            attachments,
        ) {
            Ok(source) => MentionResolution::Source {
                source,
                sliced: true,
            },
            Err(err) => MentionResolution::Error {
                err,
                warn_if_bare: base_exists,
                had_line_range: true,
            },
        };
    }
    match file(workspace, Path::new(path)) {
        Ok(p) => MentionResolution::Source {
            source: AttachmentSource::LocalFile(p),
            sliced: false,
        },
        Err(err) => MentionResolution::Error {
            err,
            warn_if_bare: false,
            had_line_range: false,
        },
    }
}

fn push_remote_attachment(
    raw: &str,
    text: &str,
    attachments: &mut Vec<AttachmentSource>,
    slot_nonce: &mut Option<String>,
    next_slot: &mut usize,
) -> Result<String> {
    let (url, suggested_name) = validate_remote_url_mention(raw)
        .map_err(|e| ServiceError::invalid(format!("invalid URL attachment '{raw}': {e}")))?;
    if let Some(AttachmentSource::RemoteUrl { token, .. }) = attachments.iter().find(
        |a| matches!(a, AttachmentSource::RemoteUrl { url: existing, .. } if existing == &url),
    ) {
        return Ok(token.clone());
    }
    let nonce = slot_nonce.get_or_insert_with(|| alloc_slot_nonce(text));
    let slot = *next_slot;
    *next_slot += 1;
    let token = format!("{nonce}{slot}__");
    add_attachment(
        attachments,
        AttachmentSource::RemoteUrl {
            url,
            suggested_name,
            slot,
            token: token.clone(),
        },
    )?;
    Ok(token)
}

fn prepare_internal(
    text: &str,
    workspace: &Path,
    explicit: &[PathBuf],
    literals: &[Range<usize>],
    attachments: &mut Vec<AttachmentSource>,
) -> Result<PreparedBody> {
    let literal_index_at =
        |position: usize| literals.iter().position(|range| range.contains(&position));
    let is_literal = |position: usize| literal_index_at(position).is_some();
    let mut warnings = Vec::new();
    let mut resolved_mentions = Vec::new();
    for path in explicit {
        add_attachment(
            attachments,
            AttachmentSource::LocalFile(file(workspace, path)?),
        )?;
    }
    let mut output = String::new();
    let mut display_text = String::new();
    let mut display_edits: Vec<(Range<usize>, usize)> = Vec::new();
    let mut promotions = Vec::new();
    let mut outer_fenced = None;
    let mut active_paste: Option<usize> = None;
    let mut paste_fenced = None;
    let mut line_offset = 0;
    let mut git_cache = HashMap::new();
    let mut slice_cache = HashMap::new();
    let mut slot_nonce: Option<String> = None;
    let mut next_slot = 0usize;
    for line in text.split_inclusive('\n') {
        let offset = line_offset;
        line_offset += line.len();
        let trimmed = line.trim_start();
        let marker_start = offset + line.len() - trimmed.len();
        if !(marker_start..marker_start + 3).any(is_literal)
            && crate::tools::codec::toggle_fence(trimmed, &mut outer_fenced)
        {
            output.push_str(line);
            display_text.push_str(line);
            continue;
        }
        if outer_fenced.is_some() {
            output.push_str(line);
            display_text.push_str(line);
            continue;
        }
        let mut pos = 0;
        if let Some(p_idx) = literal_index_at(marker_start) {
            if (marker_start..marker_start + 3).all(|p| literal_index_at(p) == Some(p_idx)) {
                if active_paste != Some(p_idx) {
                    active_paste = Some(p_idx);
                    paste_fenced = None;
                }
                if crate::tools::codec::toggle_fence(trimmed, &mut paste_fenced) {
                    let paste_end_in_line =
                        literals[p_idx].end.saturating_sub(offset).min(line.len());
                    output.push_str(&line[..paste_end_in_line]);
                    display_text.push_str(&line[..paste_end_in_line]);
                    pos = paste_end_in_line;
                    if pos >= line.len() {
                        continue;
                    }
                }
            }
        }
        let mut outer_inline = false;
        let mut paste_inline = false;
        while pos < line.len() {
            let abs_pos = offset + pos;
            let cur_paste = literal_index_at(abs_pos);
            if cur_paste != active_paste {
                active_paste = cur_paste;
                paste_fenced = None;
                paste_inline = false;
            }
            let c = line[pos..].chars().next().unwrap();
            let in_paste = cur_paste.is_some();
            if in_paste && paste_fenced.is_some() {
                output.push(c);
                display_text.push(c);
                pos += c.len_utf8();
                continue;
            }
            if c == '`' {
                if in_paste {
                    paste_inline = !paste_inline;
                } else {
                    outer_inline = !outer_inline;
                }
                output.push(c);
                display_text.push(c);
                pos += 1;
                continue;
            }
            let in_inline = if in_paste { paste_inline } else { outer_inline };
            if in_inline || c != '@' {
                output.push(c);
                display_text.push(c);
                pos += c.len_utf8();
                continue;
            }
            let before = line[..pos].chars().next_back();
            // Escaped bracketed mention: `@@[...]` -> literal `@[...]` in both typed and pasted text.
            if line[pos..].starts_with("@@[") && is_bracketed_mention_boundary(before) {
                output.push('@');
                display_text.push('@');
                display_edits.push((offset + pos..offset + pos + 2, 1));
                pos += 2;
                continue;
            }
            // Escaped bare mention: `@@...` in typed text only.
            if !in_paste && line[pos..].starts_with("@@") && is_mention_boundary(before) {
                output.push('@');
                display_text.push('@');
                display_edits.push((offset + pos..offset + pos + 2, 1));
                pos += 2;
                continue;
            }
            // Canonical bracketed mention: `@[...]` (both typed and pasted).
            if line[pos..].starts_with("@[") && is_bracketed_mention_boundary(before) {
                match parse_bracketed_mention(&line[pos..]) {
                    Ok(Some((path, end_rel))) => {
                        let raw_mention = &line[pos..pos + end_rel];
                        if path.is_empty() {
                            output.push_str(raw_mention);
                            display_text.push_str(raw_mention);
                            pos += end_rel;
                            continue;
                        }
                        if is_http_url_mention(path) {
                            let token = push_remote_attachment(
                                path,
                                text,
                                attachments,
                                &mut slot_nonce,
                                &mut next_slot,
                            )?;
                            output.push_str(&token);
                            display_text.push_str(raw_mention);
                            pos += end_rel;
                            continue;
                        }
                        let is_virtual_mention =
                            path.starts_with("git:") || path.starts_with("thoughts:");
                        match resolve_mention_target(
                            workspace,
                            path,
                            &mut git_cache,
                            &mut slice_cache,
                            attachments,
                            &mut warnings,
                        ) {
                            MentionResolution::Source { source, sliced } => {
                                let resolved_path = source
                                    .path()
                                    .expect("local/virtual mention has path")
                                    .to_path_buf();
                                output.push_str(&format!(
                                    "[Attached file: {}]",
                                    resolved_path
                                        .file_name()
                                        .unwrap_or_default()
                                        .to_string_lossy()
                                ));
                                display_text.push_str(raw_mention);
                                add_attachment(attachments, source)?;
                                if !sliced {
                                    let mention_display = if is_virtual_mention {
                                        path.to_owned()
                                    } else {
                                        normalize_resolved_file_mention(
                                            workspace,
                                            path,
                                            &resolved_path,
                                        )
                                    };
                                    resolved_mentions.push(mention_display);
                                }
                            }
                            MentionResolution::Error {
                                had_line_range: false,
                                ..
                            } if !is_virtual_mention && is_glob_pattern(path) => {
                                let glob_res = resolve_glob_files(workspace, path);
                                if glob_res.total_matched == 0 {
                                    if !in_paste {
                                        if glob_res.skipped > 0 {
                                            push_warning(
                                                &mut warnings,
                                                format!(
                                                    "skipped {} binary or oversized file(s) matching {path}",
                                                    glob_res.skipped
                                                ),
                                            );
                                        }
                                        push_warning(
                                            &mut warnings,
                                            format!(
                                                "no files matched {path}; keeping {raw_mention} as prompt text"
                                            ),
                                        );
                                    }
                                    output.push_str(raw_mention);
                                    display_text.push_str(raw_mention);
                                } else if glob_res.total_matched > MAX_FILES {
                                    if !in_paste {
                                        push_warning(
                                            &mut warnings,
                                            format!(
                                                "{path} matched {} files (limit {MAX_FILES}); keeping {raw_mention} as prompt text",
                                                glob_res.total_matched
                                            ),
                                        );
                                    }
                                    output.push_str(raw_mention);
                                    display_text.push_str(raw_mention);
                                } else {
                                    let new_count = glob_res
                                        .files
                                        .iter()
                                        .filter(|p| {
                                            !attachments
                                                .iter()
                                                .any(|a| a.path() == Some(p.as_path()))
                                        })
                                        .count();
                                    let remaining = MAX_FILES.saturating_sub(attachments.len());
                                    if new_count > remaining {
                                        if !in_paste {
                                            push_warning(
                                                &mut warnings,
                                                format!(
                                                    "{path} matched {new_count} new files (only {remaining} attachment slots left out of {MAX_FILES}); keeping {raw_mention} as prompt text"
                                                ),
                                            );
                                        }
                                        output.push_str(raw_mention);
                                        display_text.push_str(raw_mention);
                                    } else {
                                        if !in_paste && glob_res.skipped > 0 {
                                            push_warning(
                                                &mut warnings,
                                                format!(
                                                    "skipped {} binary or oversized file(s) matching {path}",
                                                    glob_res.skipped
                                                ),
                                            );
                                        }
                                        let mut tags = Vec::with_capacity(glob_res.files.len());
                                        for resolved_path in glob_res.files {
                                            tags.push(format!(
                                                "[Attached file: {}]",
                                                resolved_path
                                                    .file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                            ));
                                            add_attachment(
                                                attachments,
                                                AttachmentSource::LocalFile(resolved_path),
                                            )?;
                                        }
                                        output.push_str(&tags.join(" "));
                                        display_text.push_str(raw_mention);
                                    }
                                }
                            }
                            MentionResolution::Error { err: e, .. } => {
                                if !in_paste {
                                    push_warning(
                                        &mut warnings,
                                        format!("{e}; keeping {raw_mention} as prompt text"),
                                    );
                                }
                                output.push_str(raw_mention);
                                display_text.push_str(raw_mention);
                            }
                            MentionResolution::LimitExceeded(e) => return Err(e),
                        }
                        pos += end_rel;
                        continue;
                    }
                    Ok(None) => unreachable!("starts with @["),
                    Err(msg) => {
                        if !in_paste {
                            push_warning(&mut warnings, format!("{msg}; keeping literal @ text"));
                        }
                        output.push('@');
                        display_text.push('@');
                        pos += 1;
                        continue;
                    }
                }
            }
            // Bare `@target` in directly typed text: attach if it exists and promote to `@[target]`.
            if !in_paste && is_mention_boundary(before) {
                let mut end_rel = line[pos + 1..]
                    .find(char::is_whitespace)
                    .map(|n| 1 + n)
                    .unwrap_or(line.len() - pos);
                let mut pasted_file_override: Option<PathBuf> = None;
                // If the user typed `@` and immediately pasted a single-line file path containing
                // spaces (e.g. `@` + paste `my notes.md`), resolve the whole pasted path if it exists.
                if let Some(p_idx) = literal_index_at(offset + pos + 1) {
                    let paste_range = &literals[p_idx];
                    if paste_range.start == offset + pos + 1
                        && paste_range.end <= offset + line.len()
                    {
                        let paste_end_rel = paste_range.end - offset - pos;
                        let candidate = &line[pos + 1..pos + paste_end_rel];
                        let next_is_boundary = line[pos + paste_end_rel..]
                            .chars()
                            .next()
                            .is_none_or(char::is_whitespace);
                        if paste_end_rel > end_rel
                            && next_is_boundary
                            && !candidate.contains(['\n', '\r'])
                            && !candidate.starts_with("git:")
                            && !candidate.starts_with("thoughts:")
                            && !is_http_url_mention(candidate)
                        {
                            if let Ok(resolved_path) = file(workspace, Path::new(candidate)) {
                                end_rel = paste_end_rel;
                                pasted_file_override = Some(resolved_path);
                            }
                        }
                    }
                }
                let path = &line[pos + 1..pos + end_rel];
                if path.is_empty() {
                    output.push('@');
                    display_text.push('@');
                    pos += 1;
                    continue;
                }
                let raw_mention = &line[pos..pos + end_rel];
                if is_http_url_mention(path) {
                    let token = push_remote_attachment(
                        path,
                        text,
                        attachments,
                        &mut slot_nonce,
                        &mut next_slot,
                    )?;
                    output.push_str(&token);
                    display_text.push_str(&format!("@[{path}]"));
                    promotions.push(offset + pos..offset + pos + end_rel);
                    display_edits.push((offset + pos..offset + pos + end_rel, end_rel + 2));
                    pos += end_rel;
                    continue;
                }
                let is_virtual_mention = path.starts_with("git:") || path.starts_with("thoughts:");
                let resolved = match pasted_file_override {
                    Some(resolved_path) => MentionResolution::Source {
                        source: AttachmentSource::LocalFile(resolved_path),
                        sliced: false,
                    },
                    None => resolve_mention_target(
                        workspace,
                        path,
                        &mut git_cache,
                        &mut slice_cache,
                        attachments,
                        &mut warnings,
                    ),
                };
                match resolved {
                    MentionResolution::Source { source, sliced } => {
                        let resolved_path = source
                            .path()
                            .expect("local/virtual mention has path")
                            .to_path_buf();
                        output.push_str(&format!(
                            "[Attached file: {}]",
                            resolved_path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        ));
                        display_text.push_str(&format!("@[{path}]"));
                        promotions.push(offset + pos..offset + pos + end_rel);
                        display_edits.push((offset + pos..offset + pos + end_rel, end_rel + 2));
                        add_attachment(attachments, source)?;
                        if !sliced {
                            let mention_display = if is_virtual_mention {
                                path.to_owned()
                            } else {
                                normalize_resolved_file_mention(workspace, path, &resolved_path)
                            };
                            resolved_mentions.push(mention_display);
                        }
                    }
                    MentionResolution::Error {
                        err: e,
                        warn_if_bare,
                        ..
                    } => {
                        if warn_if_bare {
                            push_warning(
                                &mut warnings,
                                format!("{e}; keeping {raw_mention} as prompt text"),
                            );
                        }
                        output.push_str(raw_mention);
                        display_text.push_str(raw_mention);
                    }
                    MentionResolution::LimitExceeded(e) => return Err(e),
                }
                pos += end_rel;
                continue;
            }
            output.push(c);
            display_text.push(c);
            pos += c.len_utf8();
        }
    }
    let display_literals = shift_ranges(literals, &display_edits, display_text.len());
    Ok(PreparedBody {
        text: output,
        display_text,
        display_literals,
        promotions,
        warnings,
        resolved_mentions,
    })
}

fn resolve_thoughts_mention(
    spec: &str,
    attachments: &mut Vec<AttachmentSource>,
) -> Result<AttachmentSource> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err(ServiceError::invalid(
            "missing thought target after thoughts: (try @thoughts:last or @thoughts:<id>)",
        ));
    }
    let store = crate::store::Store::open(&crate::cli::root())?;
    let detail = if spec.eq_ignore_ascii_case("last") {
        let (items, _) = store.list_thoughts(&crate::domain::ListThoughtsFilter {
            limit: 1,
            ..Default::default()
        })?;
        let first = items
            .first()
            .ok_or_else(|| ServiceError::invalid("no stored thoughts found"))?;
        store.get_thought(&first.id)?
    } else if let Ok(d) = store.get_thought(spec) {
        d
    } else {
        let (items, _) = store.list_thoughts(&crate::domain::ListThoughtsFilter {
            conversation_id: Some(spec.to_owned()),
            limit: 1,
            ..Default::default()
        })?;
        let first = items
            .first()
            .ok_or_else(|| ServiceError::invalid(format!("thought '{spec}' not found")))?;
        store.get_thought(&first.id)?
    };

    let s = &detail.summary;
    let mut md = String::new();
    md.push_str(&format!(
        "# Thought Record (`{}`)\n\n- **Model**: {} ({})\n- **Conversation**: `{}` · **Step**: {}\n- **Status**: {}\n- **Timing**: thinking {}ms / answer {}ms / tools {}ms\n- **Tokens**: reasoning={}, out={}\n\n",
        s.id,
        s.model,
        s.provider,
        s.conversation_id,
        s.step,
        s.status.as_str(),
        s.timing.thinking_ms,
        s.timing.answer_ms,
        s.timing.tools_ms,
        s.reasoning_tokens.unwrap_or(0),
        s.output_tokens.unwrap_or(0),
    ));
    match s.status {
        crate::domain::ThoughtStatus::TempStatsOnly => {
            md.push_str(
                "> Recorded in `/temp` mode: quantitative stats only (raw CoT is never persisted).\n",
            );
        }
        crate::domain::ThoughtStatus::Pruned => {
            md.push_str(
                "> Raw CoT text was pruned per retention policy; only quantitative stats remain.\n",
            );
        }
        crate::domain::ThoughtStatus::HiddenByProvider => {
            md.push_str("> Provider did not expose raw CoT text.\n");
        }
        crate::domain::ThoughtStatus::Available => {
            for (idx, block) in detail.blocks.iter().enumerate() {
                match block {
                    crate::domain::ThoughtBlock::Plain { text, .. } => {
                        md.push_str(&format!("## Block {} (plain)\n\n{}\n\n", idx + 1, text));
                    }
                    crate::domain::ThoughtBlock::Redacted { data } => {
                        md.push_str(&format!(
                            "## Block {} (redacted)\n\n> Encrypted provider payload ({} bytes; omitted from mention).\n\n",
                            idx + 1,
                            data.len()
                        ));
                    }
                }
            }
        }
    }

    let temp_dir = std::env::temp_dir().join(format!(
        "volvoxcode-thought-{}",
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::create_dir_all(&temp_dir).map_err(ServiceError::storage)?;
    let filename = format!("thought-{}.md", s.id.chars().take(12).collect::<String>());
    let out_path = temp_dir.join(filename);
    std::fs::write(&out_path, md.as_bytes()).map_err(ServiceError::storage)?;
    let temp = AttachmentSource::temp_from_path(out_path, Some("text/plain"));
    attachments.push(temp.clone());
    Ok(temp)
}

fn max_files_error() -> ServiceError {
    ServiceError::invalid(format!(
        "at most {MAX_FILES} attachments per conversation; start /new to attach a different set"
    ))
}

fn add_attachment(attachments: &mut Vec<AttachmentSource>, source: AttachmentSource) -> Result<()> {
    let duplicate = match &source {
        AttachmentSource::LocalFile(path) | AttachmentSource::TempFile { path, .. } => {
            attachments.iter().any(|a| a.path() == Some(path.as_path()))
        }
        AttachmentSource::RemoteUrl { url, .. } => attachments.iter().any(
            |a| matches!(a, AttachmentSource::RemoteUrl { url: existing, .. } if existing == url),
        ),
    };
    if !duplicate {
        attachments.push(source);
    }
    if attachments.len() > MAX_FILES {
        return Err(max_files_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mentions_upload_without_inlining_and_support_spaces_unicode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("notes \u{2603}.txt"),
            "SECRET".repeat(10000),
        )
        .unwrap();
        let p = prepare("Read @[notes \u{2603}.txt]", dir.path(), &[]).unwrap();
        assert_eq!(p.attachments.len(), 1);
        assert!(p.text.len() < 150);
        assert!(!p.text.contains("SECRET"));
        assert_eq!(p.display_text, "Read @[notes \u{2603}.txt]");
        assert!(p.promotions.is_empty());
    }
    #[test]
    fn examples_emails_and_escaped_mentions_are_literal() {
        let text = "mail me@host.test @@literal `@code`\n```\n@no-file\n```\n";
        let p = prepare(text, Path::new("/tmp"), &[]).unwrap();
        assert!(p.attachments.is_empty());
        assert!(p.text.contains("@literal"));
        assert!(p.text.contains("@no-file"));
    }
    #[test]
    fn missing_files_directories_and_unclosed_brackets_warn_and_keep_literal_text() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "file").unwrap();

        let missing = prepare("@[missing]", dir.path(), &[]).unwrap();
        assert!(missing.attachments.is_empty());
        assert_eq!(missing.text, "@[missing]");
        assert_eq!(missing.display_text, "@[missing]");
        assert_eq!(missing.warnings.len(), 1);
        assert!(missing.warnings[0].contains("cannot attach"));
        assert!(missing.warnings[0].contains("keeping @[missing] as prompt text"));

        let directory = prepare("@[.]", dir.path(), &[]).unwrap();
        assert!(directory.attachments.is_empty());
        assert_eq!(directory.text, "@[.]");
        assert_eq!(directory.warnings.len(), 1);
        assert!(directory.warnings[0].contains("regular files"));
        assert!(directory.warnings[0].contains("keeping @[.] as prompt text"));

        let unclosed = prepare("@[unclosed path", dir.path(), &[]).unwrap();
        assert!(unclosed.attachments.is_empty());
        assert_eq!(unclosed.text, "@[unclosed path");
        assert_eq!(unclosed.warnings.len(), 1);
        assert!(unclosed.warnings[0].contains("unclosed bracketed attachment path"));

        let empty = prepare("@[]", dir.path(), &[]).unwrap();
        assert!(empty.attachments.is_empty());
        assert_eq!(empty.text, "@[]");
        assert!(empty.warnings.is_empty());

        let repeated = prepare("@[missing] and @[missing]", dir.path(), &[]).unwrap();
        assert!(repeated.attachments.is_empty());
        assert_eq!(repeated.text, "@[missing] and @[missing]");
        assert_eq!(repeated.warnings.len(), 1);

        let mixed = prepare("Read @[real.txt] and @[missing]", dir.path(), &[]).unwrap();
        assert_eq!(mixed.attachments.len(), 1);
        assert_eq!(mixed.text, "Read [Attached file: real.txt] and @[missing]");
        assert_eq!(mixed.warnings.len(), 1);

        let huge_path = dir.path().join("huge.bin");
        std::fs::File::create(&huge_path)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let oversized = prepare("Inspect @[huge.bin]", dir.path(), &[]).unwrap();
        assert!(oversized.attachments.is_empty());
        assert_eq!(oversized.text, "Inspect @[huge.bin]");
        assert_eq!(oversized.warnings.len(), 1);
        assert!(oversized.warnings[0].contains("100 MiB"));
        assert!(oversized.warnings[0].contains("keeping @[huge.bin] as prompt text"));

        assert!(prepare("hi", dir.path(), &[PathBuf::from("missing")]).is_err());
        assert!(prepare("hi", dir.path(), &[PathBuf::from("huge.bin")]).is_err());
    }
    #[test]
    fn bracketed_mentions_support_nested_brackets_boundaries_punctuation_and_korean_particles() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "ok").unwrap();
        std::fs::create_dir_all(dir.path().join("app/users/[id]")).unwrap();
        std::fs::write(
            dir.path().join("app/users/[id]/page.tsx"),
            "export default 1;",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("routes/[[lang]]")).unwrap();
        std::fs::write(dir.path().join("routes/[[lang]]/+page.svelte"), "<p/>").unwrap();

        let nested = prepare(
            "Check @[app/users/[id]/page.tsx] and @[routes/[[lang]]/+page.svelte]",
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(nested.attachments.len(), 2);
        assert_eq!(
            nested.text,
            "Check [Attached file: page.tsx] and [Attached file: +page.svelte]"
        );

        let bounded = prepare(
            "@[real.txt]를 분석해줘 (@[real.txt]) \"@[real.txt]\" @[real.txt], foo@[real.txt]",
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(bounded.attachments.len(), 1);
        assert_eq!(
            bounded.text,
            "[Attached file: real.txt]를 분석해줘 ([Attached file: real.txt]) \"[Attached file: real.txt]\" [Attached file: real.txt], foo@[real.txt]"
        );
        assert!(bounded.warnings.is_empty());
    }
    #[test]
    fn escaped_bracketed_mentions_and_legacy_quotes_are_literal() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "ok").unwrap();

        let escaped = prepare("See @@[real.txt] here", dir.path(), &[]).unwrap();
        assert!(escaped.attachments.is_empty());
        assert_eq!(escaped.text, "See @[real.txt] here");
        assert_eq!(escaped.display_text, "See @[real.txt] here");
        assert!(escaped.promotions.is_empty());
        assert!(escaped.warnings.is_empty());

        // Legacy quoted syntax is no longer supported.
        let legacy = prepare("Read @\"real.txt\" and @'real.txt'", dir.path(), &[]).unwrap();
        assert!(legacy.attachments.is_empty());
        assert_eq!(legacy.text, "Read @\"real.txt\" and @'real.txt'");
        assert!(legacy.warnings.is_empty());
    }
    #[test]
    fn bare_typed_mentions_promote_when_existing_and_stay_silent_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "ok").unwrap();

        let ok = prepare("@real.txt please", dir.path(), &[]).unwrap();
        assert_eq!(ok.attachments.len(), 1);
        assert_eq!(ok.text, "[Attached file: real.txt] please");
        assert_eq!(ok.display_text, "@[real.txt] please");
        assert_eq!(ok.promotions, vec![0..9]);
        assert!(ok.warnings.is_empty());

        let silent = prepare(
            "@missing.txt and @username and foo@real.txt and (@real.txt)",
            dir.path(),
            &[],
        )
        .unwrap();
        assert!(silent.attachments.is_empty());
        assert_eq!(
            silent.text,
            "@missing.txt and @username and foo@real.txt and (@real.txt)"
        );
        assert!(silent.promotions.is_empty());
        assert!(silent.warnings.is_empty());

        // Virtual mentions (`git:`, `thoughts:`) still warn when failing.
        let bad_virtual = prepare("@git:nope and @thoughts:nope", dir.path(), &[]).unwrap();
        assert!(bad_virtual.attachments.is_empty());
        assert_eq!(bad_virtual.warnings.len(), 2);
    }
    #[test]
    fn pasted_bracketed_mentions_attach_while_bare_and_code_literals_stay_silent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "file").unwrap();

        let pasted = "Use @[real.txt], ignore @real.txt, ignore @[a, b], ignore ` @[real.txt] ` and\n```\n@[real.txt]\n```\n";
        let literal = 0..pasted.len();
        let prepared =
            prepare_with_literals(pasted, dir.path(), &[], std::slice::from_ref(&literal)).unwrap();
        assert_eq!(prepared.attachments.len(), 1);
        assert!(prepared.warnings.is_empty());
        assert_eq!(
            prepared.text,
            "Use [Attached file: real.txt], ignore @real.txt, ignore @[a, b], ignore ` @[real.txt] ` and\n```\n@[real.txt]\n```\n"
        );
        assert_eq!(prepared.display_text, pasted);
        assert!(prepared.promotions.is_empty());
    }
    #[test]
    fn find_bracketed_mention_spans_skips_escaped_and_code_blocks() {
        let text =
            "A @[a.txt] @@[b.txt] `@[c.txt]` @[app/[id]/p.tsx] @[]\n```\n@[d.txt]\n```\n(@[e.txt])";
        let spans = find_bracketed_mention_spans(text);
        let slices: Vec<&str> = spans.into_iter().map(|r| &text[r]).collect();
        assert_eq!(slices, vec!["@[a.txt]", "@[app/[id]/p.tsx]", "@[e.txt]"]);
    }
    #[test]
    fn pasted_mentions_stay_exact_while_typed_mentions_attach() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "file").unwrap();
        let pasted = "@missing @@literal\n@another\n";
        let text = format!("Read @real.txt\n{pasted}then @real.txt");
        let start = text.find(pasted).unwrap();
        let literal = start..start + pasted.len();
        let prepared =
            prepare_with_literals(&text, dir.path(), &[], std::slice::from_ref(&literal)).unwrap();
        assert_eq!(prepared.attachments.len(), 1);
        assert_eq!(
            prepared.text,
            format!("Read [Attached file: real.txt]\n{pasted}then [Attached file: real.txt]")
        );
        assert_eq!(
            prepared.display_text,
            format!("Read @[real.txt]\n{pasted}then @[real.txt]")
        );
        assert_eq!(prepared.promotions.len(), 2);
    }
    #[test]
    fn pasted_markdown_does_not_disable_subsequent_typed_attachments() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "file").unwrap();
        for pasted in ["```\nexample\n", "~~~\nexample\n", "`snippet "] {
            let text = format!("{pasted}@[real.txt]");
            let literal = 0..pasted.len();
            let prepared =
                prepare_with_literals(&text, dir.path(), &[], std::slice::from_ref(&literal))
                    .unwrap();
            assert_eq!(prepared.attachments.len(), 1);
            assert_eq!(prepared.text, format!("{pasted}[Attached file: real.txt]"));
        }
    }
    #[test]
    fn git_diff_unstaged_and_staged_mentions_attach_patch_files() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("code.rs"), "fn main() {}\n").unwrap();
        run(&["add", "code.rs"]);
        run(&["commit", "-m", "init"]);

        // Modify unstaged
        std::fs::write(
            dir.path().join("code.rs"),
            "fn main() { println!(\"hello\"); }\n",
        )
        .unwrap();

        let unstaged = prepare("Review @git:diff please", dir.path(), &[]).unwrap();
        assert_eq!(unstaged.attachments.len(), 1);
        assert_eq!(
            unstaged.attachments.iter().filter(|a| a.is_temp()).count(),
            1
        );
        assert!(unstaged.attachments[0].is_temp());
        assert_eq!(
            unstaged.attachments[0].path().unwrap().file_name().unwrap(),
            "git-diff.patch"
        );
        assert_eq!(
            unstaged.text,
            "Review [Attached file: git-diff.patch] please"
        );
        let patch_content =
            std::fs::read_to_string(unstaged.attachments[0].path().unwrap()).unwrap();
        assert!(patch_content.contains("+fn main() { println!(\"hello\"); }"));

        // Cleanup deletes temp patch and its isolated folder
        assert!(unstaged.attachments[0].path().unwrap().exists());
        cleanup_temp_attachments(&unstaged.attachments);
        assert!(!unstaged.attachments[0].path().unwrap().exists());

        // Regular files are LocalFile and are never deleted by cleanup
        let normal = prepare("Read @code.rs", dir.path(), &[]).unwrap();
        assert_eq!(normal.attachments.len(), 1);
        assert!(normal.attachments.iter().all(|a| !a.is_temp()));
        cleanup_temp_attachments(&normal.attachments);
        assert!(dir.path().join("code.rs").exists());

        // Stage the change
        run(&["add", "code.rs"]);

        let staged = prepare("Commit @git:staged please", dir.path(), &[]).unwrap();
        assert_eq!(staged.attachments.len(), 1);
        assert_eq!(staged.attachments.iter().filter(|a| a.is_temp()).count(), 1);
        assert_eq!(
            staged.attachments[0].path().unwrap().file_name().unwrap(),
            "git-staged.patch"
        );
        assert_eq!(
            staged.text,
            "Commit [Attached file: git-staged.patch] please"
        );
        cleanup_temp_attachments(&staged.attachments);
        assert!(!staged.attachments[0].path().unwrap().exists());

        // Deduplication in same turn
        let duplicate = prepare("@git:staged and @git:staged", dir.path(), &[]).unwrap();
        assert_eq!(duplicate.attachments.len(), 1);
        assert_eq!(
            duplicate.text,
            "[Attached file: git-staged.patch] and [Attached file: git-staged.patch]"
        );
        cleanup_temp_attachments(&duplicate.attachments);
        assert!(!duplicate.attachments[0].path().unwrap().exists());
    }
    #[test]
    fn git_diff_cleans_up_temp_files_if_subsequent_mention_fails() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("code.rs"), "fn main() {}\n").unwrap();
        run(&["add", "code.rs"]);
        run(&["commit", "-m", "init"]);

        // Make an unstaged change so @git:diff would generate a patch
        std::fs::write(dir.path().join("code.rs"), "fn main() { 1; }\n").unwrap();

        // Missing bracketed file mention emits warning while keeping @git:diff attached
        let with_missing = prepare("Check @git:diff and @[missing.txt]", dir.path(), &[]).unwrap();
        assert_eq!(with_missing.attachments.len(), 1);
        assert_eq!(
            with_missing
                .attachments
                .iter()
                .filter(|a| a.is_temp())
                .count(),
            1
        );
        assert_eq!(
            with_missing.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap(),
            "git-diff.patch"
        );
        assert_eq!(
            with_missing.text,
            "Check [Attached file: git-diff.patch] and @[missing.txt]"
        );
        assert_eq!(with_missing.warnings.len(), 1);
        assert!(with_missing.warnings[0].contains("keeping @[missing.txt] as prompt text"));
        cleanup_temp_attachments(&with_missing.attachments);
        assert!(!with_missing.attachments[0].path().unwrap().exists());

        // Failing @git: mention also warns and keeps @git:nonexistent literal while keeping @git:diff attached
        let with_bad_git =
            prepare("Check @git:diff and @git:nonexistent", dir.path(), &[]).unwrap();
        assert_eq!(with_bad_git.attachments.len(), 1);
        assert_eq!(
            with_bad_git
                .attachments
                .iter()
                .filter(|a| a.is_temp())
                .count(),
            1
        );
        assert_eq!(
            with_bad_git.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap(),
            "git-diff.patch"
        );
        assert_eq!(
            with_bad_git.text,
            "Check [Attached file: git-diff.patch] and @git:nonexistent"
        );
        assert_eq!(with_bad_git.warnings.len(), 1);
        assert!(with_bad_git.warnings[0].contains("unknown git commit"));
        assert!(with_bad_git.warnings[0].contains("keeping @git:nonexistent as prompt text"));
        cleanup_temp_attachments(&with_bad_git.attachments);
        assert!(!with_bad_git.attachments[0].path().unwrap().exists());

        // Exceeding MAX_FILES after @git:diff errors cleanly and cleans up prior temp patch files
        let mut explicit = Vec::new();
        for i in 0..MAX_FILES {
            let p = dir.path().join(format!("limit_{i}.txt"));
            std::fs::write(&p, "x").unwrap();
            explicit.push(p);
        }
        let err = prepare("Check @git:diff", dir.path(), &explicit).unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));

        let mut recorded_temps = Vec::new();
        let err = prepare_internal(
            "Check @git:diff",
            dir.path(),
            &explicit,
            &[],
            &mut recorded_temps,
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));
        assert_eq!(recorded_temps.iter().filter(|a| a.is_temp()).count(), 1);
        let temp_path = recorded_temps
            .iter()
            .find(|a| a.is_temp())
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();
        assert!(temp_path.exists());
        cleanup_temp_attachments(&recorded_temps);
        assert!(!temp_path.exists());
        assert!(!temp_path.parent().unwrap().exists());
        assert!(explicit[0].exists());
    }
    #[test]
    fn cleanup_temp_attachments_safe_with_non_empty_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let file1 = dir.path().join("file1.txt");
        let file2 = dir.path().join("file2.txt");
        std::fs::write(&file1, "hello").unwrap();
        std::fs::write(&file2, "world").unwrap();
        cleanup_temp_attachments(&[AttachmentSource::TempFile {
            path: file1.clone(),
            name: "file1.txt".into(),
            mime: None,
            cleanup_dir: Some(dir.path().to_path_buf()),
        }]);
        assert!(!file1.exists());
        assert!(file2.exists());
        assert!(dir.path().exists());
    }
    #[test]
    fn git_diff_warns_on_empty_diff_and_non_git_repo_while_direct_helper_errors() {
        let dir = tempfile::tempdir().unwrap();
        // Non-git repo: direct helper errors, prompt prepare warns and keeps literal text
        let err = git_diff_file(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("not a git repository"));
        let non_git_prompt = prepare("@git:diff", dir.path(), &[]).unwrap();
        assert!(non_git_prompt.attachments.is_empty());
        assert!(non_git_prompt.attachments.iter().all(|a| !a.is_temp()));
        assert_eq!(non_git_prompt.text, "@git:diff");
        assert_eq!(non_git_prompt.warnings.len(), 1);
        assert!(non_git_prompt.warnings[0].contains("not a git repository"));
        assert!(non_git_prompt.warnings[0].contains("keeping @git:diff as prompt text"));

        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("file.txt"), "committed\n").unwrap();
        run(&["add", "file.txt"]);
        run(&["commit", "-m", "init"]);

        // Empty diffs: direct helpers error, prompt prepare warns and keeps literal text
        let err = git_diff_file(dir.path(), false).unwrap_err();
        assert!(err.to_string().contains("no unstaged git changes"));
        let clean_diff = prepare("@git:diff", dir.path(), &[]).unwrap();
        assert!(clean_diff.attachments.is_empty());
        assert_eq!(clean_diff.text, "@git:diff");
        assert_eq!(clean_diff.warnings.len(), 1);
        assert!(clean_diff.warnings[0].contains("no unstaged git changes"));

        let err = git_diff_file(dir.path(), true).unwrap_err();
        assert!(err.to_string().contains("no staged git changes"));
        let clean_staged = prepare("@git:staged", dir.path(), &[]).unwrap();
        assert!(clean_staged.attachments.is_empty());
        assert_eq!(clean_staged.text, "@git:staged");
        assert_eq!(clean_staged.warnings.len(), 1);
        assert!(clean_staged.warnings[0].contains("no staged git changes"));
    }

    #[cfg(feature = "tree-sitter")]
    #[test]
    fn git_diff_plus_and_staged_plus_expand_tree_sitter_ast_context_and_warn_on_unsupported_language(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);

        let rust_code = "\
fn helper() -> i32 {
    1
}

fn compute(a: i32, b: i32) -> i32 {
    let x = a;
    let y = b;
    x + y
}

fn other() -> i32 {
    3
}
";
        let css_code = "\
.container {
    margin: 0;
    padding: 10px;
}
";
        std::fs::write(dir.path().join("math.rs"), rust_code).unwrap();
        std::fs::write(dir.path().join("styles.css"), css_code).unwrap();
        run(&["add", "math.rs", "styles.css"]);
        run(&["commit", "-m", "init"]);

        // Modify unstaged
        let rust_mod = rust_code.replace("x + y", "x * 2 + y");
        let css_mod = css_code.replace("padding: 10px;", "padding: 20px;");
        std::fs::write(dir.path().join("math.rs"), rust_mod).unwrap();
        std::fs::write(dir.path().join("styles.css"), css_mod).unwrap();

        let unstaged = prepare("Review @git:diff+ please", dir.path(), &[]).unwrap();
        assert_eq!(unstaged.attachments.len(), 1);
        assert_eq!(
            unstaged.attachments.iter().filter(|a| a.is_temp()).count(),
            1
        );
        assert!(unstaged.attachments[0].is_temp());
        assert_eq!(
            unstaged.attachments[0].path().unwrap().file_name().unwrap(),
            "git-diff+.patch"
        );
        assert_eq!(
            unstaged.text,
            "Review [Attached file: git-diff+.patch] please"
        );

        let patch_content =
            std::fs::read_to_string(unstaged.attachments[0].path().unwrap()).unwrap();
        // Supported Rust file expanded to include enclosing function `fn compute`
        assert!(patch_content.contains("fn compute(a: i32, b: i32) -> i32 {"));
        assert!(patch_content.contains("+    x * 2 + y"));
        // Unsupported CSS file included via git diff -W fallback
        assert!(patch_content.contains(".container {"));
        assert!(patch_content.contains("+    padding: 20px;"));
        // Warning logged for the unsupported language file
        assert!(unstaged
            .warnings
            .iter()
            .any(|w| w
                .contains("unsupported language for 'styles.css'; falling back to git diff -W")));

        cleanup_temp_attachments(&unstaged.attachments);
        assert!(!unstaged.attachments[0].path().unwrap().exists());

        // Stage the changes and test @git:staged+
        run(&["add", "math.rs", "styles.css"]);
        let staged = prepare("Commit @git:staged+ please", dir.path(), &[]).unwrap();
        assert_eq!(staged.attachments.len(), 1);
        assert_eq!(staged.attachments.iter().filter(|a| a.is_temp()).count(), 1);
        assert_eq!(
            staged.attachments[0].path().unwrap().file_name().unwrap(),
            "git-staged+.patch"
        );
        assert_eq!(
            staged.text,
            "Commit [Attached file: git-staged+.patch] please"
        );
        let staged_patch = std::fs::read_to_string(staged.attachments[0].path().unwrap()).unwrap();
        assert!(staged_patch.contains("fn compute(a: i32, b: i32) -> i32 {"));
        assert!(staged_patch.contains("+    x * 2 + y"));
        assert!(staged_patch.contains("+    padding: 20px;"));
        assert!(staged
            .warnings
            .iter()
            .any(|w| w
                .contains("unsupported language for 'styles.css'; falling back to git diff -W")));
        cleanup_temp_attachments(&staged.attachments);
        assert!(!staged.attachments[0].path().unwrap().exists());

        // Deduplication in same turn
        let duplicate = prepare("@git:staged+ and @git:staged+", dir.path(), &[]).unwrap();
        assert_eq!(duplicate.attachments.len(), 1);
        assert_eq!(
            duplicate.text,
            "[Attached file: git-staged+.patch] and [Attached file: git-staged+.patch]"
        );
        cleanup_temp_attachments(&duplicate.attachments);
        assert!(!duplicate.attachments[0].path().unwrap().exists());

        // Non-git repository test
        let non_git = tempfile::tempdir().unwrap();
        let non_git_prompt = prepare("@git:diff+", non_git.path(), &[]).unwrap();
        assert!(non_git_prompt.attachments.is_empty());
        assert_eq!(non_git_prompt.text, "@git:diff+");
        assert!(non_git_prompt.warnings[0].contains("not a git repository"));
        assert!(non_git_prompt.warnings[0].contains("keeping @git:diff+ as prompt text"));

        // Clean repository test
        run(&["commit", "-m", "update"]);
        let clean = prepare("@git:diff+", dir.path(), &[]).unwrap();
        assert!(clean.attachments.is_empty());
        assert_eq!(clean.text, "@git:diff+");
        assert!(clean.warnings[0].contains("no unstaged git changes"));
        assert!(clean.warnings[0].contains("keeping @git:diff+ as prompt text"));
    }

    #[cfg(feature = "tree-sitter")]
    #[test]
    fn git_commit_plus_expands_tree_sitter_ast_context_and_warns_on_unsupported_language() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);

        let rust_code = "\
fn helper() -> i32 {
    1
}

fn compute(a: i32, b: i32) -> i32 {
    let x = a;
    let y = b;
    x + y
}

fn other() -> i32 {
    3
}
";
        let css_code = "\
.container {
    margin: 0;
    padding: 10px;
}
";
        std::fs::write(dir.path().join("math.rs"), rust_code).unwrap();
        std::fs::write(dir.path().join("styles.css"), css_code).unwrap();
        run(&["add", "math.rs", "styles.css"]);
        run(&["commit", "-m", "init"]);

        // Commit modifications
        let rust_mod = rust_code.replace("x + y", "x * 2 + y");
        let css_mod = css_code.replace("padding: 10px;", "padding: 20px;");
        std::fs::write(dir.path().join("math.rs"), rust_mod).unwrap();
        std::fs::write(dir.path().join("styles.css"), css_mod).unwrap();
        run(&["add", "math.rs", "styles.css"]);
        run(&["commit", "-m", "commit with tree-sitter changes"]);

        let head_sha_out = std::process::Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let full_sha = String::from_utf8_lossy(&head_sha_out.stdout)
            .trim()
            .to_string();
        let short_sha = &full_sha[..12];
        let expected_patch_filename = format!("git-{short_sha}+.patch");

        // 1. Test @git:HEAD+
        let prepared = prepare("Review @git:HEAD+ please", dir.path(), &[]).unwrap();
        assert_eq!(prepared.attachments.len(), 1);
        assert_eq!(
            prepared.attachments.iter().filter(|a| a.is_temp()).count(),
            1
        );
        assert_eq!(
            prepared.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_str()
                .unwrap(),
            expected_patch_filename
        );
        assert_eq!(
            prepared.text,
            format!("Review [Attached file: {expected_patch_filename}] please")
        );

        let patch_content =
            std::fs::read_to_string(prepared.attachments[0].path().unwrap()).unwrap();
        // Preserves commit message
        assert!(patch_content.contains("commit with tree-sitter changes"));
        // Supported Rust file expanded to include enclosing function `fn compute`
        assert!(patch_content.contains("fn compute(a: i32, b: i32) -> i32 {"));
        assert!(patch_content.contains("+    x * 2 + y"));
        // Unsupported CSS file included via fallback
        assert!(patch_content.contains(".container {"));
        assert!(patch_content.contains("+    padding: 20px;"));
        // Warning logged for unsupported language file
        assert!(prepared
            .warnings
            .iter()
            .any(|w| w.contains("unsupported language for 'styles.css'")));

        cleanup_temp_attachments(&prepared.attachments);
        assert!(!prepared.attachments[0].path().unwrap().exists());

        // 2. Test short SHA+ and deduplication with HEAD+
        let short_mention = format!("@git:{}+ and @git:HEAD+", &full_sha[..7]);
        let dedup = prepare(&short_mention, dir.path(), &[]).unwrap();
        assert_eq!(dedup.attachments.len(), 1);
        assert_eq!(
            dedup.text,
            format!("[Attached file: {expected_patch_filename}] and [Attached file: {expected_patch_filename}]")
        );
        cleanup_temp_attachments(&dedup.attachments);
        assert!(!dedup.attachments[0].path().unwrap().exists());

        // 3. Test invalid commit with + preserves literal text and warns
        let bad = prepare("@git:nonexistent+ hello", dir.path(), &[]).unwrap();
        assert!(bad.attachments.is_empty());
        assert_eq!(bad.text, "@git:nonexistent+ hello");
        assert!(bad.warnings[0].contains("unknown git commit: nonexistent"));
        assert!(bad.warnings[0].contains("keeping @git:nonexistent+ as prompt text"));
    }

    #[test]
    fn git_commit_mentions_attach_dedup_and_support_refs_and_merges() {
        let dir = tempfile::tempdir().unwrap();
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };

        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("code.rs"), "fn main() {}\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "-m", "initial commit"]);
        let first_full = run_out(&["rev-parse", "HEAD"]);
        let first_short = run_out(&["rev-parse", "--short", "HEAD"]);

        run_out(&["checkout", "-b", "feat/login"]);
        std::fs::write(dir.path().join("login.rs"), "pub fn login() {}\n").unwrap();
        run_out(&["add", "login.rs"]);
        run_out(&["commit", "-m", "add login"]);
        let branch_full = run_out(&["rev-parse", "HEAD"]);
        let expected_branch_file = format!("git-{}.patch", &branch_full[..12]);

        // Switch back to initial branch and create a clean merge commit.
        run_out(&["checkout", "-"]);
        std::fs::write(dir.path().join("README.md"), "# docs\n").unwrap();
        run_out(&["add", "README.md"]);
        run_out(&["commit", "-m", "add docs"]);
        run_out(&["merge", "--no-ff", "feat/login", "-m", "merge feat/login"]);
        let merge_full = run_out(&["rev-parse", "HEAD"]);
        let expected_merge_file = format!("git-{}.patch", &merge_full[..12]);
        let expected_first_file = format!("git-{}.patch", &first_full[..12]);

        // 1. HEAD, short SHA, full SHA, and slash branch name resolve and deduplicate properly.
        let p = prepare(
            &format!("Compare @git:HEAD @git:{merge_full} and @git:feat/login"),
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(p.attachments.len(), 2);
        assert_eq!(p.attachments.iter().filter(|a| a.is_temp()).count(), 2);
        assert_eq!(
            p.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            expected_merge_file
        );
        assert_eq!(
            p.attachments[1]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            expected_branch_file
        );
        assert_eq!(
            p.text,
            format!(
                "Compare [Attached file: {expected_merge_file}] [Attached file: {expected_merge_file}] and [Attached file: {expected_branch_file}]"
            )
        );
        let merge_patch = std::fs::read_to_string(p.attachments[0].path().unwrap()).unwrap();
        assert!(merge_patch.contains("merge feat/login"));
        assert!(
            merge_patch.contains("+pub fn login() {}"),
            "merge commit patch should include first-parent diff"
        );
        cleanup_temp_attachments(&p.attachments);
        assert!(!p.attachments[0].path().unwrap().exists());
        assert!(!p.attachments[1].path().unwrap().exists());

        // 2. Short SHA and full SHA for an older commit deduplicate to one patch file.
        let dedup = prepare(
            &format!("@git:{first_short} and @git:{first_full}"),
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(dedup.attachments.len(), 1);
        assert_eq!(
            dedup.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            expected_first_file
        );
        let first_patch = std::fs::read_to_string(dedup.attachments[0].path().unwrap()).unwrap();
        assert!(first_patch.contains("initial commit"));
        assert!(first_patch.contains("+fn main() {}"));
        cleanup_temp_attachments(&dedup.attachments);
        assert!(!dedup.attachments[0].path().unwrap().exists());

        // 3. Direct git_commit_file validates and supports refs with slashes safely.
        let direct = git_commit_file(dir.path(), "feat/login").unwrap();
        assert_eq!(
            direct.file_name().unwrap().to_string_lossy(),
            expected_branch_file
        );
        cleanup_temp_attachments(&[AttachmentSource::temp_from_path(direct, Some("text/plain"))]);
    }

    #[test]
    fn git_commit_warns_on_invalid_inputs_in_prompts_and_cleans_up_on_max_files() {
        let non_git = tempfile::tempdir().unwrap();
        assert!(git_commit_file(non_git.path(), "HEAD")
            .unwrap_err()
            .to_string()
            .contains("not a git repository"));
        let non_git_prompt = prepare("@git:HEAD", non_git.path(), &[]).unwrap();
        assert!(non_git_prompt.attachments.is_empty());
        assert_eq!(non_git_prompt.text, "@git:HEAD");
        assert_eq!(non_git_prompt.warnings.len(), 1);
        assert!(non_git_prompt.warnings[0].contains("not a git repository"));
        assert!(non_git_prompt.warnings[0].contains("keeping @git:HEAD as prompt text"));

        let dir = tempfile::tempdir().unwrap();
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("file.txt"), "hello\n").unwrap();
        run_out(&["add", "file.txt"]);
        run_out(&["commit", "-m", "init"]);
        let blob_sha = run_out(&["rev-parse", "HEAD:file.txt"]);

        for (raw, expected_err) in [
            ("@git:", "missing git commit id"),
            ("@git:nonexistent", "unknown git commit"),
            ("@git:--help", "invalid git commit"),
            ("@git:HEAD^{tree}", "unknown git commit"),
        ] {
            let prepared = prepare(raw, dir.path(), &[]).unwrap();
            assert!(
                prepared.attachments.is_empty(),
                "{raw} should not attach files"
            );
            assert!(prepared.attachments.iter().all(|a| !a.is_temp()));
            assert_eq!(prepared.text, raw);
            assert_eq!(prepared.warnings.len(), 1);
            assert!(
                prepared.warnings[0].contains(expected_err),
                "warning {:?} should contain {:?}",
                prepared.warnings[0],
                expected_err
            );
            assert!(prepared.warnings[0].contains(&format!("keeping {raw} as prompt text")));
        }

        let blob_mention = format!("@git:{blob_sha}");
        let blob_prepared = prepare(&blob_mention, dir.path(), &[]).unwrap();
        assert!(blob_prepared.attachments.is_empty());
        assert_eq!(blob_prepared.text, blob_mention);
        assert_eq!(blob_prepared.warnings.len(), 1);
        assert!(blob_prepared.warnings[0].contains("unknown git commit"));

        // Direct API still strictly rejects invalid commits and blocks flag injection.
        assert!(git_commit_file(dir.path(), "").is_err());
        assert!(git_commit_file(dir.path(), "nonexistent").is_err());
        assert!(git_commit_file(dir.path(), "--output=/tmp/pwn").is_err());
        assert!(git_commit_file(dir.path(), "HEAD^{tree}").is_err());
        assert!(git_commit_file(dir.path(), &blob_sha).is_err());

        // Exceeding MAX_FILES after @git:HEAD records the temp patch for cleanup on Err.
        let mut explicit = Vec::new();
        for i in 0..MAX_FILES {
            let p = dir.path().join(format!("extra_{i}.txt"));
            std::fs::write(&p, "x").unwrap();
            explicit.push(p);
        }
        let err = prepare("@git:HEAD", dir.path(), &explicit).unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));

        let mut recorded_temps = Vec::new();
        let err = prepare_internal("@git:HEAD", dir.path(), &explicit, &[], &mut recorded_temps)
            .unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));
        assert_eq!(recorded_temps.iter().filter(|a| a.is_temp()).count(), 1);
        let temp_path = recorded_temps
            .iter()
            .find(|a| a.is_temp())
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();
        assert!(temp_path.exists());
        cleanup_temp_attachments(&recorded_temps);
        assert!(!temp_path.exists());
        assert!(!temp_path.parent().unwrap().exists());
        assert!(explicit[0].exists());
    }

    #[test]
    fn git_commit_plus_and_branch_ending_with_plus() {
        let dir = tempfile::tempdir().unwrap();
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("code.rs"), "fn hello() {}\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "-m", "init"]);
        run_out(&["branch", "c++"]);

        // 1. @git:c++ resolves to branch c++ (since branch `c+` does not exist)
        let prep = prepare("@git:c++", dir.path(), &[]).unwrap();
        assert_eq!(prep.attachments.len(), 1);
        assert!(
            !prep.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("+.patch"),
            "literal branch c++ should produce a regular patch"
        );
        cleanup_temp_attachments(&prep.attachments);

        // 2. When both `foo` and `foo+` exist, documented precedence resolves `@git:foo+`
        //    as AST-expanded `foo` (CommitPlus) rather than literal `foo+`.
        run_out(&["branch", "foo"]);
        let foo_sha = run_out(&["rev-parse", "foo"]);
        std::fs::write(dir.path().join("code.rs"), "fn hello() { let x = 1; }\n").unwrap();
        run_out(&["add", "code.rs"]);
        run_out(&["commit", "-m", "second"]);
        run_out(&["branch", "foo+"]);
        let prep_conflict = prepare("@git:foo+", dir.path(), &[]).unwrap();
        assert_eq!(prep_conflict.attachments.len(), 1);
        let conflict_name = prep_conflict.attachments[0]
            .path()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(conflict_name, format!("git-{}+.patch", &foo_sha[..12]));
        cleanup_temp_attachments(&prep_conflict.attachments);

        // 3. @git:+ is handled gracefully as an invalid commit rather than panic/empty error
        let prep_plus = prepare("@git:+", dir.path(), &[]).unwrap();
        assert!(prep_plus.attachments.is_empty());
        assert!(prep_plus.warnings[0].contains("unknown git commit"));
    }

    #[test]
    fn resolved_file_mentions_normalize_dot_prefix_and_workspace_absolute_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let file_path = dir.path().join("src/foo.rs");
        std::fs::write(&file_path, "fn main() {}\n").unwrap();

        let abs_str = file_path.display().to_string();
        let prompt = format!("check @./src/foo.rs and @[{abs_str}] and @src/./foo.rs");
        let prepared = prepare(&prompt, dir.path(), &[]).unwrap();
        assert_eq!(prepared.attachments.len(), 1);
        assert_eq!(
            prepared.resolved_mentions,
            vec!["src/foo.rs", "src/foo.rs", "src/foo.rs"]
        );
    }

    #[test]
    fn git_head_shorthand_normalizes_case_insensitively_without_affecting_headless_branch() {
        assert_eq!(normalize_git_rev("head"), "HEAD");
        assert_eq!(normalize_git_rev("Head~1"), "HEAD~1");
        assert_eq!(normalize_git_rev("head^2"), "HEAD^2");
        assert_eq!(normalize_git_rev("head@{1}"), "HEAD@{1}");
        assert_eq!(normalize_git_rev("headless"), "headless");

        let dir = tempfile::tempdir().unwrap();
        let run_out = |args: &[&str]| -> String {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run_out(&["init"]);
        run_out(&["config", "user.name", "test"]);
        run_out(&["config", "user.email", "test@example.com"]);
        std::fs::write(dir.path().join("a.txt"), "1\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "-m", "c1"]);
        let sha1 = run_out(&["rev-parse", "HEAD"]);

        run_out(&["branch", "headless"]);

        std::fs::write(dir.path().join("a.txt"), "2\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "-m", "c2"]);
        let sha2 = run_out(&["rev-parse", "HEAD"]);

        // Amend c2 so HEAD@{1} points to pre-amend sha2.
        std::fs::write(dir.path().join("a.txt"), "2-amended\n").unwrap();
        run_out(&["add", "a.txt"]);
        run_out(&["commit", "--amend", "-m", "c2-amended"]);
        let sha2_amended = run_out(&["rev-parse", "HEAD"]);

        assert_eq!(
            resolve_git_commit(dir.path(), "head").unwrap(),
            sha2_amended
        );
        assert_eq!(resolve_git_commit(dir.path(), "Head~1").unwrap(), sha1);
        assert_eq!(resolve_git_commit(dir.path(), "head@{1}").unwrap(), sha2);
        assert_eq!(resolve_git_commit(dir.path(), "headless").unwrap(), sha1);

        let p = prepare("@[git:head~1+]", dir.path(), &[]).unwrap();
        assert_eq!(p.attachments.len(), 1);
        assert_eq!(
            p.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy(),
            format!("git-{}+.patch", &sha1[..12])
        );
        cleanup_temp_attachments(&p.attachments);
    }

    #[test]
    fn glob_mentions_support_single_and_recursive_wildcards_gitignore_limits_and_literal_precedence(
    ) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        std::fs::create_dir_all(dir.path().join("d/sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("target")).unwrap();
        std::fs::write(dir.path().join("d/a.rs"), "fn a() {}").unwrap();
        std::fs::write(dir.path().join("d/b.txt"), "hello").unwrap();
        std::fs::write(dir.path().join("d/ignored.rs"), "ignored").unwrap();
        std::fs::write(dir.path().join("d/bin.dat"), b"abc\0def").unwrap();
        std::fs::write(dir.path().join("d/sub/c.rs"), "fn c() {}").unwrap();
        std::fs::write(dir.path().join("target/out.rs"), "ignored target").unwrap();

        // `@[d/*]` matches only direct children, skipping gitignored and binary files, and does NOT record in resolved_mentions.
        let direct = prepare("Read @[d/*]", dir.path(), &[]).unwrap();
        let names: Vec<String> = direct
            .attachments
            .iter()
            .map(|p| {
                p.path()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, vec!["a.rs", "b.txt"]);
        assert_eq!(
            direct.text,
            "Read [Attached file: a.rs] [Attached file: b.txt]"
        );
        assert!(direct.resolved_mentions.is_empty());
        assert!(direct.warnings.iter().any(|w| w.contains("skipped 1")));

        // `@[d/**/*.rs]` matches recursively, still skipping gitignored and target/.
        let recursive = prepare("Read @[d/**/*.rs]", dir.path(), &[]).unwrap();
        let rec_names: Vec<String> = recursive
            .attachments
            .iter()
            .map(|p| {
                p.path()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(rec_names, vec!["a.rs", "c.rs"]);
        assert!(recursive.resolved_mentions.is_empty());

        // Bare `@d/*` (unbracketed) is NOT expanded as a glob.
        let bare = prepare("Read @d/*", dir.path(), &[]).unwrap();
        assert!(bare.attachments.is_empty());
        assert_eq!(bare.text, "Read @d/*");

        // Literal `[id]` paths are NOT treated as glob character classes.
        std::fs::create_dir_all(dir.path().join("app/[id]")).unwrap();
        std::fs::write(dir.path().join("app/[id]/page.tsx"), "ok").unwrap();
        assert!(glob_match_path("app/[id]/page.tsx", "app/[id]/page.tsx"));
        assert!(!glob_match_path("app/[id]/page.tsx", "app/i/page.tsx"));

        // Exceeding MAX_FILES (31 files) attaches 0 files and emits a limit warning.
        std::fs::create_dir_all(dir.path().join("many")).unwrap();
        for i in 0..=MAX_FILES {
            std::fs::write(dir.path().join(format!("many/f_{i:02}.txt")), "x").unwrap();
        }
        let over = prepare("Read @[many/*]", dir.path(), &[]).unwrap();
        assert!(over.attachments.is_empty());
        assert_eq!(over.text, "Read @[many/*]");
        assert!(over
            .warnings
            .iter()
            .any(|w| w.contains("matched 31 files (limit 30)")));

        // Over-limit glob inside pasted text stays silent (no warnings).
        let pasted_glob = "Ignore @[many/*]";
        let lit = 0..pasted_glob.len();
        let pasted_over =
            prepare_with_literals(pasted_glob, dir.path(), &[], std::slice::from_ref(&lit))
                .unwrap();
        assert!(pasted_over.attachments.is_empty());
        assert!(pasted_over.warnings.is_empty());

        // Combined existing attachments + glob exceeding MAX_FILES reports remaining slots clearly.
        let explicit_29: Vec<PathBuf> = (0..29)
            .map(|i| dir.path().join(format!("many/f_{i:02}.txt")))
            .collect();
        let combined = prepare("Read @[d/*]", dir.path(), &explicit_29).unwrap();
        assert_eq!(combined.attachments.len(), 29);
        assert!(combined
            .warnings
            .iter()
            .any(|w| w.contains("only 1 attachment slots left out of 30")));
        assert!(!combined.warnings.iter().any(|w| w.contains("skipped")));

        // Exact file with `*` in name takes precedence over glob expansion (on platforms allowing `*`).
        if std::fs::write(dir.path().join("d/star*.txt"), "literal").is_ok() {
            let exact = prepare("@[d/star*.txt]", dir.path(), &[]).unwrap();
            assert_eq!(exact.attachments.len(), 1);
            assert_eq!(
                exact.attachments[0].path().unwrap().file_name().unwrap(),
                "star*.txt"
            );
        }
    }

    #[test]
    fn git_pathspec_scopes_diff_staged_plus_and_commits_and_rejects_unsafe_paths() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all(dir.path().join("proto")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("empty_dir")).unwrap();
        std::fs::write(dir.path().join("proto/api.proto"), "syntax = \"proto3\";\n").unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "fn alpha() -> i32 {\n    1\n}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("empty_dir/keep.txt"), "unchanged\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);

        // Modify both proto/ and src/
        std::fs::write(
            dir.path().join("proto/api.proto"),
            "syntax = \"proto3\";\nmessage Req {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/lib.rs"),
            "fn alpha() -> i32 {\n    42\n}\n",
        )
        .unwrap();

        // 1. `@[git:diff proto/]` only includes proto/ changes
        let scoped = prepare("Check @[git:diff proto/]", dir.path(), &[]).unwrap();
        assert_eq!(scoped.attachments.len(), 1);
        assert_eq!(
            scoped.attachments[0].path().unwrap().file_name().unwrap(),
            "git-diff-proto.patch"
        );
        let patch = std::fs::read_to_string(scoped.attachments[0].path().unwrap()).unwrap();
        assert!(patch.contains("proto/api.proto"));
        assert!(!patch.contains("src/lib.rs"));
        cleanup_temp_attachments(&scoped.attachments);

        // 2. `@[git:staged+ src]` AST-expands and scopes to src/
        run(&["add", "proto/api.proto", "src/lib.rs"]);
        let staged_plus = prepare("Check @[git:staged+ src]", dir.path(), &[]).unwrap();
        assert_eq!(staged_plus.attachments.len(), 1);
        assert_eq!(
            staged_plus.attachments[0]
                .path()
                .unwrap()
                .file_name()
                .unwrap(),
            "git-staged+-src.patch"
        );
        let sp = std::fs::read_to_string(staged_plus.attachments[0].path().unwrap()).unwrap();
        assert!(sp.contains("fn alpha() -> i32"));
        assert!(!sp.contains("proto/api.proto"));
        cleanup_temp_attachments(&staged_plus.attachments);

        // 3. Empty scoped diff emits warning mentioning the pathspec
        let empty = prepare("Check @[git:staged empty_dir/]", dir.path(), &[]).unwrap();
        assert!(empty.attachments.is_empty());
        assert!(empty.warnings.iter().any(|w| w.contains("for empty_dir/")));

        // 4. Commit with pathspec
        run(&["commit", "-m", "update proto and src"]);
        let commit_scoped = prepare("Check @[git:head proto/]", dir.path(), &[]).unwrap();
        assert_eq!(commit_scoped.attachments.len(), 1);
        let cp = std::fs::read_to_string(commit_scoped.attachments[0].path().unwrap()).unwrap();
        assert!(cp.contains("proto/api.proto"));
        assert!(!cp.contains("src/lib.rs"));
        cleanup_temp_attachments(&commit_scoped.attachments);

        let commit_empty = prepare("Check @[git:head empty_dir/]", dir.path(), &[]).unwrap();
        assert!(commit_empty.attachments.is_empty());
        assert!(commit_empty
            .warnings
            .iter()
            .any(|w| w.contains("for empty_dir/")));

        // 5. Reject flag-like and workspace-escaping pathspecs
        for bad in [
            "@[git:diff -x]",
            "@[git:diff ../etc]",
            "@[git:diff /etc/passwd]",
        ] {
            let res = prepare(bad, dir.path(), &[]).unwrap();
            assert!(res.attachments.is_empty(), "{bad} should be rejected");
            assert!(res
                .warnings
                .iter()
                .any(|w| w.contains("invalid git pathspec")));
        }
    }

    #[test]
    fn git_mentions_support_glob_pathspecs_across_diff_staged_commit_and_plus() {
        let dir = tempfile::tempdir().unwrap();
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init"]);
        run(&["config", "user.name", "test"]);
        run(&["config", "user.email", "test@example.com"]);
        std::fs::create_dir_all(dir.path().join("docs/sub")).unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::create_dir_all(dir.path().join("routes/[id]")).unwrap();
        std::fs::write(dir.path().join("A.md"), "# Root v1\n").unwrap();
        std::fs::write(dir.path().join("docs/B.md"), "# Docs v1\n").unwrap();
        std::fs::write(dir.path().join("docs/sub/C.md"), "# Sub v1\n").unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.path().join("routes/[id]/page.tsx"), "v1\n").unwrap();
        run(&["add", "."]);
        run(&["commit", "-m", "init"]);

        // Modify all files (unstaged first)
        std::fs::write(dir.path().join("A.md"), "# Root v2\n").unwrap();
        std::fs::write(dir.path().join("docs/B.md"), "# Docs v2\n").unwrap();
        std::fs::write(dir.path().join("docs/sub/C.md"), "# Sub v2\n").unwrap();
        std::fs::write(dir.path().join("src/lib.rs"), "fn main() { let _ = 1; }\n").unwrap();
        std::fs::write(dir.path().join("routes/[id]/page.tsx"), "v2\n").unwrap();

        let assert_patch = |prompt: &str, must_have: &[&str], must_not_have: &[&str]| {
            let res = prepare(prompt, dir.path(), &[]).unwrap();
            assert_eq!(
                res.attachments.len(),
                1,
                "{prompt} should attach 1 patch, warnings={:?}",
                res.warnings
            );
            let body = std::fs::read_to_string(res.attachments[0].path().unwrap()).unwrap();
            for item in must_have {
                assert!(body.contains(item), "{prompt} missing {item}\n{body}");
            }
            for item in must_not_have {
                assert!(
                    !body.contains(item),
                    "{prompt} unexpectedly contained {item}\n{body}"
                );
            }
            cleanup_temp_attachments(&res.attachments);
        };

        // Unstaged diff & diff+
        for mention in ["@[git:diff *.md]", "@[git:diff+ *.md]"] {
            assert_patch(
                mention,
                &["A.md"],
                &["docs/B.md", "docs/sub/C.md", "src/lib.rs"],
            );
        }
        for mention in ["@[git:diff **/*.md]", "@[git:diff+ **/*.md]"] {
            assert_patch(
                mention,
                &["A.md", "docs/B.md", "docs/sub/C.md"],
                &["src/lib.rs"],
            );
        }

        // Stage all changes and test staged & staged+
        run(&["add", "."]);
        for mention in ["@[git:staged *.md]", "@[git:staged+ *.md]"] {
            assert_patch(
                mention,
                &["A.md"],
                &["docs/B.md", "docs/sub/C.md", "src/lib.rs"],
            );
        }
        for mention in ["@[git:staged docs/*.md]", "@[git:staged+ docs/*.md]"] {
            assert_patch(
                mention,
                &["docs/B.md"],
                &["A.md", "docs/sub/C.md", "src/lib.rs"],
            );
        }
        for mention in ["@[git:staged docs/**/*.md]", "@[git:staged+ docs/**/*.md]"] {
            assert_patch(
                mention,
                &["docs/B.md", "docs/sub/C.md"],
                &["A.md", "src/lib.rs"],
            );
        }
        // Literal bracket path still works without glob interpretation
        for mention in [
            "@[git:staged routes/[id]/page.tsx]",
            "@[git:staged+ routes/[id]/page.tsx]",
        ] {
            assert_patch(mention, &["routes/[id]/page.tsx"], &["A.md", "docs/B.md"]);
        }

        // Commit (`head` and explicit commit SHA), both with and without `+`
        run(&["commit", "-m", "update docs and routes"]);
        let sha_out = std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();

        for mention in [
            "@[git:head *.md]".to_owned(),
            "@[git:head+ *.md]".to_owned(),
            format!("@[git:{sha} *.md]"),
            format!("@[git:{sha}+ *.md]"),
        ] {
            assert_patch(
                &mention,
                &["A.md"],
                &["docs/B.md", "docs/sub/C.md", "src/lib.rs"],
            );
        }
        for mention in [
            format!("@[git:{sha} docs/*.md]"),
            format!("@[git:{sha}+ docs/*.md]"),
        ] {
            assert_patch(
                &mention,
                &["docs/B.md"],
                &["A.md", "docs/sub/C.md", "src/lib.rs"],
            );
        }
        for mention in [
            format!("@[git:{sha} **/*.md]"),
            format!("@[git:{sha}+ **/*.md]"),
        ] {
            assert_patch(
                &mention,
                &["A.md", "docs/B.md", "docs/sub/C.md"],
                &["src/lib.rs"],
            );
        }
    }

    #[test]
    fn typed_at_followed_by_pasted_path_attaches_and_promotes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("a/b")).unwrap();
        std::fs::write(dir.path().join("a/b/c.d"), "hello").unwrap();
        std::fs::write(dir.path().join("my notes.md"), "spaced").unwrap();

        // 1. Typed `@` + pasted `a/b/c.d` + space + prompt text
        let text = "@a/b/c.d explain this";
        let pasted_range = 1..8; // "a/b/c.d"
        let prepared =
            prepare_with_literals(text, dir.path(), &[], std::slice::from_ref(&pasted_range))
                .unwrap();
        assert_eq!(prepared.attachments.len(), 1);
        assert_eq!(prepared.text, "[Attached file: c.d] explain this");
        assert_eq!(prepared.display_text, "@[a/b/c.d] explain this");
        assert_eq!(prepared.promotions, vec![0..8]);
        assert!(prepared.warnings.is_empty());

        // 2. Typed `@` + pasted single-line path with spaces
        let spaced_text = "@my notes.md summarize";
        let spaced_paste = 1..12; // "my notes.md"
        let spaced = prepare_with_literals(
            spaced_text,
            dir.path(),
            &[],
            std::slice::from_ref(&spaced_paste),
        )
        .unwrap();
        assert_eq!(spaced.attachments.len(), 1);
        assert_eq!(spaced.text, "[Attached file: my notes.md] summarize");
        assert_eq!(spaced.display_text, "@[my notes.md] summarize");
        assert_eq!(spaced.promotions, vec![0..12]);

        // 3. `@` inside pasted text is still ignored
        let all_pasted = "@a/b/c.d explain this";
        let all_range = 0..all_pasted.len();
        let ignored = prepare_with_literals(
            all_pasted,
            dir.path(),
            &[],
            std::slice::from_ref(&all_range),
        )
        .unwrap();
        assert!(ignored.attachments.is_empty());
        assert_eq!(ignored.text, all_pasted);
        assert!(ignored.promotions.is_empty());
        assert!(ignored.warnings.is_empty());

        // 4. Typed `@` + pasted non-existent path stays literal silently
        let missing_text = "@no/such.file explain";
        let missing_paste = 1..13;
        let missing = prepare_with_literals(
            missing_text,
            dir.path(),
            &[],
            std::slice::from_ref(&missing_paste),
        )
        .unwrap();
        assert!(missing.attachments.is_empty());
        assert_eq!(missing.text, missing_text);
        assert!(missing.promotions.is_empty());
        assert!(missing.warnings.is_empty());
    }

    #[test]
    fn display_literals_stay_aligned_across_escapes_and_promotions() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("real.txt"), "hi").unwrap();
        let pasted = "@@literal @@[real.txt] tail";
        let text = format!("@@[real.txt] @real.txt {pasted}");
        let start = text.rfind(pasted).unwrap();
        let pasted_range = start..start + pasted.len();
        let prepared =
            prepare_with_literals(&text, dir.path(), &[], std::slice::from_ref(&pasted_range))
                .unwrap();
        assert_eq!(
            prepared.display_text,
            "@[real.txt] @[real.txt] @@literal @[real.txt] tail"
        );
        assert_eq!(prepared.display_literals.len(), 1);
        assert_eq!(
            &prepared.display_text[prepared.display_literals[0].clone()],
            "@@literal @[real.txt] tail"
        );
    }

    #[test]
    fn remote_url_mentions_promote_dedup_escape_and_preserve_literal_rules() {
        let dir = tempfile::tempdir().unwrap();
        let local_path = dir.path().join("local.txt");
        std::fs::write(&local_path, "local").unwrap();

        // Bare URL promotes to `@[...]` and keeps trailing punctuation as-is (per spec).
        let bare = prepare("See @https://example.com/a/b.png. Done", dir.path(), &[]).unwrap();
        assert_eq!(bare.attachments.len(), 1);
        assert_eq!(
            bare.display_text,
            "See @[https://example.com/a/b.png.] Done"
        );
        assert_eq!(bare.promotions, vec![4..33]);
        assert!(bare.resolved_mentions.is_empty());
        assert!(matches!(
            &bare.attachments[0],
            AttachmentSource::RemoteUrl { url, suggested_name, slot: 0, .. }
                if url == "https://example.com/a/b.png." && suggested_name == "b.png."
        ));

        // Bracketed URL with query string, nested brackets, and fragment deduplicates by normalized URL.
        let bracketed = prepare(
            "Check @[https://example.com/file[1].png?a=1&b=2#top] and @https://example.com/file[1].png?a=1&b=2",
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(bracketed.attachments.len(), 1);
        assert!(matches!(
            &bracketed.attachments[0],
            AttachmentSource::RemoteUrl { url, suggested_name, slot: 0, .. }
                if url == "https://example.com/file[1].png?a=1&b=2" && suggested_name == "file[1].png"
        ));

        // Escapes, inline code, fenced blocks, and pasted bare URLs stay literal.
        let ignored = prepare(
            "@@https://example.com/a.png @@[https://example.com/b.png] `@https://example.com/c.png`\n```\n@https://example.com/d.png\n```\n",
            dir.path(),
            &[],
        )
        .unwrap();
        assert!(ignored.attachments.is_empty());

        let pasted =
            "Ignore @https://example.com/bare.png but take @[https://example.com/take.png]";
        let lit = 0..pasted.len();
        let pasted_prep =
            prepare_with_literals(pasted, dir.path(), &[], std::slice::from_ref(&lit)).unwrap();
        assert_eq!(pasted_prep.attachments.len(), 1);
        assert!(matches!(
            &pasted_prep.attachments[0],
            AttachmentSource::RemoteUrl { url, .. } if url == "https://example.com/take.png"
        ));

        // Invalid URL syntax (credentials / missing host) fails fast.
        assert!(prepare("@https://user:pass@example.com/a.png", dir.path(), &[]).is_err());
        assert!(prepare("@[https://]", dir.path(), &[]).is_err());

        // Cleanup removes TempFile only, never LocalFile or RemoteUrl.
        let temp_dir = tempfile::tempdir().unwrap();
        let temp_file = temp_dir.path().join("tmp.patch");
        std::fs::write(&temp_file, "diff").unwrap();
        let mixed = vec![
            AttachmentSource::LocalFile(local_path.clone()),
            AttachmentSource::temp_from_path(temp_file.clone(), Some("text/plain")),
            AttachmentSource::RemoteUrl {
                url: "https://example.com/x.png".into(),
                suggested_name: "x.png".into(),
                slot: 0,
                token: "__tok__".into(),
            },
        ];
        cleanup_temp_attachments(&mixed);
        assert!(local_path.exists());
        assert!(!temp_file.exists());
    }

    #[test]
    fn remote_url_slot_markers_avoid_collisions_and_respect_max_files() {
        let dir = tempfile::tempdir().unwrap();
        let prompt = "Literal [Attached file: download] | @https://example.com/download?id=1 | @https://example.com/download?id=2 | @https://example.com/download?id=1";
        let mut p = prepare(prompt, dir.path(), &[]).unwrap();
        assert_eq!(p.attachments.len(), 2);
        let tok0 = match &p.attachments[0] {
            AttachmentSource::RemoteUrl { token, .. } => token.clone(),
            other => panic!("expected remote url, got {other:?}"),
        };
        let tok1 = match &p.attachments[1] {
            AttachmentSource::RemoteUrl { token, .. } => token.clone(),
            other => panic!("expected remote url, got {other:?}"),
        };
        assert_ne!(tok0, tok1);
        assert!(p.text.contains("Literal [Attached file: download]"));

        resolve_slot_markers(
            &mut p.text,
            &p.attachments,
            &[(0, "report.pdf".to_owned()), (1, "photo.png".to_owned())],
        );
        assert_eq!(
            p.text,
            "Literal [Attached file: download] | [Attached file: report.pdf] | [Attached file: photo.png] | [Attached file: report.pdf]"
        );
        assert!(!p.text.contains(&tok0));
        assert!(!p.text.contains(&tok1));

        // Exceeding MAX_FILES across local + remote errors cleanly.
        let mut explicit = Vec::new();
        for i in 0..MAX_FILES {
            let f = dir.path().join(format!("f_{i}.txt"));
            std::fs::write(&f, "x").unwrap();
            explicit.push(f);
        }
        let err = prepare("@https://example.com/extra.png", dir.path(), &explicit).unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));
    }

    #[test]
    fn line_range_mentions_slice_with_numbers_dedup_and_prefer_literal_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let lines: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
        std::fs::write(
            dir.path().join("src/main.rs"),
            format!("{}\n", lines.join("\n")),
        )
        .unwrap();
        std::fs::write(dir.path().join("Makefile"), "all:\n\techo hi\n\techo bye\n").unwrap();
        std::fs::write(dir.path().join("crlf.txt"), "one\r\ntwo\r\nthree").unwrap();

        // 1. Bracketed range with original line numbers, header, and deduplication
        let p = prepare(
            "Check @[src/main.rs:9-11] and @[./src/main.rs:9-11]",
            dir.path(),
            &[],
        )
        .unwrap();
        assert_eq!(p.attachments.len(), 1);
        assert!(p.attachments[0].is_temp());
        assert!(p.resolved_mentions.is_empty());
        assert!(p.warnings.is_empty());
        assert_eq!(
            p.text,
            "Check [Attached file: main-L9-11.rs] and [Attached file: main-L9-11.rs]"
        );
        let body = std::fs::read_to_string(p.attachments[0].path().unwrap()).unwrap();
        assert_eq!(
            body,
            "# src/main.rs:9-11\n 9: line 9\n10: line 10\n11: line 11\n"
        );
        cleanup_temp_attachments(&p.attachments);
        assert!(!p.attachments[0].path().unwrap().exists());

        // 2. Bare @path:START-END promotes, single-line :LINE works, distinct ranges stay separate
        let bare = prepare("See @src/main.rs:2 and @[src/main.rs:4-5]", dir.path(), &[]).unwrap();
        assert_eq!(bare.attachments.len(), 2);
        assert_eq!(
            bare.display_text,
            "See @[src/main.rs:2] and @[src/main.rs:4-5]"
        );
        assert_eq!(bare.promotions, vec![4..18]);
        assert_eq!(
            bare.text,
            "See [Attached file: main-L2.rs] and [Attached file: main-L4-5.rs]"
        );
        assert_eq!(
            std::fs::read_to_string(bare.attachments[0].path().unwrap()).unwrap(),
            "# src/main.rs:2\n2: line 2\n"
        );
        assert_eq!(
            std::fs::read_to_string(bare.attachments[1].path().unwrap()).unwrap(),
            "# src/main.rs:4-5\n4: line 4\n5: line 5\n"
        );
        cleanup_temp_attachments(&bare.attachments);

        // 3. Extensionless file and CRLF without trailing newline
        let misc = prepare("@[Makefile:1-3] @[crlf.txt:2-3]", dir.path(), &[]).unwrap();
        assert_eq!(misc.attachments.len(), 2);
        assert_eq!(
            misc.attachments[0].path().unwrap().file_name().unwrap(),
            "Makefile-L1-3"
        );
        assert_eq!(
            std::fs::read_to_string(misc.attachments[1].path().unwrap()).unwrap(),
            "# crlf.txt:2-3\n2: two\n3: three\n"
        );
        cleanup_temp_attachments(&misc.attachments);

        // 4. Pasted explicit @[path:START-END] attaches; escaped @@[...] stays literal
        let pasted = "Take @[src/main.rs:1-2] and @@[src/main.rs:3-4]";
        let lit_range = 0..pasted.len();
        let pasted_res =
            prepare_with_literals(pasted, dir.path(), &[], std::slice::from_ref(&lit_range))
                .unwrap();
        assert_eq!(pasted_res.attachments.len(), 1);
        assert_eq!(
            pasted_res.text,
            "Take [Attached file: main-L1-2.rs] and @[src/main.rs:3-4]"
        );
        cleanup_temp_attachments(&pasted_res.attachments);

        // 5. Literal file with `:START-END` in its name takes precedence over slicing
        if std::fs::write(dir.path().join("src/main.rs:1-2"), "LITERAL CONTENT").is_ok() {
            let lit = prepare("@[src/main.rs:1-2]", dir.path(), &[]).unwrap();
            assert_eq!(lit.attachments.len(), 1);
            assert!(!lit.attachments[0].is_temp());
            assert_eq!(lit.resolved_mentions, vec!["src/main.rs:1-2"]);
            assert_eq!(
                std::fs::read_to_string(lit.attachments[0].path().unwrap()).unwrap(),
                "LITERAL CONTENT"
            );
        }
    }

    #[test]
    fn line_range_mentions_validate_bounds_binary_missing_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "1\n2\n3\n").unwrap();
        std::fs::write(dir.path().join("empty.txt"), "").unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"abc\0def\n").unwrap();

        for (prompt, expected) in [
            ("@[a.rs:1-4]", "outside a.rs (3 lines)"),
            ("@[a.rs:5-6]", "outside a.rs (3 lines)"),
            ("@[a.rs:4]", "outside a.rs (3 lines)"),
            ("@[empty.txt:1-1]", "file is empty"),
            ("@[a.rs:0-2]", "1-based"),
            ("@[a.rs:3-1]", "start line exceeds end line"),
            ("@[a.rs:99999999999999999999999999-1]", "out of range"),
            ("@[bin.dat:1-1]", "binary file"),
            ("@[missing.rs:1-2]", "cannot attach"),
            ("@[src/*.rs:1-2]", "cannot attach"),
        ] {
            let p = prepare(prompt, dir.path(), &[]).unwrap();
            assert!(p.attachments.is_empty(), "{prompt} should not attach");
            assert_eq!(p.text, prompt);
            assert_eq!(p.warnings.len(), 1, "{prompt} warnings={:?}", p.warnings);
            assert!(
                p.warnings[0].contains(expected),
                "{prompt}: {:?} should contain {expected:?}",
                p.warnings[0]
            );
        }

        // Bare out-of-range on existing file warns; bare missing base stays silent
        let bare_bad = prepare("@a.rs:1-9", dir.path(), &[]).unwrap();
        assert!(bare_bad.attachments.is_empty());
        assert_eq!(bare_bad.warnings.len(), 1);
        assert!(bare_bad.warnings[0].contains("outside a.rs (3 lines)"));

        let bare_missing = prepare("@time:10 and @id:1-5", dir.path(), &[]).unwrap();
        assert!(bare_missing.attachments.is_empty());
        assert!(bare_missing.warnings.is_empty());

        // Dangling symlink does not trigger bare line-range warnings
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.path().join("nope.rs"), dir.path().join("broken.rs"))
                .unwrap();
            let bare_dangling =
                prepare("@broken.rs:0-2 and @broken.rs:1-2", dir.path(), &[]).unwrap();
            assert!(bare_dangling.attachments.is_empty());
            assert!(bare_dangling.warnings.is_empty());
        }

        // MAX_FILES already reached: errors without creating a slice temp file
        let mut explicit = Vec::new();
        for i in 0..MAX_FILES {
            let f = dir.path().join(format!("f_{i}.txt"));
            std::fs::write(&f, "x").unwrap();
            explicit.push(f);
        }
        let mut recorded = Vec::new();
        let err =
            prepare_internal("@[a.rs:1-2]", dir.path(), &explicit, &[], &mut recorded).unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));
        assert!(recorded.iter().all(|a| !a.is_temp()));

        // MAX_FILES - 1: first slice is recorded for cleanup, second errors without creating a second temp file
        let mut recorded_one_left = Vec::new();
        let err = prepare_internal(
            "@[a.rs:1-2] @[a.rs:2-3]",
            dir.path(),
            &explicit[..MAX_FILES - 1],
            &[],
            &mut recorded_one_left,
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains(&format!("at most {MAX_FILES} attachments")));
        assert_eq!(
            recorded_one_left.iter().filter(|a| a.is_temp()).count(),
            1
        );
        let temp_path = recorded_one_left
            .iter()
            .find(|a| a.is_temp())
            .unwrap()
            .path()
            .unwrap()
            .to_path_buf();
        assert!(temp_path.exists());
        cleanup_temp_attachments(&recorded_one_left);
        assert!(!temp_path.exists());
        assert!(!temp_path.parent().unwrap().exists());
    }
}
