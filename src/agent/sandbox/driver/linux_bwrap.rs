//! Linux Tier-1 OS sandbox driver: system `bwrap` (bubblewrap) + `vxc __sandbox-exec`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::agent::sandbox::fs_jail::{
    builtin_sensitive_deny_paths, expand_tilde, normalize_lexical, user_home_dir,
    PROTECTED_VCS_AND_AGENT_SUBPATHS,
};
use crate::agent::sandbox::policy::{NetworkMode, ReadBoundary, SandboxMode, ToolchainMountMode};

use super::SandboxLaunchSpec;

#[derive(Debug, Clone)]
pub struct BwrapProbe {
    pub path: Option<PathBuf>,
    pub available: bool,
    pub supports_proc: bool,
    pub unavailable_reason: Option<String>,
    pub remediation_hint: Option<String>,
}

pub fn detect_wsl2() -> bool {
    fs::read_to_string("/proc/version")
        .map(|v| {
            let lower = v.to_ascii_lowercase();
            lower.contains("microsoft") || lower.contains("wsl")
        })
        .unwrap_or(false)
}

pub fn find_bwrap_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("VOLVOXCODE_BWRAP_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("bwrap");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    for fallback in ["/usr/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = PathBuf::from(fallback);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn probe_bwrap() -> BwrapProbe {
    let Some(bwrap) = find_bwrap_path() else {
        return BwrapProbe {
            path: None,
            available: false,
            supports_proc: false,
            unavailable_reason: Some("bubblewrap (`bwrap`) binary not found on PATH".into()),
            remediation_hint: Some(
                "Install bubblewrap (e.g. `sudo apt install bubblewrap` or `sudo pacman -S bubblewrap`) or set VOLVOXCODE_BWRAP_PATH."
                    .into(),
            ),
        };
    };

    // Smoke test with --proc /proc first
    let with_proc = Command::new(&bwrap)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--proc",
            "/proc",
            "--",
            "/bin/true",
        ])
        .output();

    if let Ok(out) = &with_proc {
        if out.status.success() {
            return BwrapProbe {
                path: Some(bwrap),
                available: true,
                supports_proc: true,
                unavailable_reason: None,
                remediation_hint: None,
            };
        }
    }

    // Fallback test without --proc /proc (some containers restrict mounting procfs)
    let without_proc = Command::new(&bwrap)
        .args([
            "--unshare-user",
            "--unshare-pid",
            "--ro-bind",
            "/",
            "/",
            "--",
            "/bin/true",
        ])
        .output();

    match without_proc {
        Ok(out) if out.status.success() => BwrapProbe {
            path: Some(bwrap),
            available: true,
            supports_proc: false,
            unavailable_reason: None,
            remediation_hint: None,
        },
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let apparmor_restricted =
                fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                    .map(|s| s.trim() == "1")
                    .unwrap_or(false);
            let hint = if apparmor_restricted || stderr.contains("Operation not permitted") {
                "Ubuntu 24.04+ AppArmor may restrict unprivileged user namespaces. Install an AppArmor profile for bwrap at /etc/apparmor.d/bwrap or run `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`."
            } else {
                "Ensure unprivileged user namespaces are enabled (`kernel.unprivileged_userns_clone=1`)."
            };
            BwrapProbe {
                path: Some(bwrap),
                available: false,
                supports_proc: false,
                unavailable_reason: Some(format!("bwrap smoke test failed: {stderr}")),
                remediation_hint: Some(hint.into()),
            }
        }
        Err(e) => BwrapProbe {
            path: Some(bwrap),
            available: false,
            supports_proc: false,
            unavailable_reason: Some(format!("failed to execute bwrap: {e}")),
            remediation_hint: Some("Check bwrap binary permissions.".into()),
        },
    }
}

/// Locates the `vxc` executable to invoke `__sandbox-exec` inside `bwrap`.
/// Returns `None` when running inside a `cargo test` harness binary without a sibling `vxc` binary.
pub fn find_sandbox_helper_exe() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("VOLVOXCODE_SANDBOX_HELPER") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if cur
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n == "vxc" || n == "volvoxcode")
        {
            return Some(cur);
        }
        // In `cargo test`, `current_exe()` is `target/debug/deps/volvoxcode-<hash>`,
        // while `vxc` lives in `target/debug/vxc`.
        for ancestor in cur.ancestors().skip(1).take(3) {
            let candidate = ancestor.join("vxc");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Builds the full `bwrap` argument list implementing the exact left-to-right mount ordering
/// specified in Section 7.1 of `SANDBOXING-PLAN.md`.
pub fn build_bwrap_args(
    spec: &SandboxLaunchSpec,
    vxc_exe: Option<&Path>,
    supports_proc: bool,
) -> Result<Vec<String>, String> {
    let policy = &spec.policy;
    let canon_root = fs::canonicalize(&spec.effective_root)
        .unwrap_or_else(|_| normalize_lexical(&spec.effective_root));
    let canon_tmp = fs::canonicalize(&spec.session_tmp_dir)
        .unwrap_or_else(|_| normalize_lexical(&spec.session_tmp_dir));
    let canon_cwd = fs::canonicalize(&spec.cwd).unwrap_or_else(|_| normalize_lexical(&spec.cwd));
    let canon_vxc_home = spec
        .volvoxcode_home
        .as_deref()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical(p)));
    let canon_vxc_exe = vxc_exe.map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));

    let mut args: Vec<String> = vec![
        "--unshare-user".into(),
        "--unshare-pid".into(),
        "--unshare-ipc".into(),
        "--unshare-uts".into(),
        "--die-with-parent".into(),
        "--new-session".into(),
    ];

    let shell_net = policy.sandbox.network.shell_mode;
    if matches!(
        shell_net,
        NetworkMode::Off | NetworkMode::Allowlist | NetworkMode::AllowPublic
    ) {
        args.push("--unshare-net".into());
    }

    let is_rw = policy.sandbox.mode == SandboxMode::WorkspaceWrite;
    let vxc_home_contains_root = canon_vxc_home
        .as_deref()
        .is_some_and(|h| canon_root.starts_with(h));

    match policy.sandbox.filesystem.read_boundary {
        ReadBoundary::HostExceptDenied => {
            // 1. Read-only root + /dev + /proc + per-session /tmp
            //    CRITICAL: `/tmp` MUST be mounted BEFORE `<VOLVOXCODE_HOME>` and `<effective_root>`
            //    so workspaces or test homes located under `/tmp/...` are never shadowed by `/tmp`!
            args.extend(["--ro-bind".into(), "/".into(), "/".into()]);
            args.extend(["--dev".into(), "/dev".into()]);
            if supports_proc {
                args.extend(["--proc".into(), "/proc".into()]);
            }
            let tmp_sub = canon_tmp.join("tmp");
            let _ = fs::create_dir_all(&tmp_sub);
            args.extend([
                "--bind".into(),
                tmp_sub.to_string_lossy().into_owned(),
                "/tmp".into(),
            ]);

            // 2. Mask built-in sensitive paths & non-workspace deny_read_paths
            //    (VOLVOXCODE_HOME handled in step 3; workspace-interior deny_read_paths masked AFTER step 5)
            let user_deny_paths = collect_user_deny_read_paths(policy, &canon_root);
            let mut mask_paths = builtin_sensitive_deny_paths(None);
            mask_paths.extend(user_deny_paths.iter().cloned());
            let mut seen_masks = std::collections::BTreeSet::new();
            for p in mask_paths {
                if !seen_masks.insert(p.clone()) {
                    continue;
                }
                if canon_vxc_home.as_deref().is_some_and(|h| p.starts_with(h)) {
                    continue;
                }
                if p.starts_with(&canon_root) || p.starts_with(&canon_tmp) {
                    continue;
                }
                emit_mask_mount(&mut args, &p);
            }

            // 3. <VOLVOXCODE_HOME> carve-out ordering (CRITICAL: tmpfs -> child binds -> remount-ro LAST!)
            if let Some(vxc_home) = &canon_vxc_home {
                if vxc_home.is_dir() {
                    let h_str = vxc_home.to_string_lossy().into_owned();
                    args.extend(["--tmpfs".into(), h_str.clone()]);

                    // Bind session_tmp_dir inside VOLVOXCODE_HOME (if it lives there)
                    if canon_tmp.starts_with(vxc_home) {
                        let t_str = canon_tmp.to_string_lossy().into_owned();
                        args.extend(["--bind".into(), t_str.clone(), t_str]);
                    }
                    // Bind worktree if it lives inside VOLVOXCODE_HOME
                    if vxc_home_contains_root {
                        let r_str = canon_root.to_string_lossy().into_owned();
                        if is_rw {
                            args.extend(["--bind".into(), r_str.clone(), r_str]);
                        } else {
                            args.extend(["--ro-bind".into(), r_str.clone(), r_str]);
                        }
                    }
                    // Bind proxy UDS dir RO if it lives inside VOLVOXCODE_HOME
                    if let Some(uds_parent) =
                        spec.proxy_uds_path.as_deref().and_then(|p| p.parent())
                    {
                        let canon_uds_dir = fs::canonicalize(uds_parent)
                            .unwrap_or_else(|_| normalize_lexical(uds_parent));
                        if canon_uds_dir.starts_with(vxc_home) {
                            let u_str = canon_uds_dir.to_string_lossy().into_owned();
                            args.extend(["--ro-bind".into(), u_str.clone(), u_str]);
                        }
                    }
                    // LAST: lock VOLVOXCODE_HOME tmpfs read-only while child binds stay writable
                    args.extend(["--remount-ro".into(), h_str]);
                }
            }

            // Bind session_tmp_dir itself if outside VOLVOXCODE_HOME
            if !canon_vxc_home
                .as_deref()
                .is_some_and(|h| canon_tmp.starts_with(h))
            {
                let t_str = canon_tmp.to_string_lossy().into_owned();
                args.extend(["--bind".into(), t_str.clone(), t_str]);
            }

            // 4. Mask WSL2 escape surfaces if present
            for wsl_path in ["/run/WSL", "/mnt/wslg/distro"] {
                emit_mask_mount(&mut args, Path::new(wsl_path));
            }

            // 5. Workspace & extra_write_paths mount
            if is_rw && !vxc_home_contains_root {
                let r_str = canon_root.to_string_lossy().into_owned();
                args.extend(["--bind".into(), r_str.clone(), r_str]);
            }
            if is_rw {
                for extra in &policy.sandbox.filesystem.extra_write_paths {
                    let expanded = expand_tilde(extra.trim());
                    if expanded.exists() {
                        let c = fs::canonicalize(&expanded).unwrap_or(expanded);
                        let s = c.to_string_lossy().into_owned();
                        args.extend(["--bind".into(), s.clone(), s]);
                    }
                }
            }

            // 6. Protected VCS & agent subpaths + GIT_WORKTREE `.git` handling
            if is_rw && !policy.sandbox.filesystem.allow_vcs_metadata_write {
                emit_vcs_protections(&mut args, &canon_root);
            }

            // 7. Overlay workspace-interior (and extra_write/tmp-interior) deny_read_paths
            //    AFTER mounting canon_root & extra_write_paths so they can never be shadowed.
            let mut seen_ws_masks = std::collections::BTreeSet::new();
            for p in &user_deny_paths {
                if !seen_ws_masks.insert(p.clone()) {
                    continue;
                }
                if p.starts_with(&canon_root) || p.starts_with(&canon_tmp) {
                    emit_mask_mount(&mut args, p);
                }
            }
            // Bind proxy UDS dir if outside VOLVOXCODE_HOME
            if let Some(uds_parent) = spec.proxy_uds_path.as_deref().and_then(|p| p.parent()) {
                let canon_uds_dir =
                    fs::canonicalize(uds_parent).unwrap_or_else(|_| normalize_lexical(uds_parent));
                if !canon_vxc_home
                    .as_deref()
                    .is_some_and(|h| canon_uds_dir.starts_with(h))
                {
                    let u_str = canon_uds_dir.to_string_lossy().into_owned();
                    args.extend(["--ro-bind".into(), u_str.clone(), u_str]);
                }
            }
        }
        ReadBoundary::WorkspaceOnly => {
            // Strict least-privilege visibility: empty tmpfs root + curated OS runtime + toolchains + workspace
            args.extend(["--tmpfs".into(), "/".into()]);
            args.extend(["--dev".into(), "/dev".into()]);
            if supports_proc {
                args.extend(["--proc".into(), "/proc".into()]);
            }

            // Minimal OS runtime
            for sys_path in [
                "/usr",
                "/bin",
                "/sbin",
                "/lib",
                "/lib64",
                "/etc/ssl",
                "/etc/ca-certificates",
                "/etc/alternatives",
                "/etc/ld.so.cache",
                "/etc/ld.so.conf",
                "/etc/ld.so.conf.d",
                "/etc/nsswitch.conf",
                "/etc/passwd",
                "/etc/group",
                "/nix/store",
            ] {
                let p = Path::new(sys_path);
                if p.exists() {
                    args.extend(["--ro-bind".into(), sys_path.into(), sys_path.into()]);
                }
            }

            // Auto-detected developer toolchains (read-only)
            if policy.sandbox.filesystem.toolchain_mounts == ToolchainMountMode::AutoReadOnly {
                if let Some(home) = user_home_dir() {
                    for rel in [
                        ".rustup",
                        ".cargo/bin",
                        ".cargo/registry",
                        ".nvm",
                        ".pyenv",
                        "go",
                    ] {
                        let tc = home.join(rel);
                        if tc.exists() {
                            let s = tc.to_string_lossy().into_owned();
                            args.extend(["--ro-bind".into(), s.clone(), s]);
                        }
                    }
                }
            }

            // Session temp
            let tmp_sub = canon_tmp.join("tmp");
            let _ = fs::create_dir_all(&tmp_sub);
            args.extend([
                "--bind".into(),
                tmp_sub.to_string_lossy().into_owned(),
                "/tmp".into(),
            ]);
            let t_str = canon_tmp.to_string_lossy().into_owned();
            args.extend(["--bind".into(), t_str.clone(), t_str]);

            // Extra read/write paths
            for extra in &policy.sandbox.filesystem.extra_read_paths {
                let expanded = expand_tilde(extra.trim());
                if expanded.exists() {
                    let c = fs::canonicalize(&expanded).unwrap_or(expanded);
                    let s = c.to_string_lossy().into_owned();
                    args.extend(["--ro-bind".into(), s.clone(), s]);
                }
            }

            // Active workspace / worktree
            let r_str = canon_root.to_string_lossy().into_owned();
            if is_rw {
                args.extend(["--bind".into(), r_str.clone(), r_str]);
                for extra in &policy.sandbox.filesystem.extra_write_paths {
                    let expanded = expand_tilde(extra.trim());
                    if expanded.exists() {
                        let c = fs::canonicalize(&expanded).unwrap_or(expanded);
                        let s = c.to_string_lossy().into_owned();
                        args.extend(["--bind".into(), s.clone(), s]);
                    }
                }
                if !policy.sandbox.filesystem.allow_vcs_metadata_write {
                    emit_vcs_protections(&mut args, &canon_root);
                }
            } else {
                args.extend(["--ro-bind".into(), r_str.clone(), r_str]);
            }

            // Mask workspace-interior / extra-path deny_read_paths AFTER mounting workspace & extras
            let mut seen_ws_masks = std::collections::BTreeSet::new();
            for p in collect_user_deny_read_paths(policy, &canon_root) {
                if !seen_ws_masks.insert(p.clone()) {
                    continue;
                }
                emit_mask_mount(&mut args, &p);
            }

            // Proxy UDS dir if active
            if let Some(uds_parent) = spec.proxy_uds_path.as_deref().and_then(|p| p.parent()) {
                let canon_uds_dir =
                    fs::canonicalize(uds_parent).unwrap_or_else(|_| normalize_lexical(uds_parent));
                let u_str = canon_uds_dir.to_string_lossy().into_owned();
                args.extend(["--ro-bind".into(), u_str.clone(), u_str]);
            }

            // Mount our own executable RO so `vxc __sandbox-exec` is always reachable
            if let Some(exe) = &canon_vxc_exe {
                let exe_str = exe.to_string_lossy().into_owned();
                args.extend(["--ro-bind".into(), exe_str.clone(), exe_str]);
            }

            // Lock root tmpfs read-only while leaving child --bind mounts writable
            args.extend(["--remount-ro".into(), "/".into()]);
        }
    }

    // Set working directory
    args.extend(["--chdir".into(), canon_cwd.to_string_lossy().into_owned()]);

    // Separator & inner `vxc __sandbox-exec` helper (or direct shell when helper binary unavailable)
    args.push("--".into());
    if let Some(exe) = &canon_vxc_exe {
        args.push(exe.to_string_lossy().into_owned());
        args.push("__sandbox-exec".into());
        if shell_net == NetworkMode::Off {
            args.push("--block-net".into());
        } else if matches!(shell_net, NetworkMode::Allowlist | NetworkMode::AllowPublic) {
            if let Some(uds) = &spec.proxy_uds_path {
                args.push("--proxy-uds".into());
                args.push(uds.to_string_lossy().into_owned());
            }
        }
        args.push("--".into());
    }
    args.push(spec.shell_program.clone());
    args.extend(spec.shell_args.iter().cloned());

    Ok(args)
}

fn collect_user_deny_read_paths(
    policy: &crate::agent::sandbox::policy::ExecutionPolicy,
    canon_root: &Path,
) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for raw in &policy.sandbox.filesystem.deny_read_paths {
        if !raw.contains('*') && !raw.contains('?') {
            let expanded = expand_tilde(raw.trim());
            let full = if expanded.is_absolute() {
                expanded
            } else {
                canon_root.join(expanded)
            };
            paths.push(normalize_lexical(&full));
            if let Ok(c) = fs::canonicalize(&full) {
                paths.push(c);
            }
        }
    }
    paths
}

fn emit_mask_mount(args: &mut Vec<String>, path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    let p_str = path.to_string_lossy().into_owned();
    if meta.is_dir() {
        args.extend(["--tmpfs".into(), p_str.clone()]);
        args.extend(["--remount-ro".into(), p_str]);
    } else if meta.is_file() {
        args.extend(["--ro-bind".into(), "/dev/null".into(), p_str]);
    }
}

fn emit_vcs_protections(args: &mut Vec<String>, canon_root: &Path) {
    // Check if `.git` is a worktree pointer file (`gitdir: ...`)
    let dot_git = canon_root.join(".git");
    if let Ok(meta) = fs::symlink_metadata(&dot_git) {
        if meta.is_file() {
            // Mount `<worktree_path>/.git` file itself read-only
            let dg_str = dot_git.to_string_lossy().into_owned();
            args.extend(["--ro-bind".into(), dg_str.clone(), dg_str]);

            // Parse `gitdir:` and mount git metadata selectively while protecting hooks/config
            if let Ok(content) = fs::read_to_string(&dot_git) {
                if let Some(gitdir_raw) = content
                    .lines()
                    .find_map(|l| l.trim().strip_prefix("gitdir:"))
                    .map(str::trim)
                {
                    let raw_gitdir = PathBuf::from(gitdir_raw);
                    let resolved_gitdir = if raw_gitdir.is_relative() {
                        canon_root.join(raw_gitdir)
                    } else {
                        raw_gitdir
                    };
                    let wt_gitdir = fs::canonicalize(&resolved_gitdir)
                        .unwrap_or_else(|_| normalize_lexical(&resolved_gitdir));
                    if wt_gitdir.is_dir() {
                        let wgd_str = wt_gitdir.to_string_lossy().into_owned();
                        args.extend(["--bind".into(), wgd_str.clone(), wgd_str]);
                        // Protect worktree-specific config if present
                        let wt_cfg = wt_gitdir.join("config");
                        if wt_cfg.is_file() {
                            let c_str = wt_cfg.to_string_lossy().into_owned();
                            args.extend(["--ro-bind".into(), c_str.clone(), c_str]);
                        }
                        // Main repo `.git` is typically `wt_gitdir/../..`
                        if let Some(main_git_dir) = wt_gitdir.parent().and_then(|p| p.parent()) {
                            for sub in ["objects", "refs", "logs"] {
                                let p = main_git_dir.join(sub);
                                if p.is_dir() {
                                    let s = p.to_string_lossy().into_owned();
                                    args.extend(["--bind".into(), s.clone(), s]);
                                }
                            }
                            for sub in ["packed-refs", "HEAD"] {
                                let p = main_git_dir.join(sub);
                                if p.is_file() {
                                    let s = p.to_string_lossy().into_owned();
                                    args.extend(["--bind".into(), s.clone(), s]);
                                }
                            }
                            for ro_sub in ["hooks", "config"] {
                                let p = main_git_dir.join(ro_sub);
                                if p.exists() {
                                    let s = p.to_string_lossy().into_owned();
                                    args.extend(["--ro-bind".into(), s.clone(), s]);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Overlay protected VCS/agent subpaths inside workspace root as read-only
    for sub in PROTECTED_VCS_AND_AGENT_SUBPATHS {
        let p = canon_root.join(sub);
        if p.exists() {
            let s = p.to_string_lossy().into_owned();
            args.extend(["--ro-bind".into(), s.clone(), s]);
        }
    }
}
