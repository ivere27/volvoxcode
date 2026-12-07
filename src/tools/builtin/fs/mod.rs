//! Workspace filesystem tools (`fs_read` and `fs_edit` packs) plus shared file walking helpers.

pub mod edit_file;
pub mod find_files;
pub mod grep;
pub mod read_file;
pub mod write_file;

pub use edit_file::{EditFileArgs, EditFileTool};
pub use find_files::{FindFilesArgs, FindFilesTool};
pub use grep::{compile_grep_regex, GrepOutputMode, GrepSearchArgs, GrepSearchTool};
pub use read_file::{ReadFileArgs, ReadFileTool};
pub use write_file::{WriteFileArgs, WriteFileTool};

#[cfg(feature = "tree-sitter")]
use std::fs;
#[cfg(feature = "tree-sitter")]
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::agent::cancel::CancelToken;
use crate::agent::sandbox::WorkspaceJail;
#[cfg(feature = "tree-sitter")]
use crate::tools::ToolError;

pub(crate) const MAX_TEXT_FILE_BYTES: u64 = 16 * 1024 * 1024;

#[cfg(feature = "tree-sitter")]
pub(crate) fn read_text(path: &Path) -> Result<String, ToolError> {
    if !fs::metadata(path)
        .map_err(|e| ToolError::exec(e.to_string()))?
        .is_file()
    {
        return Err(ToolError::exec("text tools require a regular file"));
    }
    let file = fs::File::open(path)
        .map_err(|e| ToolError::exec(format!("read '{}': {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| ToolError::exec(e.to_string()))?;
    if !meta.is_file() || meta.len() > MAX_TEXT_FILE_BYTES {
        return Err(ToolError::exec(
            "text tools require a regular UTF-8 file of at most 16 MiB",
        ));
    }
    let mut text = String::new();
    file.take(MAX_TEXT_FILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| ToolError::exec(e.to_string()))?;
    if text.len() as u64 > MAX_TEXT_FILE_BYTES {
        return Err(ToolError::exec("file grew beyond 16 MiB"));
    }
    Ok(text)
}

pub(crate) fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        ".git" | "target" | "node_modules" | ".idea" | ".vscode" | "__pycache__" | ".next" | "dist"
    )
}

pub(crate) fn wildcard_match(pattern: &str, text: &str) -> bool {
    let p = pattern.to_ascii_lowercase();
    let t = text.to_ascii_lowercase();
    if p.is_empty() || p == "*" {
        return true;
    }
    if !p.contains('*') && !p.contains('?') {
        return t.contains(&p);
    }
    let p_chars: Vec<char> = p.chars().collect();
    let t_chars: Vec<char> = t.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None::<usize>, 0usize);

    while ti < t_chars.len() {
        if pi < p_chars.len() && (p_chars[pi] == '?' || p_chars[pi] == t_chars[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p_chars.len() && p_chars[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p_chars.len() && p_chars[pi] == '*' {
        pi += 1;
    }
    pi == p_chars.len()
}

/// Walks `dir` like ripgrep `--hidden`: honors `.gitignore` (also outside git repos and from
/// parent directories), `.ignore`, `.git/info/exclude`, and the global git excludes file;
/// includes dotfiles except `.git`. Results are in deterministic sorted depth-first order.
pub(crate) fn collect_workspace_files(
    root: &Path,
    dir: &Path,
    pattern: &str,
    max_results: usize,
    cancel: &CancelToken,
    jail: Option<&WorkspaceJail>,
    out: &mut Vec<PathBuf>,
) {
    let jail_for_filter = jail.cloned();
    let walker = ignore::WalkBuilder::new(dir)
        .hidden(false)
        .follow_links(false)
        .require_git(false)
        .sort_by_file_name(|a, b| a.cmp(b))
        .filter_entry(move |e| {
            if e.file_type().is_some_and(|t| t.is_dir())
                && is_ignored_dir(&e.file_name().to_string_lossy())
            {
                return false;
            }
            if let Some(j) = &jail_for_filter {
                if !j.allows_walk_entry(e.path()) {
                    return false;
                }
            }
            true
        })
        .build();
    for entry in walker.flatten() {
        if out.len() >= max_results || cancel.is_cancelled() {
            break;
        }
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let fname = path
            .file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default();
        if wildcard_match(pattern, &rel) || wildcard_match(pattern, &fname) {
            out.push(path);
        }
    }
}
