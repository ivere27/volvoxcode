//! macOS OS sandbox driver using `/usr/bin/sandbox-exec` with dynamic SBPL profile generation.

use std::fs;
use std::path::{Path, PathBuf};

use crate::agent::sandbox::fs_jail::{
    builtin_sensitive_deny_paths, expand_tilde, normalize_lexical, resolve_deepest_real_path,
    user_home_dir, PROTECTED_VCS_AND_AGENT_SUBPATHS,
};
use crate::agent::sandbox::policy::{NetworkMode, ReadBoundary, SandboxMode, ToolchainMountMode};

use super::SandboxLaunchSpec;

/// Canonicalizes a path for macOS Seatbelt (resolving `/tmp -> /private/tmp`, `/var -> /private/var`,
/// `/etc -> /private/etc`, and deepest existing ancestor for non-existent paths).
pub fn canonicalize_sbpl_path(path: &Path) -> PathBuf {
    let resolved = resolve_deepest_real_path(&normalize_lexical(path));
    // Even on non-macOS CI hosts, normalize `/tmp`, `/var`, `/etc` helpers cleanly;
    // on actual macOS `fs::canonicalize` already yields `/private/...`.
    resolved
}

fn escape_sbpl_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Generates a dynamic Seatbelt Profile Language (SBPL) profile for `spec`.
pub fn generate_sbpl_profile(spec: &SandboxLaunchSpec) -> String {
    let policy = &spec.policy;
    let canon_root = canonicalize_sbpl_path(&spec.effective_root);
    let canon_tmp = canonicalize_sbpl_path(&spec.session_tmp_dir);
    let canon_vxc_home = spec.volvoxcode_home.as_deref().map(canonicalize_sbpl_path);

    let mut sbpl = String::with_capacity(2048);
    sbpl.push_str("(version 1)\n");
    sbpl.push_str("(deny default)\n");
    sbpl.push_str("(allow process-exec)\n");
    sbpl.push_str("(allow process-fork)\n");
    sbpl.push_str("(allow process-info* (target same-sandbox))\n");
    sbpl.push_str("(allow signal (target same-sandbox))\n");
    sbpl.push_str("(allow sysctl-read)\n");
    sbpl.push_str(
        "(allow mach-lookup (global-name \"com.apple.system.opendirectoryd.libinfo\"))\n",
    );
    sbpl.push_str("(allow ipc-posix-sem)\n");
    sbpl.push_str("(allow ipc-posix-shm)\n");
    sbpl.push_str("(allow file-read* file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n");
    sbpl.push_str("(allow file-read* (literal \"/dev/random\") (literal \"/dev/urandom\") (subpath \"/dev/fd\"))\n");

    // 1. Read boundary
    let user_deny_paths: Vec<PathBuf> = policy
        .sandbox
        .filesystem
        .deny_read_paths
        .iter()
        .filter(|raw| !raw.contains('*') && !raw.contains('?'))
        .map(|raw| {
            let p = expand_tilde(raw.trim());
            let full = if p.is_absolute() {
                p
            } else {
                canon_root.join(p)
            };
            canonicalize_sbpl_path(&full)
        })
        .collect();

    match policy.sandbox.filesystem.read_boundary {
        ReadBoundary::HostExceptDenied => {
            sbpl.push_str("(allow file-read*)\n");
            // Deny <VOLVOXCODE_HOME> first, then carve out active workspace/worktree and session_tmp_dir.
            if let Some(vxc_home) = &canon_vxc_home {
                let esc = escape_sbpl_str(&vxc_home.to_string_lossy());
                sbpl.push_str(&format!("(deny file-read* (subpath \"{esc}\"))\n"));
            }
            let root_esc = escape_sbpl_str(&canon_root.to_string_lossy());
            let tmp_esc = escape_sbpl_str(&canon_tmp.to_string_lossy());
            sbpl.push_str(&format!("(allow file-read* (subpath \"{root_esc}\"))\n"));
            sbpl.push_str(&format!("(allow file-read* (subpath \"{tmp_esc}\"))\n"));

            // Emit built-in sensitive paths and user deny_read_paths AFTER the workspace carve-out
            // so SBPL last-rule precedence guarantees workspace-interior denies (e.g. `.env`) hold.
            let mut deny_paths = builtin_sensitive_deny_paths(None);
            deny_paths.extend(user_deny_paths.iter().cloned());
            for p in &deny_paths {
                let c = canonicalize_sbpl_path(p);
                let esc = escape_sbpl_str(&c.to_string_lossy());
                if c.is_file() {
                    sbpl.push_str(&format!("(deny file-read* (literal \"{esc}\"))\n"));
                } else {
                    sbpl.push_str(&format!("(deny file-read* (subpath \"{esc}\"))\n"));
                }
            }
        }
        ReadBoundary::WorkspaceOnly => {
            // Allow stat/lstat/readlink so dyld, shells, and getcwd() can resolve symlinks
            // (`/var -> /private/var`, `/tmp -> /private/tmp`, `/etc -> /private/etc`) and
            // traverse ancestor directories without granting `file-read-data`.
            sbpl.push_str("(allow file-read-metadata)\n");
            // dyld and getcwd() require reading the root inode itself (`literal "/"` only,
            // never `subpath "/"`); without this macOS 15 dyld aborts with SIGABRT before exec.
            sbpl.push_str("(allow file-read* (literal \"/\"))\n");
            for sys_dir in [
                "/usr",
                "/bin",
                "/sbin",
                "/etc",
                "/var/db",
                "/System/Library",
                "/System/Cryptexes",
                "/System/Volumes/Preboot/Cryptexes",
                "/Library/Apple",
                "/Library/Developer",
                "/Library/Preferences",
                "/opt/homebrew",
                "/private/etc",
                "/private/var/db",
                "/private/var/select",
            ] {
                sbpl.push_str(&format!(
                    "(allow file-read* (subpath \"{}\"))\n",
                    escape_sbpl_str(sys_dir)
                ));
            }
            for exec_dir in [
                "/usr/lib",
                "/System/Library",
                "/System/Cryptexes",
                "/System/Volumes/Preboot/Cryptexes",
                "/Library/Apple",
                "/opt/homebrew",
                "/usr/local/lib",
            ] {
                sbpl.push_str(&format!(
                    "(allow file-map-executable (subpath \"{}\"))\n",
                    escape_sbpl_str(exec_dir)
                ));
            }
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
                        let tc = canonicalize_sbpl_path(&home.join(rel));
                        sbpl.push_str(&format!(
                            "(allow file-read* (subpath \"{}\"))\n",
                            escape_sbpl_str(&tc.to_string_lossy())
                        ));
                    }
                }
            }
            let root_esc = escape_sbpl_str(&canon_root.to_string_lossy());
            let tmp_esc = escape_sbpl_str(&canon_tmp.to_string_lossy());
            sbpl.push_str(&format!("(allow file-read* (subpath \"{root_esc}\"))\n"));
            sbpl.push_str(&format!("(allow file-read* (subpath \"{tmp_esc}\"))\n"));
            for extra in &policy.sandbox.filesystem.extra_read_paths {
                let c = canonicalize_sbpl_path(&expand_tilde(extra.trim()));
                sbpl.push_str(&format!(
                    "(allow file-read* (subpath \"{}\"))\n",
                    escape_sbpl_str(&c.to_string_lossy())
                ));
            }
            // Emit user deny_read_paths AFTER workspace/extra allows so SBPL last-rule wins.
            for c in &user_deny_paths {
                let esc = escape_sbpl_str(&c.to_string_lossy());
                if c.is_file() {
                    sbpl.push_str(&format!("(deny file-read* (literal \"{esc}\"))\n"));
                } else {
                    sbpl.push_str(&format!("(deny file-read* (subpath \"{esc}\"))\n"));
                }
            }
        }
    }

    // 2. Write boundary
    match policy.sandbox.mode {
        SandboxMode::ReadOnly => {
            sbpl.push_str("(deny file-write*)\n");
        }
        SandboxMode::WorkspaceWrite => {
            let root_esc = escape_sbpl_str(&canon_root.to_string_lossy());
            let tmp_esc = escape_sbpl_str(&canon_tmp.to_string_lossy());
            sbpl.push_str(&format!("(allow file-write* (subpath \"{root_esc}\"))\n"));
            sbpl.push_str(&format!("(allow file-write* (subpath \"{tmp_esc}\"))\n"));
            for extra in &policy.sandbox.filesystem.extra_write_paths {
                let c = canonicalize_sbpl_path(&expand_tilde(extra.trim()));
                sbpl.push_str(&format!(
                    "(allow file-write* (subpath \"{}\"))\n",
                    escape_sbpl_str(&c.to_string_lossy())
                ));
            }
            if !policy.sandbox.filesystem.allow_vcs_metadata_write {
                // Protect `.git` pointer file in GIT_WORKTREE
                let dot_git = canon_root.join(".git");
                if fs::symlink_metadata(&dot_git)
                    .map(|m| m.is_file())
                    .unwrap_or(false)
                {
                    let esc = escape_sbpl_str(&dot_git.to_string_lossy());
                    sbpl.push_str(&format!("(deny file-write* (literal \"{esc}\"))\n"));
                }
                for sub in PROTECTED_VCS_AND_AGENT_SUBPATHS {
                    let p = canon_root.join(sub);
                    let esc = escape_sbpl_str(&p.to_string_lossy());
                    sbpl.push_str(&format!("(deny file-write* (subpath \"{esc}\"))\n"));
                }
            }
            for raw in &policy.sandbox.filesystem.deny_write_paths {
                if !raw.contains('*') && !raw.contains('?') {
                    let p = expand_tilde(raw.trim());
                    let full = if p.is_absolute() {
                        p
                    } else {
                        canon_root.join(p)
                    };
                    let c = canonicalize_sbpl_path(&full);
                    let esc = escape_sbpl_str(&c.to_string_lossy());
                    sbpl.push_str(&format!("(deny file-write* (subpath \"{esc}\"))\n"));
                }
            }
        }
        SandboxMode::Unrestricted => {
            sbpl.push_str("(allow file-write*)\n");
        }
    }

    // 3. Network boundary
    match policy.sandbox.network.shell_mode {
        NetworkMode::Off => {
            sbpl.push_str("(deny network*)\n");
        }
        NetworkMode::Allowlist | NetworkMode::AllowPublic => {
            sbpl.push_str("(deny network*)\n");
            if let Some(port) = spec.proxy_tcp_port {
                sbpl.push_str(&format!(
                    "(allow network-outbound (remote ip \"localhost:{port}\"))\n"
                ));
            }
        }
        NetworkMode::Unrestricted => {
            sbpl.push_str("(allow network*)\n");
        }
    }

    sbpl
}

/// Builds `/usr/bin/sandbox-exec` args for `spec`.
pub fn build_seatbelt_args(spec: &SandboxLaunchSpec) -> Vec<String> {
    let profile = generate_sbpl_profile(spec);
    let mut args = vec![
        "-p".into(),
        profile,
        "--".into(),
        spec.shell_program.clone(),
    ];
    args.extend(spec.shell_args.iter().cloned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::sandbox::policy::ExecutionPolicy;
    use std::collections::BTreeMap;

    fn sample_spec(policy: ExecutionPolicy) -> SandboxLaunchSpec {
        SandboxLaunchSpec {
            policy,
            effective_root: PathBuf::from("/tmp/vxc_test_repo"),
            cwd: PathBuf::from("/tmp/vxc_test_repo"),
            volvoxcode_home: Some(PathBuf::from("/tmp/vxc_home")),
            session_tmp_dir: PathBuf::from("/tmp/vxc_home/tmp/ses_1"),
            shell_program: "/bin/bash".into(),
            shell_args: vec!["-c".into(), "echo hi".into()],
            env: BTreeMap::new(),
            proxy_uds_path: None,
            proxy_tcp_port: Some(18080),
        }
    }

    #[test]
    fn sbpl_host_except_denied_protects_vcs_and_blocks_network_off() {
        let mut pol = ExecutionPolicy::default_coding();
        pol.sandbox.network.shell_mode = NetworkMode::Off;
        let spec = sample_spec(pol);
        let sbpl = generate_sbpl_profile(&spec);
        assert!(sbpl.contains("(version 1)"));
        assert!(sbpl.contains("(deny default)"));
        assert!(sbpl.contains("(allow file-read*)"));
        let sbpl_posix = sbpl.replace("\\\\", "/");
        assert!(sbpl_posix.contains(".git/hooks"));
        assert!(sbpl_posix.contains(".git/config"));
        assert!(sbpl.contains("(deny network*)"));
        assert!(!sbpl.contains("localhost:18080"));
    }

    #[test]
    fn sbpl_workspace_only_and_allowlist_proxy() {
        let mut pol = ExecutionPolicy::strict();
        pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
        let spec = sample_spec(pol);
        let sbpl = generate_sbpl_profile(&spec);
        assert!(!sbpl.contains("(allow file-read*)\n"));
        assert!(sbpl.contains("(allow file-read-metadata)\n"));
        assert!(sbpl.contains("(allow file-read* (literal \"/\"))\n"));
        assert!(sbpl.contains("(allow file-read* (subpath \"/etc\"))\n"));
        assert!(sbpl.contains("(allow file-map-executable (subpath \"/usr/lib\"))\n"));
        assert!(sbpl.contains("/System/Library"));
        assert!(sbpl.contains("/System/Volumes/Preboot/Cryptexes"));
        assert!(sbpl.contains("(allow network-outbound (remote ip \"localhost:18080\"))"));
    }

    #[test]
    fn sbpl_emits_workspace_deny_read_paths_after_workspace_allow() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        fs::write(&env_file, "SECRET=1").unwrap();
        let canon_root = canonicalize_sbpl_path(dir.path());
        let canon_env = canonicalize_sbpl_path(&env_file);

        for boundary in [ReadBoundary::HostExceptDenied, ReadBoundary::WorkspaceOnly] {
            let mut pol = ExecutionPolicy::default_coding();
            pol.sandbox.filesystem.read_boundary = boundary;
            pol.sandbox.filesystem.deny_read_paths.push(".env".into());
            let mut spec = sample_spec(pol);
            spec.effective_root = dir.path().to_path_buf();
            spec.cwd = dir.path().to_path_buf();

            let sbpl = generate_sbpl_profile(&spec);
            let allow_idx = sbpl
                .find(&format!(
                    "(allow file-read* (subpath \"{}\"))",
                    escape_sbpl_str(&canon_root.to_string_lossy())
                ))
                .expect("workspace allow rule must exist");
            let deny_idx = sbpl
                .find(&format!(
                    "(deny file-read* (literal \"{}\"))",
                    escape_sbpl_str(&canon_env.to_string_lossy())
                ))
                .expect("workspace .env deny rule must exist");
            assert!(
                deny_idx > allow_idx,
                "deny_read_paths rule must appear AFTER workspace allow in SBPL ({boundary:?}):\n{sbpl}"
            );
        }
    }
}
