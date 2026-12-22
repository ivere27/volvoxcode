//! Reusable prompt snippets and SKILL.md-based skills catalog, parser, and expander.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

const MAX_ITEM_BYTES: usize = 64 * 1024;
const MAX_SKILL_WALK_DEPTH: usize = 6;
const MAX_SKILL_ENTRIES: usize = 512;
const MAX_EXPAND_DEPTH: usize = 4;
const MAX_EXPANDED_BYTES: usize = 64 * 1024;

const DEFAULT_SNIPPETS: &[(&str, &str)] = &[
    (
        "review-staged.md",
        include_str!("default_snippets/review-staged.md"),
    ),
    (
        "review-diff.md",
        include_str!("default_snippets/review-diff.md"),
    ),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EntryKind {
    Snippet,
    Skill,
}

impl EntryKind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Snippet => "Snippet",
            Self::Skill => "Skill",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum EntrySource {
    Global,
    Workspace,
}

impl EntrySource {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Workspace => "workspace",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CatalogEntry {
    pub name: String,
    /// Used for `EntryKind::Skill` metadata (`[AVAILABLE_SKILLS]`); empty for `EntryKind::Snippet`.
    pub summary: String,
    pub tags: Vec<String>,
    pub kind: EntryKind,
    pub source: EntrySource,
    pub path: PathBuf,
    pub root_dir: PathBuf,
    pub body: String,
}

impl CatalogEntry {
    pub(crate) fn preview(&self) -> String {
        match self.kind {
            EntryKind::Skill => self.summary.clone(),
            EntryKind::Snippet => format_snippet_preview(&self.body),
        }
    }
}

pub(crate) fn format_snippet_preview(body: &str) -> String {
    body.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ↵ ")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub path: PathBuf,
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(windows)]
    pub file_id: Option<(u32, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct CatalogFingerprint {
    pub stamps: Vec<FileStamp>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
    pub entries: Vec<CatalogEntry>,
    pub generation: u64,
    pub fingerprint: CatalogFingerprint,
}

impl Catalog {
    pub(crate) fn find(&self, name: &str) -> Option<&CatalogEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct HashQuery {
    pub start: usize,
    pub end: usize,
    pub query: String,
    pub bracketed: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreprocessedPrompt {
    /// Prompt text after inline `#[snippet]` macro expansion.
    /// `#[skill]` tokens remain inline; their full blocks are returned in `skill_blocks`.
    pub text: String,
    /// Literal (pasted) byte ranges shifted to stay aligned with `text`.
    pub literal_ranges: Vec<Range<usize>>,
    /// Top-level `(source_span, expanded_len)` edits for expanded `#[snippet]` macros.
    replacements: Vec<(Range<usize>, usize)>,
    /// Rendered `[SKILL ...]` context blocks collected from top-level and nested `#[skill]` tokens.
    pub skill_blocks: Vec<String>,
    /// Non-fatal preprocessing warnings (unknown tokens, cycles, depth limit, missing refs, truncation).
    pub warnings: Vec<String>,
    /// Skill names referenced during preprocessing.
    pub injected_skills: Vec<String>,
    /// Top-level entry names (`#[snippet]` or `#[skill]`) referenced directly in the prompt.
    pub used_entries: Vec<String>,
}

pub(crate) fn global_volvoxcode_home() -> PathBuf {
    if let Ok(home) = std::env::var("VOLVOXCODE_HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".volvoxcode");
        }
    }
    PathBuf::from(".volvoxcode")
}

pub(crate) fn snippets_dirs(workspace: &Path) -> [(EntrySource, PathBuf); 2] {
    [
        (
            EntrySource::Global,
            global_volvoxcode_home().join("snippets"),
        ),
        (
            EntrySource::Workspace,
            workspace.join(".volvoxcode").join("snippets"),
        ),
    ]
}

pub(crate) fn skills_dirs(workspace: &Path) -> [(EntrySource, PathBuf); 2] {
    [
        (EntrySource::Global, global_volvoxcode_home().join("skills")),
        (
            EntrySource::Workspace,
            workspace.join(".volvoxcode").join("skills"),
        ),
    ]
}

fn normalize_text(raw: &str) -> String {
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = stripped.replace("\r\n", "\n").replace('\r', "\n");
    if normalized.len() <= MAX_ITEM_BYTES {
        return normalized;
    }
    let mut end = MAX_ITEM_BYTES;
    while !normalized.is_char_boundary(end) {
        end = end.saturating_sub(1);
    }
    normalized[..end].to_owned()
}

fn parse_frontmatter(content: &str) -> (BTreeMap<String, String>, &str) {
    let mut meta = BTreeMap::new();
    let Some(rest) = content.strip_prefix("---\n") else {
        return (meta, content);
    };
    let Some((header, body)) = rest.split_once("\n---") else {
        return (meta, content);
    };
    let body = body.strip_prefix('\n').unwrap_or(body);
    for line in header.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'').to_owned();
        if !key.is_empty() && !val.is_empty() {
            meta.insert(key, val);
        }
    }
    (meta, body)
}

fn parse_tags(raw: Option<&String>) -> Vec<String> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    let trimmed = raw.trim().trim_start_matches('[').trim_end_matches(']');
    trimmed
        .split([',', ' '])
        .map(|s| s.trim().trim_matches('"').trim_matches('\''))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

pub(crate) fn sanitize_name(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, ']' | '[' | '/' | '\\' | ':'))
        .collect();
    let cleaned = filtered.replace("..", "");
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() {
        "unnamed".to_owned()
    } else {
        cleaned.to_owned()
    }
}

pub(crate) fn first_non_empty_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .unwrap_or("")
        .chars()
        .take(80)
        .collect()
}

fn read_snippet_file(path: &Path, source: EntrySource, root_dir: &Path) -> Option<CatalogEntry> {
    let raw = fs::read_to_string(path).ok()?;
    let normalized = normalize_text(&raw);
    let (meta, body) = parse_frontmatter(&normalized);
    let fallback_name = path.file_stem()?.to_str()?;
    let name = sanitize_name(
        meta.get("name")
            .map(String::as_str)
            .unwrap_or(fallback_name),
    );
    let tags = parse_tags(meta.get("tags"));
    Some(CatalogEntry {
        name,
        summary: String::new(),
        tags,
        kind: EntryKind::Snippet,
        source,
        path: path.to_path_buf(),
        root_dir: root_dir.to_path_buf(),
        body: body.trim().to_owned(),
    })
}

fn collect_skill_files(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > MAX_SKILL_WALK_DEPTH || out.len() >= MAX_SKILL_ENTRIES {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_SKILL_ENTRIES {
            break;
        }
        let path = entry.path();
        let Ok(meta) = fs::metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            collect_skill_files(&path, depth + 1, out);
        } else if meta.is_file() && path.file_name().and_then(|n| n.to_str()) == Some("SKILL.md") {
            out.push(path);
        }
    }
}

fn read_skill_file(path: &Path, source: EntrySource, root_dir: &Path) -> Option<CatalogEntry> {
    let raw = fs::read_to_string(path).ok()?;
    let normalized = normalize_text(&raw);
    let (meta, body) = parse_frontmatter(&normalized);
    let parent_name = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("skill");
    let name = sanitize_name(meta.get("name").map(String::as_str).unwrap_or(parent_name));
    let summary = meta
        .get("summary")
        .cloned()
        .unwrap_or_else(|| first_non_empty_line(body));
    let tags = parse_tags(meta.get("tags"));
    Some(CatalogEntry {
        name,
        summary,
        tags,
        kind: EntryKind::Skill,
        source,
        path: path.to_path_buf(),
        root_dir: root_dir.to_path_buf(),
        body: body.trim().to_owned(),
    })
}

struct CatalogSourceFile {
    kind: EntryKind,
    source: EntrySource,
    path: PathBuf,
    root_dir: PathBuf,
    stamp: FileStamp,
}

#[cfg(windows)]
fn windows_file_id(file: &fs::File) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    if ok == 0 {
        return None;
    }
    let index = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Some((info.dwVolumeSerialNumber, index))
}

fn stat_file_stamp(path: &Path) -> Option<FileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(FileStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            ino: meta.ino(),
        })
    }
    #[cfg(windows)]
    {
        let file = fs::File::open(path).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(FileStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
            file_id: windows_file_id(&file),
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(FileStamp {
            path: path.to_path_buf(),
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn collect_catalog_sources(workspace: &Path) -> Vec<CatalogSourceFile> {
    let mut sources = Vec::new();
    for (source, dir) in snippets_dirs(workspace).into_iter().rev() {
        if let Ok(entries) = fs::read_dir(&dir) {
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("md"))
                .collect();
            paths.sort();
            for path in paths {
                if let Some(stamp) = stat_file_stamp(&path) {
                    sources.push(CatalogSourceFile {
                        kind: EntryKind::Snippet,
                        source,
                        path,
                        root_dir: dir.clone(),
                        stamp,
                    });
                }
            }
        }
    }

    for (source, dir) in skills_dirs(workspace).into_iter().rev() {
        let mut skill_paths = Vec::new();
        collect_skill_files(&dir, 0, &mut skill_paths);
        skill_paths.sort();
        for path in skill_paths {
            if let Some(stamp) = stat_file_stamp(&path) {
                sources.push(CatalogSourceFile {
                    kind: EntryKind::Skill,
                    source,
                    path,
                    root_dir: dir.clone(),
                    stamp,
                });
            }
        }
    }
    sources
}

fn build_catalog(
    sources: Vec<CatalogSourceFile>,
    fingerprint: CatalogFingerprint,
    generation: u64,
) -> Catalog {
    let mut candidates: Vec<CatalogEntry> = Vec::new();
    for item in sources {
        let parsed = match item.kind {
            EntryKind::Snippet => read_snippet_file(&item.path, item.source, &item.root_dir),
            EntryKind::Skill => read_skill_file(&item.path, item.source, &item.root_dir),
        };
        if let Some(entry) = parsed {
            candidates.push(entry);
        }
    }

    candidates.sort_by(|a, b| {
        b.source
            .cmp(&a.source)
            .then_with(|| match (a.kind, b.kind) {
                (EntryKind::Skill, EntryKind::Snippet) => std::cmp::Ordering::Less,
                (EntryKind::Snippet, EntryKind::Skill) => std::cmp::Ordering::Greater,
                _ => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.name.cmp(&b.name))
    });

    let mut seen_canon: HashSet<PathBuf> = HashSet::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let mut entries: Vec<CatalogEntry> = Vec::new();

    for item in candidates {
        if let Ok(canon) = fs::canonicalize(&item.path) {
            if !seen_canon.insert(canon) {
                continue;
            }
        }
        if !seen_names.insert(item.name.clone()) {
            continue;
        }
        entries.push(item);
    }

    Catalog {
        entries,
        generation,
        fingerprint,
    }
}

pub(crate) fn load_catalog(workspace: &Path, generation: u64) -> Catalog {
    let sources = collect_catalog_sources(workspace);
    let fingerprint = CatalogFingerprint {
        stamps: sources.iter().map(|s| s.stamp.clone()).collect(),
    };
    build_catalog(sources, fingerprint, generation)
}

/// Reloads `current` only if the catalog is uninitialized or any snippet/skill file
/// metadata (`path`, `len`, `modified`, Unix `ino`, Windows `file_id`) changed on disk. Returns `true` if reloaded.
pub(crate) fn reload_catalog_if_stale(workspace: &Path, current: &mut Option<Catalog>) -> bool {
    let sources = collect_catalog_sources(workspace);
    let fingerprint = CatalogFingerprint {
        stamps: sources.iter().map(|s| s.stamp.clone()).collect(),
    };
    if current
        .as_ref()
        .is_some_and(|c| c.fingerprint == fingerprint)
    {
        return false;
    }
    let next_gen = current
        .as_ref()
        .map_or(1, |c| c.generation.saturating_add(1));
    *current = Some(build_catalog(sources, fingerprint, next_gen));
    true
}

pub(crate) fn save_snippet(
    workspace: &Path,
    source: EntrySource,
    name: &str,
    tags: &[String],
    body: &str,
) -> Result<PathBuf, String> {
    let safe_name = sanitize_name(name);
    let dir = match source {
        EntrySource::Global => global_volvoxcode_home().join("snippets"),
        EntrySource::Workspace => workspace.join(".volvoxcode").join("snippets"),
    };
    fs::create_dir_all(&dir).map_err(|e| format!("Failed to create snippets dir: {e}"))?;
    let target = dir.join(format!("{safe_name}.md"));
    let normalized_body = body.replace("\r\n", "\n").replace('\r', "\n");
    if normalized_body.trim().is_empty() {
        return Err("Snippet body cannot be empty".to_owned());
    }
    let tags_line = if tags.is_empty() {
        String::new()
    } else {
        format!("tags: [{}]\n", tags.join(", "))
    };
    let content = format!(
        "---\nname: {safe_name}\n{tags_line}---\n{}\n",
        normalized_body.trim_end()
    );
    atomic_write(&dir, &target, content.as_bytes())?;
    Ok(target)
}

pub(crate) fn delete_snippet(
    workspace: &Path,
    source: EntrySource,
    name: &str,
) -> Result<PathBuf, String> {
    let safe_name = sanitize_name(name);
    let dir = match source {
        EntrySource::Global => global_volvoxcode_home().join("snippets"),
        EntrySource::Workspace => workspace.join(".volvoxcode").join("snippets"),
    };
    let target = dir.join(format!("{safe_name}.md"));
    if !target.exists() {
        return Err(format!("Snippet file does not exist: {}", target.display()));
    }
    fs::remove_file(&target).map_err(|e| format!("Failed to delete snippet file: {e}"))?;
    Ok(target)
}

pub(crate) fn seed_default_snippets(snippets_dir: &Path) -> Result<Vec<PathBuf>, String> {
    fs::create_dir_all(snippets_dir).map_err(|e| format!("Failed to create snippets dir: {e}"))?;
    let mut created = Vec::new();
    for (filename, content) in DEFAULT_SNIPPETS {
        let target = snippets_dir.join(filename);
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        atomic_write(snippets_dir, &target, content.as_bytes())?;
        created.push(target);
    }
    Ok(created)
}

pub(crate) fn atomic_write(dir: &Path, target: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let pid = std::process::id();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = dir.join(format!(".tmp_snippet_{pid}_{seq}.md"));
    let mut file = fs::File::create(&tmp_path)
        .map_err(|e| format!("Failed to create temp snippet file: {e}"))?;
    file.write_all(bytes)
        .map_err(|e| format!("Failed to write temp snippet file: {e}"))?;
    let _ = file.sync_all();
    drop(file);
    fs::rename(&tmp_path, target).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("Failed to replace snippet file: {e}")
    })
}

pub(crate) fn format_skill_metadata_summary(catalog: &Catalog) -> String {
    let skills: Vec<&CatalogEntry> = catalog
        .entries
        .iter()
        .filter(|e| e.kind == EntryKind::Skill)
        .collect();
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from("[AVAILABLE_SKILLS]\n");
    for s in skills {
        out.push_str(&format!(
            "- {} ({}): {}\n",
            s.name,
            s.source.label(),
            s.summary
        ));
    }
    out.push_str("[/AVAILABLE_SKILLS]");
    out
}

pub(crate) fn find_bracketed_hash_spans(
    text: &str,
    literal_ranges: &[Range<usize>],
) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let mut in_fence = false;
    let mut fence_ch = '\0';
    let mut offset = 0;

    for line in text.split_inclusive('\n') {
        let line_start = offset;
        let trimmed = line.trim_start();
        if let Some(ch) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let count = trimmed.chars().take_while(|&c| c == ch).count();
            if count >= 3 {
                if !in_fence {
                    in_fence = true;
                    fence_ch = ch;
                } else if fence_ch == ch {
                    in_fence = false;
                }
                offset += line.len();
                continue;
            }
        }
        if !in_fence {
            let bytes = line.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let abs = line_start + i;
                if is_in_ranges(abs, literal_ranges) {
                    i += 1;
                    continue;
                }
                if bytes[i] == b'#' {
                    let at_boundary = i == 0 || bytes[i - 1].is_ascii_whitespace();
                    let is_escape =
                        bytes.get(i + 1) == Some(&b'#') && bytes.get(i + 2) == Some(&b'[');
                    if at_boundary && !is_escape && bytes.get(i + 1) == Some(&b'[') {
                        if let Some(rel_end) = line[i + 2..].find(']') {
                            let name = &line[i + 2..i + 2 + rel_end];
                            if !name.is_empty()
                                && !name.contains('[')
                                && !name.contains(char::is_whitespace)
                            {
                                let end = abs + 2 + rel_end + 1;
                                if !is_in_ranges(end.saturating_sub(1), literal_ranges) {
                                    spans.push(abs..end);
                                    i += 2 + rel_end + 1;
                                    continue;
                                }
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        offset += line.len();
    }
    spans
}

fn is_in_ranges(pos: usize, ranges: &[Range<usize>]) -> bool {
    ranges.iter().any(|r| r.start <= pos && pos < r.end)
}

pub(crate) fn parse_hash_at_cursor(
    text: &str,
    cursor: usize,
    literal_ranges: &[Range<usize>],
) -> Option<HashQuery> {
    let cursor = cursor.min(text.len());
    if is_in_ranges(cursor.saturating_sub(1), literal_ranges) && cursor > 0 {
        return None;
    }
    let prefix = &text[..cursor];
    let line_start = prefix.rfind('\n').map_or(0, |i| i + 1);
    let line = &prefix[line_start..];
    let hash_rel = line.rfind('#')?;
    let hash_abs = line_start + hash_rel;
    if is_in_ranges(hash_abs, literal_ranges) {
        return None;
    }
    let at_boundary = hash_rel == 0 || line.as_bytes()[hash_rel - 1].is_ascii_whitespace();
    if !at_boundary {
        return None;
    }
    let after = &prefix[hash_abs + 1..];
    if after.starts_with("#[") {
        return None;
    }
    let (bracketed, query) = if let Some(q) = after.strip_prefix('[') {
        if q.contains(']') || q.contains('[') {
            return None;
        }
        (true, q.to_owned())
    } else {
        (false, after.to_owned())
    };
    if query.contains(char::is_whitespace) {
        return None;
    }
    Some(HashQuery {
        start: hash_abs,
        end: cursor,
        query,
        bracketed,
    })
}

pub(crate) fn filter_catalog<'a>(
    catalog: &'a Catalog,
    query: &str,
    limit: usize,
    recent: &[String],
) -> Vec<&'a CatalogEntry> {
    let q = query.trim().to_ascii_lowercase();
    let recency_rank =
        |name: &str| -> usize { recent.iter().position(|r| r == name).unwrap_or(usize::MAX) };
    let mut scored: Vec<(i64, &CatalogEntry)> = catalog
        .entries
        .iter()
        .filter_map(|entry| {
            if q.is_empty() {
                return Some((0, entry));
            }
            let name_l = entry.name.to_ascii_lowercase();
            let detail_match = match entry.kind {
                EntryKind::Skill => entry.summary.to_ascii_lowercase().contains(&q),
                EntryKind::Snippet => entry.body.to_ascii_lowercase().contains(&q),
            };
            let tags_match = entry
                .tags
                .iter()
                .any(|t| t.to_ascii_lowercase().contains(&q));
            if name_l == q {
                Some((1000, entry))
            } else if name_l.starts_with(&q) {
                Some((700, entry))
            } else if name_l.contains(&q) {
                Some((500, entry))
            } else if tags_match {
                Some((300, entry))
            } else if detail_match {
                Some((150, entry))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| recency_rank(&a.1.name).cmp(&recency_rank(&b.1.name)))
            .then_with(|| a.1.name.cmp(&b.1.name))
    });
    scored.into_iter().take(limit).map(|(_, e)| e).collect()
}

/// Stage 1 preprocessor (runs before `@[...]` attachment parsing, like a C macro pass):
/// - Expands `#[snippet]` tokens inline (recursively up to `MAX_EXPAND_DEPTH`), so `@[git:staged+]`
///   and `@[path]` inside snippets are parsed and attached by `input::prepare_with_literals`.
/// - Keeps `#[skill]` tokens inline and collects rendered `[SKILL ...]` blocks separately so they
///   are appended *after* attachment parsing (never triggering accidental file uploads from skill docs).
/// - Shifts `literal_ranges` so pasted byte offsets remain aligned with the expanded `text`.
pub(crate) fn preprocess_prompt(
    text: &str,
    catalog: &Catalog,
    literal_ranges: &[Range<usize>],
) -> PreprocessedPrompt {
    let mut visited = HashSet::new();
    let mut warnings = Vec::new();
    let mut injected_skills = Vec::new();
    let mut skill_blocks = Vec::new();
    let mut used_entries = Vec::new();
    let (mut expanded_text, replacements) = preprocess_inner(
        text,
        catalog,
        literal_ranges,
        0,
        &mut visited,
        &mut warnings,
        &mut injected_skills,
        &mut skill_blocks,
        &mut used_entries,
    );
    if expanded_text.len() > MAX_EXPANDED_BYTES {
        let mut end = MAX_EXPANDED_BYTES;
        while !expanded_text.is_char_boundary(end) {
            end = end.saturating_sub(1);
        }
        warnings.push(format!(
            "Expanded prompt truncated at {MAX_EXPANDED_BYTES} bytes"
        ));
        expanded_text.truncate(end);
    }
    let shifted_literals =
        crate::input::shift_ranges(literal_ranges, &replacements, expanded_text.len());
    PreprocessedPrompt {
        text: expanded_text,
        literal_ranges: shifted_literals,
        replacements,
        skill_blocks,
        warnings,
        injected_skills,
        used_entries,
    }
}

/// Maps bare `@target` promotion byte ranges from `preprocessed.text` back to the
/// original draft coordinates, ignoring promotions that originated inside expanded snippets.
pub(crate) fn map_promotions_to_source(
    promotions: &[Range<usize>],
    preprocessed: &PreprocessedPrompt,
) -> Vec<Range<usize>> {
    promotions
        .iter()
        .filter_map(|promo| {
            let mut delta: isize = 0;
            for (orig_span, repl_len) in &preprocessed.replacements {
                let expanded_start = (orig_span.start as isize + delta) as usize;
                let expanded_end = expanded_start + repl_len;
                if expanded_end <= promo.start {
                    delta += *repl_len as isize - (orig_span.end - orig_span.start) as isize;
                } else if expanded_start < promo.end {
                    return None;
                } else {
                    break;
                }
            }
            let src_start = (promo.start as isize - delta).max(0) as usize;
            let src_end = (promo.end as isize - delta).max(0) as usize;
            (src_start < src_end).then_some(src_start..src_end)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn preprocess_inner(
    text: &str,
    catalog: &Catalog,
    literal_ranges: &[Range<usize>],
    depth: usize,
    visited: &mut HashSet<String>,
    warnings: &mut Vec<String>,
    injected_skills: &mut Vec<String>,
    skill_blocks: &mut Vec<String>,
    used_entries: &mut Vec<String>,
) -> (String, Vec<(Range<usize>, usize)>) {
    let spans = find_bracketed_hash_spans(text, literal_ranges);
    if spans.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let mut out = String::with_capacity(text.len());
    let mut replacements: Vec<(Range<usize>, usize)> = Vec::new();
    let mut last = 0;

    for span in spans {
        out.push_str(&text[last..span.start]);
        let token = &text[span.start..span.end];
        let name = token
            .strip_prefix("#[")
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or("");
        match catalog.find(name) {
            Some(_entry) if visited.contains(name) => {
                warnings.push(format!("Skipped cyclic #[{name}] reference"));
                out.push_str(token);
            }
            Some(_entry) if depth >= MAX_EXPAND_DEPTH => {
                warnings.push(format!("Skipped #[{name}] (max expansion depth reached)"));
                out.push_str(token);
            }
            Some(entry) => {
                if depth == 0 {
                    used_entries.push(entry.name.clone());
                }
                match entry.kind {
                    EntryKind::Snippet => {
                        visited.insert(name.to_owned());
                        let (nested_text, _) = preprocess_inner(
                            &entry.body,
                            catalog,
                            &[],
                            depth + 1,
                            visited,
                            warnings,
                            injected_skills,
                            skill_blocks,
                            used_entries,
                        );
                        visited.remove(name);
                        replacements.push((span.clone(), nested_text.len()));
                        out.push_str(&nested_text);
                    }
                    EntryKind::Skill => {
                        if !injected_skills.iter().any(|n| n == name) {
                            injected_skills.push(name.to_owned());
                            let refs = validate_skill_references(entry);
                            warnings.extend(refs.warnings);
                            let mut block = format!(
                                "[SKILL name=\"{}\" source=\"{}\"]\n{}\n[/SKILL]",
                                entry.name,
                                entry.source.label(),
                                entry.body
                            );
                            if !refs.inlined.is_empty() {
                                block.push_str(&format!(
                                    "\n[SKILL_REFS]\n{}\n[/SKILL_REFS]",
                                    refs.inlined
                                ));
                            }
                            skill_blocks.push(block);
                        }
                        out.push_str(token);
                    }
                }
            }
            None => {
                warnings.push(format!("Unknown #[{name}] reference left as literal"));
                out.push_str(token);
            }
        }
        last = span.end;
    }
    out.push_str(&text[last..]);
    (out, replacements)
}

struct SkillRefsResult {
    inlined: String,
    warnings: Vec<String>,
}

fn validate_skill_references(entry: &CatalogEntry) -> SkillRefsResult {
    let mut warnings = Vec::new();
    let mut inlined = Vec::new();
    let skill_dir = entry.path.parent().unwrap_or(&entry.root_dir);
    let Ok(root_canon) = fs::canonicalize(skill_dir) else {
        return SkillRefsResult {
            inlined: String::new(),
            warnings,
        };
    };
    let mut seen = BTreeSet::new();
    for line in entry.body.lines() {
        let Some(idx) = line.find("./") else {
            continue;
        };
        let rest = &line[idx..];
        let rel: String = rest
            .chars()
            .take_while(|c| !c.is_whitespace() && !matches!(c, ')' | ']' | '"' | '`' | '\''))
            .collect();
        if rel.is_empty() || !seen.insert(rel.clone()) {
            continue;
        }
        let candidate = skill_dir.join(&rel);
        let Ok(canon) = fs::canonicalize(&candidate) else {
            warnings.push(format!("Skill {} reference missing: {rel}", entry.name));
            continue;
        };
        if !canon.starts_with(&root_canon) {
            warnings.push(format!(
                "Blocked skill {} reference escaping root: {rel}",
                entry.name
            ));
            continue;
        }
        if let Ok(content) = fs::read_to_string(&canon) {
            let norm = normalize_text(&content);
            inlined.push(format!("--- {rel} ---\n{}", norm.trim()));
        }
    }
    SkillRefsResult {
        inlined: inlined.join("\n"),
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_bracketed_hash_spans_and_skips_escape_and_fences() {
        let text = "##[literal]\n#[review]\n```rust\n#[inside_fence]\n```\na#[not_trigger]";
        let spans = find_bracketed_hash_spans(text, &[]);
        assert_eq!(spans.len(), 1);
        assert_eq!(&text[spans[0].clone()], "#[review]");
    }

    #[test]
    fn preprocesses_snippets_blocks_cycles_collects_skills_and_shifts_literals() {
        let catalog = Catalog {
            generation: 1,
            fingerprint: CatalogFingerprint::default(),
            entries: vec![
                CatalogEntry {
                    name: "a".into(),
                    summary: String::new(),
                    tags: vec![],
                    kind: EntryKind::Snippet,
                    source: EntrySource::Workspace,
                    path: PathBuf::from("/tmp/a.md"),
                    root_dir: PathBuf::from("/tmp"),
                    body: "hello #[b]".into(),
                },
                CatalogEntry {
                    name: "b".into(),
                    summary: String::new(),
                    tags: vec![],
                    kind: EntryKind::Snippet,
                    source: EntrySource::Global,
                    path: PathBuf::from("/tmp/b.md"),
                    root_dir: PathBuf::from("/tmp"),
                    body: "world #[a] #[sec]".into(),
                },
                CatalogEntry {
                    name: "sec".into(),
                    summary: "security".into(),
                    tags: vec![],
                    kind: EntryKind::Skill,
                    source: EntrySource::Workspace,
                    path: PathBuf::from("/tmp/sec/SKILL.md"),
                    root_dir: PathBuf::from("/tmp"),
                    body: "check auth".into(),
                },
            ],
        };
        let pasted = "#[a] @[pasted]";
        let text = format!("Run #[a] {pasted}");
        let start = text.rfind(pasted).unwrap();
        let pasted_range = start..start + pasted.len();
        let res = preprocess_prompt(&text, &catalog, std::slice::from_ref(&pasted_range));
        assert_eq!(res.text, "Run hello world #[a] #[sec] #[a] @[pasted]");
        assert_eq!(res.literal_ranges.len(), 1);
        assert_eq!(&res.text[res.literal_ranges[0].clone()], pasted);
        assert_eq!(res.skill_blocks.len(), 1);
        assert!(res.skill_blocks[0].contains("[SKILL name=\"sec\""));
        assert!(res.skill_blocks[0].contains("check auth"));
        assert!(res.warnings.iter().any(|w| w.contains("cyclic")));
        assert_eq!(res.used_entries, vec!["a".to_owned()]);

        // Empty query puts most recently used entry first; tied query scores break by recency.
        let ordered = filter_catalog(&catalog, "", 10, &["sec".into(), "b".into()]);
        assert_eq!(
            ordered.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["sec", "b", "a"]
        );
        let tied = filter_catalog(&catalog, "s", 10, &["sec".into(), "b".into()]);
        assert_eq!(
            tied.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
            vec!["sec", "b"]
        );

        // Promotions inside an expanded snippet are ignored; promotions after it map back to draft bytes.
        let src = "Run #[a] @file.rs";
        let pre = preprocess_prompt(src, &catalog, &[]);
        let inner_promo_start = pre.text.find("hello").unwrap();
        let outer_promo_start = pre.text.find("@file.rs").unwrap();
        let mapped = map_promotions_to_source(
            &[
                inner_promo_start..inner_promo_start + 5,
                outer_promo_start..outer_promo_start + "@file.rs".len(),
            ],
            &pre,
        );
        let src_start = src.find("@file.rs").unwrap();
        assert_eq!(mapped, vec![src_start..src_start + "@file.rs".len()]);
    }

    #[test]
    fn seeds_bundled_default_snippets_without_overwriting_existing_files() {
        let snippets_dir = tempfile::tempdir().unwrap();

        // Existing user snippet with the same filename is preserved.
        let staged_path = snippets_dir.path().join("review-staged.md");
        let custom = "---\nname: review-staged\n---\ncustom body\n";
        fs::write(&staged_path, custom).unwrap();

        let created = seed_default_snippets(snippets_dir.path()).unwrap();
        assert_eq!(created, vec![snippets_dir.path().join("review-diff.md")]);
        assert_eq!(fs::read_to_string(&staged_path).unwrap(), custom);

        // On a fresh directory, both bundled snippets are created and parse cleanly.
        let fresh_snippets_dir = tempfile::tempdir().unwrap();
        let seeded = seed_default_snippets(fresh_snippets_dir.path()).unwrap();
        assert_eq!(seeded.len(), 2);

        for (filename, expected_name, expected_mention) in [
            ("review-staged.md", "review-staged", "@[git:staged+]"),
            ("review-diff.md", "review-diff", "@[git:diff+]"),
        ] {
            let entry = read_snippet_file(
                &fresh_snippets_dir.path().join(filename),
                EntrySource::Global,
                fresh_snippets_dir.path(),
            )
            .expect("bundled snippet should parse");
            assert_eq!(entry.name, expected_name);
            assert_eq!(entry.tags, vec!["review", "git"]);
            assert!(entry.body.starts_with(expected_mention));
            assert!(entry.body.contains("cite file:line evidence by severity"));
            assert!(entry.body.contains("[UNVERIFIED]"));
        }

        // Fails cleanly if target path cannot be used as a directory.
        let fail_parent = tempfile::tempdir().unwrap();
        let blocker_file = fail_parent.path().join("not-a-dir");
        fs::write(&blocker_file, "x").unwrap();
        assert!(seed_default_snippets(&blocker_file).is_err());
    }
}
