//! In-process `WorkspaceJail` for file, search, and AST tools:
//! - Fail-closed canonical workspace root
//! - Built-in sensitive credential deny-read list (logical + canonical symlink targets)
//! - Built-in VCS & agent metadata write protection (including `GIT_WORKTREE` `.git` pointer file)
//! - Linux `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` with runtime probe + `O_NOFOLLOW` fallback
//! - Atomic `renameat` write with `st_nlink > 1` hardlink guard
//! - `WalkBuilder` entry filter

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use crate::rpc::pb::EscalationKind;

use super::policy::{ExecutionPolicy, ReadBoundary, SandboxMode, SharedExecutionPolicy};

/// Built-in sensitive credential paths relative to `$HOME` that are ALWAYS denied for reads
/// unless `--yolo` is active.
pub const BUILTIN_DENY_HOME_REL_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".netrc",
    ".git-credentials",
    ".docker/config.json",
    ".npmrc",
    ".pypirc",
    ".config/gh",
];

/// Workspace-relative subpaths write-protected when `!allow_vcs_metadata_write && !policy.is_yolo()`.
pub const PROTECTED_VCS_AND_AGENT_SUBPATHS: &[&str] = &[
    ".git/hooks",
    ".git/config",
    ".volvox",
    ".agents",
    ".claude",
    ".codex",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathAccessMode {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathAccessVerdict {
    Allowed(PathBuf),
    NeedsEscalation {
        kind: EscalationKind,
        target_resource: String,
        reason: String,
    },
    DeniedHard {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JailError {
    DeniedHard(String),
    NeedsEscalation {
        kind: EscalationKind,
        target_resource: String,
        reason: String,
    },
    Io(String),
}

impl JailError {
    pub fn into_tool_error(self) -> String {
        match self {
            Self::DeniedHard(r) => r,
            Self::NeedsEscalation {
                target_resource,
                reason,
                ..
            } => format!("escalation required for '{target_resource}': {reason}"),
            Self::Io(e) => e,
        }
    }
}

/// Collects built-in sensitive deny-read paths (both logical paths and canonical symlink targets,
/// guarded so symlinks pointing to `/` or `$HOME` never over-mask the entire home directory).
pub fn builtin_sensitive_deny_paths(volvoxcode_home: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(vxc_home) = volvoxcode_home {
        push_path_and_canonical(&mut out, vxc_home, None);
    }
    if let Some(home) = user_home_dir() {
        let canon_home = fs::canonicalize(&home).ok();
        for rel in BUILTIN_DENY_HOME_REL_PATHS {
            let logical = home.join(rel);
            push_path_and_canonical(&mut out, &logical, canon_home.as_deref());
        }
    }
    out
}

fn push_path_and_canonical(out: &mut Vec<PathBuf>, logical: &Path, canon_home: Option<&Path>) {
    let norm = normalize_lexical(logical);
    if !out.contains(&norm) {
        out.push(norm.clone());
    }
    if let Ok(canon) = fs::canonicalize(logical) {
        // Guard against dotfiles symlink pointing to `/` or `$HOME` itself.
        let is_root = canon.parent().is_none();
        let is_home = canon_home.is_some_and(|h| h == canon);
        if !is_root && !is_home && !out.contains(&canon) {
            out.push(canon);
        }
    }
}

pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

#[derive(Debug, Clone)]
pub struct WorkspaceJail {
    canon_root: PathBuf,
    policy: SharedExecutionPolicy,
    volvoxcode_home: Option<PathBuf>,
    session_tmp_dir: Option<PathBuf>,
    builtin_deny_paths: Vec<PathBuf>,
    write_scope: Option<Vec<PathBuf>>,
}

/// Protected workspace-relative root directories that `edit` subagent `scope` must never target.
pub(crate) const PROTECTED_SCOPE_ROOTS: &[&str] =
    &[".git", ".volvox", ".agents", ".claude", ".codex"];

/// Returns the matching protected root component name if `rel` targets a protected metadata root.
pub(crate) fn protected_scope_root(rel: &Path) -> Option<&str> {
    let first = rel.components().next()?.as_os_str().to_str()?;
    PROTECTED_SCOPE_ROOTS
        .iter()
        .any(|root| root.eq_ignore_ascii_case(first))
        .then_some(first)
}

/// Resolves symlinks along a workspace-relative scope prefix against `canon_root`.
/// Returns `Ok(stripped)` only if the target stays strictly inside `canon_root` (not empty/`""`)
/// and does not point into [`PROTECTED_SCOPE_ROOTS`].
pub(crate) fn canonicalize_scope_prefix(canon_root: &Path, rel: &Path) -> Option<PathBuf> {
    let abs = canon_root.join(rel);
    let resolved = resolve_deepest_real_path(&normalize_lexical(&abs));
    let stripped = resolved.strip_prefix(canon_root).ok()?;
    if stripped.as_os_str().is_empty() || protected_scope_root(stripped).is_some() {
        return None;
    }
    Some(stripped.to_path_buf())
}

impl WorkspaceJail {
    /// Constructs a fail-closed `WorkspaceJail`. Returns `Err` if `effective_root` cannot be
    /// canonicalized or is not a directory.
    pub fn new(
        effective_root: &Path,
        policy: SharedExecutionPolicy,
        volvoxcode_home: Option<PathBuf>,
        session_tmp_dir: Option<PathBuf>,
    ) -> Result<Self, String> {
        let canon_root = fs::canonicalize(effective_root).map_err(|e| {
            format!(
                "cannot canonicalize workspace root '{}': {e}",
                effective_root.display()
            )
        })?;
        if !canon_root.is_dir() {
            return Err(format!(
                "workspace root '{}' is not a directory",
                canon_root.display()
            ));
        }
        let canon_vxc_home = volvoxcode_home
            .as_deref()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p)));
        let canon_tmp = session_tmp_dir
            .as_deref()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p)));
        let builtin_deny_paths = builtin_sensitive_deny_paths(canon_vxc_home.as_deref());
        Ok(Self {
            canon_root,
            policy,
            volvoxcode_home: canon_vxc_home,
            session_tmp_dir: canon_tmp,
            builtin_deny_paths,
            write_scope: None,
        })
    }

    /// Restricts `PathAccessMode::Write` to the given normalized workspace-relative prefixes
    /// (used by scoped `edit` subagents so parallel workers cannot mutate files outside their scope).
    ///
    /// Fail-closed: prefixes that resolve outside the workspace root, to the workspace root itself
    /// (`""`), or into protected VCS/agent metadata roots (`.git`, `.volvox`, `.agents`, `.claude`,
    /// `.codex`) are rejected. If all supplied prefixes are rejected, `Some(Vec::new())` is kept
    /// so every write is denied rather than falling back to unscoped access.
    pub fn with_write_scope(mut self, write_scope: Option<Vec<PathBuf>>) -> Self {
        self.write_scope = write_scope.filter(|v| !v.is_empty()).map(|prefixes| {
            prefixes
                .into_iter()
                .filter_map(|rel| canonicalize_scope_prefix(&self.canon_root, &rel))
                .collect()
        });
        self
    }

    fn check_write_scope(&self, raw_path: &str, resolved: &Path) -> Option<PathAccessVerdict> {
        let prefixes = self.write_scope.as_deref()?;
        let allowed = resolved
            .strip_prefix(&self.canon_root)
            .ok()
            .is_some_and(|rel| {
                prefixes
                    .iter()
                    .any(|prefix| !prefix.as_os_str().is_empty() && rel.starts_with(prefix))
            });
        if allowed {
            None
        } else {
            let scopes = prefixes
                .iter()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
                .collect::<Vec<_>>()
                .join(", ");
            Some(PathAccessVerdict::DeniedHard {
                reason: format!(
                    "write path '{raw_path}' is outside allowed write scope [{scopes}]"
                ),
            })
        }
    }

    pub fn canon_root(&self) -> &Path {
        &self.canon_root
    }

    pub fn policy_snapshot(&self) -> ExecutionPolicy {
        self.policy.snapshot()
    }

    /// Evaluates whether `raw_path` may be accessed for `mode` (`Read` or `Write`).
    pub fn authorize_path(&self, raw_path: &str, mode: PathAccessMode) -> PathAccessVerdict {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            return PathAccessVerdict::DeniedHard {
                reason: "path must not be empty".into(),
            };
        }
        let policy = self.policy.snapshot();

        let candidate = if Path::new(trimmed).is_absolute() {
            PathBuf::from(trimmed)
        } else {
            self.canon_root.join(trimmed)
        };
        let normalized = normalize_lexical(&candidate);
        let resolved = resolve_deepest_real_path(&normalized);

        if policy.is_yolo() {
            if mode == PathAccessMode::Write {
                if let Some(denied) = self.check_write_scope(raw_path, &resolved) {
                    return denied;
                }
            }
            return PathAccessVerdict::Allowed(resolved);
        }

        // 1. Built-in sensitive credential deny-read (applies to BOTH Read & Write),
        //    explicitly carving out the active workspace/worktree and session_tmp_dir.
        if self.is_builtin_sensitive_denied(&normalized)
            || self.is_builtin_sensitive_denied(&resolved)
        {
            return PathAccessVerdict::DeniedHard {
                reason: format!("access denied to protected sensitive path '{raw_path}'"),
            };
        }

        // 2. Explicit `deny_read_paths` (applies to BOTH Read & Write).
        if self.matches_policy_path_list(
            &policy.sandbox.filesystem.deny_read_paths,
            &normalized,
            &resolved,
        ) {
            return PathAccessVerdict::DeniedHard {
                reason: format!("path '{raw_path}' is denied by deny_read_paths"),
            };
        }

        match mode {
            PathAccessMode::Read => {
                if resolved.starts_with(&self.canon_root) {
                    return PathAccessVerdict::Allowed(resolved);
                }
                if self
                    .session_tmp_dir
                    .as_deref()
                    .is_some_and(|t| resolved.starts_with(t))
                {
                    return PathAccessVerdict::Allowed(resolved);
                }
                if self.matches_extra_paths(&policy.sandbox.filesystem.extra_read_paths, &resolved)
                    || self.matches_extra_paths(
                        &policy.sandbox.filesystem.extra_write_paths,
                        &resolved,
                    )
                {
                    return PathAccessVerdict::Allowed(resolved);
                }
                match policy.sandbox.filesystem.read_boundary {
                    ReadBoundary::HostExceptDenied => PathAccessVerdict::Allowed(resolved),
                    ReadBoundary::WorkspaceOnly => {
                        let via_sym = if normalized.starts_with(&self.canon_root) {
                            " (via symlink)"
                        } else {
                            ""
                        };
                        let reason = format!(
                            "path '{}' escapes workspace root '{}'{} under WORKSPACE_ONLY read boundary",
                            raw_path,
                            self.canon_root.display(),
                            via_sym
                        );
                        if policy.sandbox.allow_escalation {
                            PathAccessVerdict::NeedsEscalation {
                                kind: EscalationKind::ExternalReadPath,
                                target_resource: resolved.to_string_lossy().into_owned(),
                                reason,
                            }
                        } else {
                            PathAccessVerdict::DeniedHard { reason }
                        }
                    }
                }
            }
            PathAccessMode::Write => {
                if policy.sandbox.mode == SandboxMode::ReadOnly {
                    return PathAccessVerdict::DeniedHard {
                        reason: "writes are disabled in READ_ONLY sandbox mode".into(),
                    };
                }
                if self.matches_policy_path_list(
                    &policy.sandbox.filesystem.deny_write_paths,
                    &normalized,
                    &resolved,
                ) {
                    return PathAccessVerdict::DeniedHard {
                        reason: format!("path '{raw_path}' is denied by deny_write_paths"),
                    };
                }

                // Built-in VCS & agent metadata write protection.
                if !policy.sandbox.filesystem.allow_vcs_metadata_write
                    && (self.is_protected_vcs_or_agent_path(&normalized)
                        || self.is_protected_vcs_or_agent_path(&resolved))
                {
                    return PathAccessVerdict::DeniedHard {
                        reason: format!(
                            "writes to protected VCS/agent metadata path '{raw_path}' are blocked"
                        ),
                    };
                }

                // Inside workspace root: reject symlink escape where normalized was inside root
                // but resolved escapes outside root!
                if let Some(denied) = self.check_write_scope(raw_path, &resolved) {
                    return denied;
                }
                if resolved.starts_with(&self.canon_root) {
                    return PathAccessVerdict::Allowed(resolved);
                }
                if self
                    .session_tmp_dir
                    .as_deref()
                    .is_some_and(|t| resolved.starts_with(t))
                {
                    return PathAccessVerdict::Allowed(resolved);
                }
                if self.matches_extra_paths(&policy.sandbox.filesystem.extra_write_paths, &resolved)
                {
                    return PathAccessVerdict::Allowed(resolved);
                }
                if policy.sandbox.mode == SandboxMode::Unrestricted {
                    return PathAccessVerdict::Allowed(resolved);
                }

                let reason = format!(
                    "write path '{}' escapes workspace root '{}'",
                    raw_path,
                    self.canon_root.display()
                );
                if policy.sandbox.allow_escalation {
                    PathAccessVerdict::NeedsEscalation {
                        kind: EscalationKind::ExternalWritePath,
                        target_resource: resolved.to_string_lossy().into_owned(),
                        reason,
                    }
                } else {
                    PathAccessVerdict::DeniedHard { reason }
                }
            }
        }
    }

    /// Filter predicate for `WalkBuilder::new(dir).follow_links(false)` in `find_files`,
    /// `grep_search`, and AST tools so `deny_read` and sensitive paths never leak.
    pub fn allows_walk_entry(&self, path: &Path) -> bool {
        let policy = self.policy.snapshot();
        if policy.is_yolo() {
            return true;
        }
        let normalized = normalize_lexical(path);
        let resolved = resolve_deepest_real_path(&normalized);
        if self.is_builtin_sensitive_denied(&normalized)
            || self.is_builtin_sensitive_denied(&resolved)
        {
            return false;
        }
        if self.matches_policy_path_list(
            &policy.sandbox.filesystem.deny_read_paths,
            &normalized,
            &resolved,
        ) {
            return false;
        }
        if !resolved.starts_with(&self.canon_root)
            && policy.sandbox.filesystem.read_boundary == ReadBoundary::WorkspaceOnly
            && !self.matches_extra_paths(&policy.sandbox.filesystem.extra_read_paths, &resolved)
        {
            return false;
        }
        true
    }

    /// Reads a UTF-8 regular file safely through `WorkspaceJail` (with fd-pinned `openat2` /
    /// `O_NOFOLLOW` traversal for workspace-interior paths).
    pub fn read_text(
        &self,
        raw_path: &str,
        max_bytes: u64,
    ) -> Result<(PathBuf, String), JailError> {
        let resolved = match self.authorize_path(raw_path, PathAccessMode::Read) {
            PathAccessVerdict::Allowed(p) => p,
            PathAccessVerdict::DeniedHard { reason } => return Err(JailError::DeniedHard(reason)),
            PathAccessVerdict::NeedsEscalation {
                kind,
                target_resource,
                reason,
            } => {
                return Err(JailError::NeedsEscalation {
                    kind,
                    target_resource,
                    reason,
                })
            }
        };

        let file = if let Ok(rel) = resolved.strip_prefix(&self.canon_root) {
            open_beneath_readonly(&self.canon_root, rel).map_err(JailError::Io)?
        } else {
            open_readonly_nofollow(&resolved).map_err(JailError::Io)?
        };

        let meta = file.metadata().map_err(|e| JailError::Io(e.to_string()))?;
        if !meta.is_file() || meta.len() > max_bytes {
            return Err(JailError::Io(format!(
                "text tools require a regular UTF-8 file of at most {} MiB",
                max_bytes / (1024 * 1024)
            )));
        }
        let mut text = String::new();
        file.take(max_bytes + 1)
            .read_to_string(&mut text)
            .map_err(|e| JailError::Io(e.to_string()))?;
        if text.len() as u64 > max_bytes {
            return Err(JailError::Io(format!(
                "file grew beyond {} MiB",
                max_bytes / (1024 * 1024)
            )));
        }
        Ok((resolved, text))
    }

    /// Atomically writes a UTF-8 file through `WorkspaceJail` using fd-pinned parent dir,
    /// `O_NOFOLLOW`, `st_nlink > 1` hardlink guard, `fsync`, and `renameat`.
    pub fn write_text_atomic(
        &self,
        raw_path: &str,
        content: &str,
        expected: Option<&str>,
        max_bytes: u64,
    ) -> Result<PathBuf, JailError> {
        if content.len() as u64 > max_bytes {
            return Err(JailError::Io(format!(
                "output exceeds {} MiB",
                max_bytes / (1024 * 1024)
            )));
        }

        let resolved = match self.authorize_path(raw_path, PathAccessMode::Write) {
            PathAccessVerdict::Allowed(p) => p,
            PathAccessVerdict::DeniedHard { reason } => return Err(JailError::DeniedHard(reason)),
            PathAccessVerdict::NeedsEscalation {
                kind,
                target_resource,
                reason,
            } => {
                return Err(JailError::NeedsEscalation {
                    kind,
                    target_resource,
                    reason,
                })
            }
        };

        // Ensure parent directory exists (still inside authorized boundary).
        let parent = resolved
            .parent()
            .ok_or_else(|| JailError::Io("missing parent directory".into()))?;
        let file_name = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| JailError::Io("invalid target filename".into()))?;

        if !parent.exists() {
            fs::create_dir_all(parent).map_err(|e| JailError::Io(e.to_string()))?;
            // Re-verify canonical parent after creation to catch race swaps.
            let canon_parent =
                fs::canonicalize(parent).map_err(|e| JailError::Io(e.to_string()))?;
            let recheck = canon_parent.join(file_name);
            if !matches!(
                self.authorize_path(&recheck.to_string_lossy(), PathAccessMode::Write),
                PathAccessVerdict::Allowed(_)
            ) {
                return Err(JailError::DeniedHard(format!(
                    "parent directory of '{raw_path}' escaped boundary during creation"
                )));
            }
        }

        // Reject symlink target or hardlink (`st_nlink > 1`) mutation.
        if let Ok(sym_meta) = fs::symlink_metadata(&resolved) {
            if sym_meta.file_type().is_symlink() {
                return Err(JailError::DeniedHard(format!(
                    "refusing to overwrite symlink '{raw_path}'"
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if sym_meta.nlink() > 1 {
                    return Err(JailError::DeniedHard(format!(
                        "refusing to mutate hardlinked file '{raw_path}' (nlink={})",
                        sym_meta.nlink()
                    )));
                }
            }
        }

        write_atomic_pinned(parent, file_name, content, expected, max_bytes)
            .map_err(JailError::Io)?;
        Ok(resolved)
    }

    fn is_builtin_sensitive_denied(&self, path: &Path) -> bool {
        // Explicit carve-out for the active workspace/worktree and session_tmp_dir
        // (needed because worktrees and session tmp live under `<VOLVOXCODE_HOME>`!).
        if path.starts_with(&self.canon_root) {
            return false;
        }
        if self
            .session_tmp_dir
            .as_deref()
            .is_some_and(|t| path.starts_with(t))
        {
            return false;
        }
        if let Some(vxc_home) = &self.volvoxcode_home {
            if path.starts_with(vxc_home) {
                return true;
            }
        }
        self.builtin_deny_paths.iter().any(|d| path.starts_with(d))
    }

    fn is_protected_vcs_or_agent_path(&self, path: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(&self.canon_root) else {
            return false;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        // In GIT_WORKTREE, `<worktree_path>/.git` is a regular pointer file (`gitdir: ...`);
        // protect it from being overwritten to redirect gitdir to an attacker-controlled repo.
        if rel_str == ".git" {
            let dot_git = self.canon_root.join(".git");
            if fs::symlink_metadata(&dot_git)
                .map(|m| m.is_file())
                .unwrap_or(false)
            {
                return true;
            }
        }
        for protected in PROTECTED_VCS_AND_AGENT_SUBPATHS {
            if rel_str == *protected || rel_str.starts_with(&format!("{protected}/")) {
                return true;
            }
        }
        false
    }

    fn matches_extra_paths(&self, list: &[String], resolved: &Path) -> bool {
        for raw in list {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let expanded = expand_tilde(trimmed);
            let target =
                fs::canonicalize(&expanded).unwrap_or_else(|_| normalize_lexical(&expanded));
            if resolved.starts_with(&target) {
                return true;
            }
        }
        false
    }

    fn matches_policy_path_list(
        &self,
        patterns: &[String],
        normalized: &Path,
        resolved: &Path,
    ) -> bool {
        for raw in patterns {
            let pat = raw.trim();
            if pat.is_empty() {
                continue;
            }
            if pat.contains('*') || pat.contains('?') {
                // Workspace-relative or absolute glob match
                let rel_norm = normalized
                    .strip_prefix(&self.canon_root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"));
                let rel_res = resolved
                    .strip_prefix(&self.canon_root)
                    .ok()
                    .map(|p| p.to_string_lossy().replace('\\', "/"));
                let abs_norm = normalized.to_string_lossy().replace('\\', "/");
                let abs_res = resolved.to_string_lossy().replace('\\', "/");
                if glob_matches(pat, &abs_norm)
                    || glob_matches(pat, &abs_res)
                    || rel_norm.as_deref().is_some_and(|r| glob_matches(pat, r))
                    || rel_res.as_deref().is_some_and(|r| glob_matches(pat, r))
                {
                    return true;
                }
            } else {
                let expanded = expand_tilde(pat);
                let p = if expanded.is_absolute() {
                    expanded
                } else {
                    self.canon_root.join(expanded)
                };
                let norm_p = normalize_lexical(&p);
                let canon_p = fs::canonicalize(&p).ok();
                if normalized.starts_with(&norm_p)
                    || resolved.starts_with(&norm_p)
                    || canon_p
                        .as_deref()
                        .is_some_and(|c| normalized.starts_with(c) || resolved.starts_with(c))
                {
                    return true;
                }
            }
        }
        false
    }
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(h) = user_home_dir() {
            return h;
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(h) = user_home_dir() {
            return h.join(rest);
        }
    }
    PathBuf::from(raw)
}

pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            _ => out.push(comp.as_os_str()),
        }
    }
    out
}

/// Resolves the deepest existing ancestor via `fs::canonicalize` and joins the remaining suffix.
pub fn resolve_deepest_real_path(normalized: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(normalized) {
        return canon;
    }
    let mut existing = normalized.to_path_buf();
    let mut tail = Vec::new();
    while fs::symlink_metadata(&existing).is_err() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        }
        if !existing.pop() {
            return normalized.to_path_buf();
        }
    }
    let mut real = fs::canonicalize(&existing).unwrap_or(existing);
    for part in tail.into_iter().rev() {
        real.push(part);
    }
    real
}

/// Simple glob matcher supporting `**`, `*`, and `?` over `/`-separated paths.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p = pattern.replace('\\', "/");
    let t = text.replace('\\', "/");
    if let Some(suffix) = p.strip_prefix("**/") {
        if glob_matches(suffix, &t) {
            return true;
        }
        for (idx, ch) in t.char_indices() {
            if ch == '/' && glob_matches(suffix, &t[idx + 1..]) {
                return true;
            }
        }
        return false;
    }
    glob_match_chars(
        &p.chars().collect::<Vec<_>>(),
        &t.chars().collect::<Vec<_>>(),
    )
}

fn glob_match_chars(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < text.len() {
        if pi + 1 < pat.len() && pat[pi] == '*' && pat[pi + 1] == '*' {
            // `**` matches across `/`
            let next_pi = if pi + 2 < pat.len() && pat[pi + 2] == '/' {
                pi + 3
            } else {
                pi + 2
            };
            if glob_match_chars(&pat[next_pi..], &text[ti..]) {
                return true;
            }
            ti += 1;
            continue;
        }
        if pi < pat.len() && (pat[pi] == '?' && text[ti] != '/' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            if text[star_ti] == '/' {
                return false;
            }
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

// =============================================================================
// fd-pinned Unix I/O (`openat2` runtime probe + `O_NOFOLLOW` fallback + `renameat`)
// =============================================================================

#[cfg(target_os = "linux")]
fn openat2_supported() -> bool {
    use std::sync::OnceLock;
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_DIRECTORY) as u64,
            mode: 0,
            resolve: 0x08 | 0x02, // RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS
        };
        let dot = std::ffi::CString::new(".").unwrap();
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                libc::AT_FDCWD,
                dot.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            unsafe {
                libc::close(fd as libc::c_int);
            }
            true
        } else {
            false
        }
    })
}

#[cfg(unix)]
fn open_beneath_readonly(root: &Path, rel: &Path) -> Result<File, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let root_c = CString::new(root.as_os_str().as_bytes())
        .map_err(|_| "root path contains NUL byte".to_string())?;
    let root_fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return Err(format!(
            "cannot open workspace root '{}': {}",
            root.display(),
            std::io::Error::last_os_error()
        ));
    }
    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            if self.0 >= 0 {
                unsafe {
                    libc::close(self.0);
                }
            }
        }
    }
    let root_guard = FdGuard(root_fd);

    #[cfg(target_os = "linux")]
    if openat2_supported() {
        #[repr(C)]
        struct OpenHow {
            flags: u64,
            mode: u64,
            resolve: u64,
        }
        let rel_c = CString::new(rel.as_os_str().as_bytes())
            .map_err(|_| "path contains NUL byte".to_string())?;
        let how = OpenHow {
            flags: (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW) as u64,
            mode: 0,
            resolve: 0x08 | 0x02, // RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS
        };
        let fd = unsafe {
            libc::syscall(
                libc::SYS_openat2,
                root_guard.0,
                rel_c.as_ptr(),
                &how as *const OpenHow,
                std::mem::size_of::<OpenHow>(),
            )
        };
        if fd >= 0 {
            return Ok(unsafe { File::from_raw_fd(fd as libc::c_int) });
        }
        let err = std::io::Error::last_os_error();
        return Err(format!("read '{}': {err}", rel.display()));
    }

    // Portable Unix fallback: component-wise `openat(..., O_NOFOLLOW | O_CLOEXEC)` traversal.
    let components: Vec<_> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect();
    if components.is_empty() {
        return Err("cannot read directory as file".into());
    }

    let mut cur_fd = root_guard.0;
    let mut owned_guards: Vec<FdGuard> = Vec::new();
    for (idx, comp) in components.iter().enumerate() {
        let is_last = idx + 1 == components.len();
        let c_name = CString::new(comp.as_bytes())
            .map_err(|_| "path component contains NUL byte".to_string())?;
        let flags = if is_last {
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        let next_fd = unsafe { libc::openat(cur_fd, c_name.as_ptr(), flags) };
        if next_fd < 0 {
            return Err(format!(
                "read '{}': {}",
                rel.display(),
                std::io::Error::last_os_error()
            ));
        }
        if is_last {
            return Ok(unsafe { File::from_raw_fd(next_fd) });
        }
        owned_guards.push(FdGuard(next_fd));
        cur_fd = next_fd;
    }
    Err("empty path".into())
}

#[cfg(not(unix))]
fn open_beneath_readonly(root: &Path, rel: &Path) -> Result<File, String> {
    let full = root.join(rel);
    File::open(&full).map_err(|e| format!("read '{}': {e}", full.display()))
}

#[cfg(unix)]
fn open_readonly_nofollow(path: &Path) -> Result<File, String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| "path contains NUL byte".to_string())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(format!(
            "read '{}': {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn open_readonly_nofollow(path: &Path) -> Result<File, String> {
    File::open(path).map_err(|e| format!("read '{}': {e}", path.display()))
}

#[cfg(unix)]
fn write_atomic_pinned(
    parent: &Path,
    file_name: &str,
    content: &str,
    expected: Option<&str>,
    max_bytes: u64,
) -> Result<(), String> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::FromRawFd;

    let parent_c = CString::new(parent.as_os_str().as_bytes())
        .map_err(|_| "parent path contains NUL byte".to_string())?;
    let dir_fd = unsafe {
        libc::open(
            parent_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dir_fd < 0 {
        return Err(format!(
            "cannot open parent directory '{}': {}",
            parent.display(),
            std::io::Error::last_os_error()
        ));
    }
    struct DirFd(libc::c_int);
    impl Drop for DirFd {
        fn drop(&mut self) {
            unsafe {
                libc::close(self.0);
            }
        }
    }
    let dir_guard = DirFd(dir_fd);

    let temp_name = format!(".vxc-write-{}", uuid::Uuid::new_v4().simple());
    let temp_c = CString::new(temp_name.as_bytes()).map_err(|_| "invalid temp name".to_string())?;
    let target_c =
        CString::new(file_name.as_bytes()).map_err(|_| "invalid target name".to_string())?;

    let tmp_fd = unsafe {
        libc::openat(
            dir_guard.0,
            temp_c.as_ptr(),
            libc::O_CREAT | libc::O_EXCL | libc::O_WRONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if tmp_fd < 0 {
        return Err(format!(
            "cannot create temp file: {}",
            std::io::Error::last_os_error()
        ));
    }
    struct UnlinkOnDrop {
        dir_fd: libc::c_int,
        name: CString,
        active: bool,
    }
    impl Drop for UnlinkOnDrop {
        fn drop(&mut self) {
            if self.active {
                unsafe {
                    libc::unlinkat(self.dir_fd, self.name.as_ptr(), 0);
                }
            }
        }
    }
    let mut unlink_guard = UnlinkOnDrop {
        dir_fd: dir_guard.0,
        name: temp_c.clone(),
        active: true,
    };

    let mut out = unsafe { File::from_raw_fd(tmp_fd) };
    let target_path = parent.join(file_name);
    if let Ok(meta) = fs::symlink_metadata(&target_path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to overwrite symlink".into());
        }
        let _ = out.set_permissions(fs::Permissions::from_mode(meta.permissions().mode()));
    }
    out.write_all(content.as_bytes())
        .and_then(|_| out.sync_all())
        .map_err(|e| e.to_string())?;
    drop(out);

    // Verify expected content right before atomic renameat
    match expected {
        Some(old) => {
            let existing_fd = unsafe {
                libc::openat(
                    dir_guard.0,
                    target_c.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if existing_fd < 0 {
                return Err(format!(
                    "target vanished during edit: {}",
                    std::io::Error::last_os_error()
                ));
            }
            let existing_file = unsafe { File::from_raw_fd(existing_fd) };
            let mut cur = String::new();
            existing_file
                .take(max_bytes + 1)
                .read_to_string(&mut cur)
                .map_err(|e| e.to_string())?;
            if cur != old {
                return Err("file changed during edit; read it again".into());
            }
        }
        None => {
            if fs::symlink_metadata(&target_path).is_ok() {
                return Err("file appeared during creation; read it first".into());
            }
        }
    }

    let rc =
        unsafe { libc::renameat(dir_guard.0, temp_c.as_ptr(), dir_guard.0, target_c.as_ptr()) };
    if rc != 0 {
        return Err(format!(
            "renameat failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    unlink_guard.active = false;
    let _ = unsafe { libc::fsync(dir_guard.0) };
    Ok(())
}

#[cfg(not(unix))]
fn write_atomic_pinned(
    parent: &Path,
    file_name: &str,
    content: &str,
    expected: Option<&str>,
    max_bytes: u64,
) -> Result<(), String> {
    let target = parent.join(file_name);
    let temp = parent.join(format!(".vxc-write-{}", uuid::Uuid::new_v4().simple()));
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }
    let _cleanup = Cleanup(temp.clone());
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| e.to_string())?;
    if let Ok(meta) = fs::metadata(&target) {
        let _ = out.set_permissions(meta.permissions());
    }
    out.write_all(content.as_bytes())
        .and_then(|_| out.sync_all())
        .map_err(|e| e.to_string())?;
    drop(out);
    match expected {
        Some(old) => {
            let cur = fs::read_to_string(&target).map_err(|e| e.to_string())?;
            if cur.len() as u64 > max_bytes || cur != old {
                return Err("file changed during edit; read it again".into());
            }
        }
        None if target.exists() => {
            return Err("file appeared during creation; read it first".into());
        }
        _ => {}
    }
    fs::rename(&temp, &target).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jail_blocks_vcs_writes_hardlinks_and_sensitive_paths() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("repo");
        let vxc_home = dir.path().join("vxc_home");
        let session_tmp = vxc_home.join("tmp").join("ses_1");
        fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        fs::create_dir_all(&session_tmp).unwrap();
        fs::write(vxc_home.join("credentials.json"), "{\"token\":\"secret\"}").unwrap();
        fs::write(ws.join("hello.txt"), "world").unwrap();

        let shared = SharedExecutionPolicy::new(ExecutionPolicy::default_coding());
        let jail = WorkspaceJail::new(
            &ws,
            shared.clone(),
            Some(vxc_home.clone()),
            Some(session_tmp.clone()),
        )
        .unwrap();

        // Reading inside workspace succeeds
        let (_, text) = jail.read_text("hello.txt", 1024).unwrap();
        assert_eq!(text, "world");

        // Reading credentials.json inside VOLVOXCODE_HOME is hard-denied
        assert!(matches!(
            jail.authorize_path(
                &vxc_home.join("credentials.json").to_string_lossy(),
                PathAccessMode::Read
            ),
            PathAccessVerdict::DeniedHard { .. }
        ));

        // Writing inside session_tmp is allowed (carve-out works!)
        assert!(matches!(
            jail.authorize_path(
                &session_tmp.join("out.txt").to_string_lossy(),
                PathAccessMode::Write
            ),
            PathAccessVerdict::Allowed(_)
        ));

        // Writing .git/hooks/pre-commit is hard-denied
        assert!(matches!(
            jail.authorize_path(".git/hooks/pre-commit", PathAccessMode::Write),
            PathAccessVerdict::DeniedHard { .. }
        ));

        // Hardlink mutation is rejected
        #[cfg(unix)]
        {
            let target = ws.join("linked.txt");
            fs::hard_link(ws.join("hello.txt"), &target).unwrap();
            let err = jail.write_text_atomic("linked.txt", "evil", Some("world"), 1024);
            assert!(matches!(err, Err(JailError::DeniedHard(_))));
        }

        // Strict WORKSPACE_ONLY blocks external reads
        shared.replace(ExecutionPolicy::strict());
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, "ext").unwrap();
        assert!(matches!(
            jail.authorize_path(&outside.to_string_lossy(), PathAccessMode::Read),
            PathAccessVerdict::DeniedHard { .. }
        ));
    }

    #[test]
    fn jail_protects_worktree_dot_git_pointer_file() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: /some/main/.git/worktrees/wt1\n").unwrap();

        let shared = SharedExecutionPolicy::new(ExecutionPolicy::default_coding());
        let jail = WorkspaceJail::new(&wt, shared, None, None).unwrap();
        assert!(matches!(
            jail.authorize_path(".git", PathAccessMode::Write),
            PathAccessVerdict::DeniedHard { .. }
        ));
    }
}
