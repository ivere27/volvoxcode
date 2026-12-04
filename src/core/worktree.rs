//! Git Worktree isolation manager for parallel coding sessions.
//!
//! Worktrees are stored outside the main repository at:
//!   `<worktree_base>/<workspace_id>/<wt_id>`
//! where `<worktree_base>` is `$VOLVOXCODE_WORKTREE_ROOT` if set, else `<VOLVOXCODE_HOME>/worktrees`.
//! This keeps the main repo working tree and `.gitignore` untouched and prevents
//! `SHARED_DIR` <-> worktree boundary overlap.
//!
//! All host `git` invocations pass `-c core.hooksPath=/dev/null -c core.fsmonitor=false
//! -c core.pager=cat -c protocol.ext.allow=never` for defense-in-depth against malicious repos.

use crate::domain::{Result, ServiceError};
use crate::store::Store;
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

pub const DEFAULT_WORKTREE_KEEP_COUNT: usize = 15;

#[derive(Debug, Clone)]
pub struct WorktreeHandle {
    pub path: PathBuf,
    pub branch: String,
}

/// Builds a `git` command with defense-in-depth flags preventing hook/fsmonitor/pager/ext execution.
pub(crate) fn safe_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.pager=cat",
        "-c",
        "protocol.ext.allow=never",
    ])
    .current_dir(dir);
    cmd
}

/// Resolves the managed worktree base directory (`$VOLVOXCODE_WORKTREE_ROOT` or `<volvoxcode_home>/worktrees`).
pub fn worktree_base_dir(volvoxcode_home: &Path) -> PathBuf {
    if let Ok(override_root) = std::env::var("VOLVOXCODE_WORKTREE_ROOT") {
        let trimmed = override_root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    volvoxcode_home.join("worktrees")
}

/// Creates a dedicated git worktree at `<worktree_base>/<workspace_id>/<wt_id>`
/// on branch `volvox/<wt_id>`.
pub fn create_worktree_in_base(
    workspace_root: &Path,
    workspace_id: &str,
    wt_id: &str,
    worktree_base: &Path,
) -> Result<WorktreeHandle> {
    let git_check = safe_git(workspace_root)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map_err(|e| ServiceError::invalid(format!("git not available: {e}")))?;
    if !git_check.status.success() {
        return Err(ServiceError::invalid(
            "GIT_WORKTREE isolation requires a git repository workspace",
        ));
    }

    let safe_ws: String = workspace_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let ws_dir = worktree_base.join(if safe_ws.is_empty() {
        "default"
    } else {
        safe_ws.as_str()
    });
    std::fs::create_dir_all(&ws_dir).map_err(ServiceError::storage)?;

    // Prevent macOS Spotlight from indexing ephemeral worktrees.
    #[cfg(target_os = "macos")]
    {
        let marker = worktree_base.join(".metadata_never_index");
        if !marker.exists() {
            let _ = std::fs::write(&marker, b"");
        }
    }

    let path = ws_dir.join(wt_id);
    let branch = format!("volvox/{wt_id}");
    let out = safe_git(workspace_root)
        .args(["worktree", "add", "-b", &branch])
        .arg(&path)
        .arg("HEAD")
        .output()
        .map_err(ServiceError::storage)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ServiceError::conflict(format!(
            "git worktree add failed: {}",
            stderr.trim()
        )));
    }
    Ok(WorktreeHandle { path, branch })
}

/// Prunes orphaned, broken, or excess inactive worktree directories under `worktree_base`.
///
/// - Never removes worktrees referenced by active (non-archived) SQLite sessions.
/// - Removes directories not referenced by any session, or whose source repo no longer exists.
/// - Runs `git worktree prune` on existing source repos.
/// - Enforces `keep_count` on archived/inactive worktrees (oldest first, protecting dirty checkouts).
pub fn prune_worktrees(store: &Store, worktree_base: &Path, keep_count: usize) -> u64 {
    if !worktree_base.is_dir() {
        return 0;
    }

    let sessions = store
        .list_sessions(&crate::rpc::pb::ListSessionsRequest {
            workspace_id: None,
            include_archived: true,
            limit: 500,
            cursor: None,
        })
        .unwrap_or_default();

    let mut active_paths: HashSet<PathBuf> = HashSet::new();
    let mut archived_paths: HashSet<PathBuf> = HashSet::new();
    for s in &sessions {
        if let Some(wt) = s.worktree_path.as_deref() {
            let p = PathBuf::from(wt);
            let canon = std::fs::canonicalize(&p).unwrap_or(p);
            if s.status == crate::rpc::pb::SessionStatus::Archived as i32 {
                archived_paths.insert(canon);
            } else {
                active_paths.insert(canon);
            }
        }
    }

    let mut pruned: u64 = 0;
    let mut archived_candidates: Vec<(SystemTime, PathBuf)> = Vec::new();

    if let Ok(ws_entries) = std::fs::read_dir(worktree_base) {
        for ws_entry in ws_entries.flatten() {
            let ws_path = ws_entry.path();
            if !ws_path.is_dir() {
                continue;
            }
            if let Ok(wt_entries) = std::fs::read_dir(&ws_path) {
                for wt_entry in wt_entries.flatten() {
                    let wt_path = wt_entry.path();
                    if !wt_path.is_dir() {
                        continue;
                    }
                    let canon = std::fs::canonicalize(&wt_path).unwrap_or_else(|_| wt_path.clone());
                    if active_paths.contains(&canon) {
                        continue;
                    }

                    // Check if source repo still exists (parse `.git` gitdir pointer)
                    let broken = is_broken_worktree(&wt_path);
                    if broken || !archived_paths.contains(&canon) {
                        // Orphaned or broken checkout -> remove immediately
                        if std::fs::remove_dir_all(&wt_path).is_ok() {
                            pruned += 1;
                        }
                    } else {
                        // Archived session worktree: candidate for keep_count eviction if clean
                        let has_changes = worktree_changed_files(&wt_path)
                            .map(|v| !v.is_empty())
                            .unwrap_or(false);
                        if !has_changes {
                            let mtime = std::fs::metadata(&wt_path)
                                .and_then(|m| m.modified())
                                .unwrap_or(SystemTime::UNIX_EPOCH);
                            archived_candidates.push((mtime, wt_path));
                        }
                    }
                }
            }
            // Remove empty workspace bucket directories
            if std::fs::read_dir(&ws_path)
                .map(|mut it| it.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&ws_path);
            }
        }
    }

    // Enforce keep_count on clean archived worktrees (evict oldest first).
    if archived_candidates.len() > keep_count {
        archived_candidates.sort_by_key(|(mtime, _)| *mtime);
        let to_remove = archived_candidates.len() - keep_count;
        for (_, path) in archived_candidates.into_iter().take(to_remove) {
            if std::fs::remove_dir_all(&path).is_ok() {
                pruned += 1;
            }
        }
    }

    // Run `git worktree prune` on existing coding workspaces so git metadata stays clean.
    if let Ok(workspaces) = store.list_workspaces(true) {
        for ws in workspaces {
            if let Some(root) = ws.root_path.as_deref() {
                let p = Path::new(root);
                if p.is_dir() {
                    let _ = safe_git(p).args(["worktree", "prune"]).output();
                }
            }
        }
    }

    pruned
}

fn is_broken_worktree(wt_path: &Path) -> bool {
    let dot_git = wt_path.join(".git");
    let Ok(content) = std::fs::read_to_string(&dot_git) else {
        return true;
    };
    let Some(gitdir) = content
        .lines()
        .find_map(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)
    else {
        return true;
    };
    !Path::new(gitdir).exists()
}

/// Returns the unified diff of changes in a worktree relative to HEAD (staged + unstaged + untracked).
pub fn worktree_diff(worktree_path: &Path) -> Result<String> {
    let out = safe_git(worktree_path)
        .args(["diff", "HEAD"])
        .output()
        .map_err(ServiceError::storage)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ServiceError::invalid(format!(
            "git diff failed: {}",
            stderr.trim()
        )));
    }
    let mut diff = String::from_utf8_lossy(&out.stdout).into_owned();

    // Also include untracked non-ignored files so newly created files appear in session diffs.
    if let Ok(untracked_out) = safe_git(worktree_path)
        .args(["ls-files", "--others", "--exclude-standard", "-z"])
        .output()
    {
        if untracked_out.status.success() {
            const MAX_UNTRACKED_DIFF_FILES: usize = 64;
            const MAX_UNTRACKED_DIFF_BYTES: usize = 512 * 1024;
            let mut appended = 0usize;
            for raw in untracked_out
                .stdout
                .split(|b| *b == 0)
                .filter(|s| !s.is_empty())
                .take(MAX_UNTRACKED_DIFF_FILES)
            {
                let rel = String::from_utf8_lossy(raw);
                if appended >= MAX_UNTRACKED_DIFF_BYTES {
                    break;
                }
                if let Ok(file_diff) = safe_git(worktree_path)
                    .args(["diff", "--no-index", "--", "/dev/null", rel.as_ref()])
                    .output()
                {
                    let code = file_diff.status.code().unwrap_or(2);
                    if (code == 0 || code == 1) && !file_diff.stdout.is_empty() {
                        if !diff.is_empty() && !diff.ends_with('\n') {
                            diff.push('\n');
                        }
                        let chunk = String::from_utf8_lossy(&file_diff.stdout);
                        appended += chunk.len();
                        diff.push_str(&chunk);
                    }
                }
            }
        }
    }
    Ok(diff)
}

/// Lists modified/untracked files inside a git worktree using NUL-delimited porcelain output.
pub fn worktree_changed_files(worktree_path: &Path) -> Result<Vec<String>> {
    let out = safe_git(worktree_path)
        .args(["status", "--porcelain", "-z", "-uall"])
        .output()
        .map_err(ServiceError::storage)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ServiceError::invalid(format!(
            "git status failed: {}",
            stderr.trim()
        )));
    }
    Ok(parse_porcelain_z(&out.stdout))
}

/// Parses `git status --porcelain -z` bytes into normalized repository-relative file paths.
pub(crate) fn parse_porcelain_z(raw: &[u8]) -> Vec<String> {
    let mut files = Vec::new();
    let mut iter = raw.split(|b| *b == 0);
    while let Some(entry) = iter.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            let _ = iter.next();
        }
        if !path.is_empty() {
            files.push(path);
        }
    }
    files
}

/// Commits any pending changes on the worktree branch and merges it into the main workspace branch.
/// Returns `(merged, summary, conflict_files, commit_sha)`.
pub fn merge_worktree(
    workspace_root: &Path,
    worktree_path: &Path,
    branch: &str,
    commit_message: Option<&str>,
    strategy: crate::rpc::pb::MergeStrategy,
) -> Result<(bool, String, Vec<String>, Option<String>)> {
    let changed = worktree_changed_files(worktree_path)?;
    let msg = commit_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("volvox: merge session worktree");
    if !changed.is_empty() {
        let add = safe_git(worktree_path)
            .args(["add", "-A"])
            .output()
            .map_err(ServiceError::storage)?;
        if !add.status.success() {
            return Err(ServiceError::invalid(format!(
                "git add failed: {}",
                String::from_utf8_lossy(&add.stderr).trim()
            )));
        }
        let commit = safe_git(worktree_path)
            .args(["commit", "-m", msg])
            .output()
            .map_err(ServiceError::storage)?;
        if !commit.status.success() {
            return Err(ServiceError::invalid(format!(
                "git commit failed: {}",
                String::from_utf8_lossy(&commit.stderr).trim()
            )));
        }
    }
    let merge = match strategy {
        crate::rpc::pb::MergeStrategy::Squash => safe_git(workspace_root)
            .args(["merge", "--squash", branch])
            .output()
            .map_err(ServiceError::storage)?,
        crate::rpc::pb::MergeStrategy::FfOnly => safe_git(workspace_root)
            .args(["merge", "--ff-only", branch])
            .output()
            .map_err(ServiceError::storage)?,
        crate::rpc::pb::MergeStrategy::Merge | crate::rpc::pb::MergeStrategy::Unspecified => {
            let merge_msg = commit_message
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Merge {branch}"));
            safe_git(workspace_root)
                .args(["merge", "--no-ff", branch, "-m", &merge_msg])
                .output()
                .map_err(ServiceError::storage)?
        }
    };
    if merge.status.success() {
        if strategy == crate::rpc::pb::MergeStrategy::Squash {
            let squash_commit = safe_git(workspace_root)
                .args(["commit", "-m", msg])
                .output()
                .map_err(ServiceError::storage)?;
            if !squash_commit.status.success() {
                let stderr = String::from_utf8_lossy(&squash_commit.stderr)
                    .trim()
                    .to_string();
                return Ok((false, stderr, Vec::new(), None));
            }
        }
        let sha = safe_git(workspace_root)
            .args(["rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty());
        let summary = String::from_utf8_lossy(&merge.stdout).trim().to_string();
        return Ok((
            true,
            if summary.is_empty() {
                format!("Merged branch {branch}")
            } else {
                summary
            },
            Vec::new(),
            sha,
        ));
    }
    let conflicts_out = safe_git(workspace_root)
        .args(["diff", "--name-only", "--diff-filter=U"])
        .output()
        .ok();
    let conflict_files: Vec<String> = conflicts_out
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if strategy == crate::rpc::pb::MergeStrategy::Squash {
        let reset = safe_git(workspace_root).args(["reset", "--merge"]).status();
        if !reset.map(|s| s.success()).unwrap_or(false) {
            let _ = safe_git(workspace_root)
                .args(["reset", "--hard", "HEAD"])
                .status();
        }
    } else {
        let abort = safe_git(workspace_root).args(["merge", "--abort"]).status();
        if !abort.map(|s| s.success()).unwrap_or(false) {
            let _ = safe_git(workspace_root).args(["reset", "--merge"]).status();
        }
    }
    let stderr = String::from_utf8_lossy(&merge.stderr).trim().to_string();
    Ok((false, stderr, conflict_files, None))
}

/// Removes a session worktree and its temporary branch (best-effort cleanup on delete/archive).
pub fn remove_worktree(workspace_root: &Path, worktree_path: &Path, branch: Option<&str>) {
    let _ = safe_git(workspace_root)
        .args(["worktree", "remove", "--force"])
        .arg(worktree_path)
        .status();
    if worktree_path.exists() {
        let _ = std::fs::remove_dir_all(worktree_path);
    }
    if let Some(b) = branch {
        let _ = safe_git(workspace_root).args(["branch", "-D", b]).status();
    }
}
