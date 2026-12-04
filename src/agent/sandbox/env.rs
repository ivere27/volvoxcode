//! Environment variable scrubbing and per-session writable temp/cache redirection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use super::policy::{EnvIsolationMode, ExecutionPolicy, ReadBoundary};

/// Safe baseline environment variables retained under `EnvIsolationMode::Scrubbed`.
const SAFE_BASELINE_VARS: &[&str] = &[
    "PATH",
    "LANG",
    "TERM",
    "COLORTERM",
    "TZ",
    "USER",
    "LOGNAME",
    "SHELL",
    "HOME",
    "RUSTUP_HOME",
    "CARGO_HOME",
    "GOPATH",
    "NVM_DIR",
    "PYENV_ROOT",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "XDG_RUNTIME_DIR",
    "EDITOR",
    "VISUAL",
    "PAGER",
    // Windows runtime essentials
    "SystemRoot",
    "SYSTEMROOT",
    "SystemDrive",
    "COMSPEC",
    "ComSpec",
    "PATHEXT",
    "WINDIR",
    "OS",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PSModulePath",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "CommonProgramFiles",
    "ProgramData",
];

/// Case-insensitive suffixes treated as secrets under `InheritMinusSecrets`.
const SECRET_SUFFIXES: &[&str] = &[
    "_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "_API_KEY",
    "_ACCESS_KEY",
    "_PRIVATE_KEY",
    "_AUTH",
];

/// Case-insensitive prefixes treated as secrets under `InheritMinusSecrets`.
const SECRET_PREFIXES: &[&str] = &[
    "AWS_",
    "VOLVOXCODE_",
    "OPENAI_",
    "ANTHROPIC_",
    "GEMINI_",
    "GOOGLE_API_",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "PYPI_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "DOCKER_",
    "KUBECONFIG",
    "AZURE_",
    "GCP_",
    "SLACK_",
    "TELEGRAM_",
    "DISCORD_",
];

/// Returns the per-session writable temporary directory `<volvoxcode_home>/tmp/<session_id>`
/// and ensures standard cache subdirectories exist.
pub fn ensure_session_tmp_dir(
    volvoxcode_home: &Path,
    session_id: &str,
) -> std::io::Result<PathBuf> {
    let dir_name = sanitize_session_dir_name(session_id);
    let root = volvoxcode_home.join("tmp").join(dir_name);
    for sub in ["tmp", "cache", "go-cache", "pip-cache", "npm-cache"] {
        std::fs::create_dir_all(root.join(sub))?;
    }
    Ok(root)
}

/// Returns the per-session runtime socket directory `<volvoxcode_home>/run/<session_id>`
/// (kept separate from the writable `session_tmp_dir` so `proxy.sock` can be mounted read-only).
pub fn ensure_session_run_dir(
    volvoxcode_home: &Path,
    session_id: &str,
) -> std::io::Result<PathBuf> {
    let dir_name = sanitize_session_dir_name(session_id);
    let root = volvoxcode_home.join("run").join(dir_name);
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

fn sanitize_session_dir_name(session_id: &str) -> String {
    let safe_id: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if safe_id.is_empty() {
        "default".to_string()
    } else {
        safe_id
    }
}

/// Returns `true` if `name` matches a built-in secret environment variable pattern.
pub fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if SECRET_PREFIXES.iter().any(|p| upper.starts_with(p)) {
        return true;
    }
    if SECRET_SUFFIXES.iter().any(|s| upper.ends_with(s)) {
        return true;
    }
    false
}

/// Builds a scrubbed environment map for a child process according to `ExecutionPolicy`.
pub fn build_scrubbed_env(
    policy: &ExecutionPolicy,
    host_env: &[(String, String)],
    session_tmp: Option<&Path>,
    proxy_url: Option<&str>,
    extra_overrides: Option<&BTreeMap<String, String>>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    if policy.is_yolo() || policy.sandbox.env.mode == EnvIsolationMode::InheritAll {
        for (k, v) in host_env {
            out.insert(k.clone(), v.clone());
        }
        if let Some(extra) = extra_overrides {
            for (k, v) in extra {
                out.insert(k.clone(), v.clone());
            }
        }
        if let Some(url) = proxy_url {
            apply_proxy_env(&mut out, url);
        }
        return out;
    }

    let deny_set: Vec<String> = policy
        .sandbox
        .env
        .deny_env
        .iter()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();
    let pass_set: Vec<String> = policy
        .sandbox
        .env
        .pass_env
        .iter()
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty())
        .collect();

    let is_denied = |k: &str| {
        let upper = k.to_ascii_uppercase();
        deny_set.iter().any(|d| d == &upper)
    };
    let is_passed = |k: &str| {
        let upper = k.to_ascii_uppercase();
        pass_set.iter().any(|p| p == &upper)
    };

    match policy.sandbox.env.mode {
        EnvIsolationMode::Scrubbed => {
            for (k, v) in host_env {
                if is_denied(k) {
                    continue;
                }
                let is_safe_baseline = SAFE_BASELINE_VARS.iter().any(|b| b.eq_ignore_ascii_case(k))
                    || k.starts_with("LC_");
                if is_safe_baseline || is_passed(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        EnvIsolationMode::InheritMinusSecrets => {
            for (k, v) in host_env {
                if is_denied(k) {
                    continue;
                }
                if !is_secret_env_name(k) || is_passed(k) {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        EnvIsolationMode::InheritAll => {
            unreachable!("handled above")
        }
    }

    // Apply caller-provided overrides (still respecting deny_env).
    if let Some(extra) = extra_overrides {
        for (k, v) in extra {
            if !is_denied(k) {
                out.insert(k.clone(), v.clone());
            }
        }
    }

    // Redirect writable temp & compiler/package caches to per-session temp directory.
    if let Some(tmp_root) = session_tmp {
        let tmp_dir = tmp_root.join("tmp");
        let cache_dir = tmp_root.join("cache");
        let go_cache = tmp_root.join("go-cache");
        let pip_cache = tmp_root.join("pip-cache");
        let npm_cache = tmp_root.join("npm-cache");

        let tmp_str = tmp_dir.to_string_lossy().into_owned();
        out.insert("TMPDIR".into(), tmp_str.clone());
        out.insert("TEMP".into(), tmp_str.clone());
        out.insert("TMP".into(), tmp_str);
        out.insert(
            "XDG_CACHE_HOME".into(),
            cache_dir.to_string_lossy().into_owned(),
        );
        out.insert("GOCACHE".into(), go_cache.to_string_lossy().into_owned());
        out.insert(
            "PIP_CACHE_DIR".into(),
            pip_cache.to_string_lossy().into_owned(),
        );
        out.insert(
            "npm_config_cache".into(),
            npm_cache.to_string_lossy().into_owned(),
        );

        if policy.sandbox.filesystem.read_boundary == ReadBoundary::WorkspaceOnly {
            out.insert("HOME".into(), tmp_root.to_string_lossy().into_owned());
        }
    }

    if let Some(url) = proxy_url {
        apply_proxy_env(&mut out, url);
    }

    out
}

fn apply_proxy_env(env: &mut BTreeMap<String, String>, proxy_url: &str) {
    for key in [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ] {
        env.insert(key.into(), proxy_url.to_string());
    }
    env.insert("NO_PROXY".into(), String::new());
    env.insert("no_proxy".into(), String::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubbed_mode_drops_secrets_and_redirects_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let session_tmp = ensure_session_tmp_dir(tmp.path(), "ses_123").unwrap();
        let host_env = vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("LANG".into(), "en_US.UTF-8".into()),
            ("LC_ALL".into(), "C.UTF-8".into()),
            ("OPENAI_API_KEY".into(), "sk-secret".into()),
            ("AWS_SECRET_ACCESS_KEY".into(), "aws-secret".into()),
            ("VOLVOXCODE_TOKEN".into(), "vxc-secret".into()),
            ("CUSTOM_PASS".into(), "allowed-val".into()),
        ];

        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.env.pass_env.push("CUSTOM_PASS".into());

        let env = build_scrubbed_env(
            &policy,
            &host_env,
            Some(&session_tmp),
            Some("http://127.0.0.1:9999"),
            None,
        );

        assert_eq!(env.get("PATH").map(String::as_str), Some("/usr/bin:/bin"));
        assert_eq!(env.get("LC_ALL").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(
            env.get("CUSTOM_PASS").map(String::as_str),
            Some("allowed-val")
        );
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("AWS_SECRET_ACCESS_KEY"));
        assert!(!env.contains_key("VOLVOXCODE_TOKEN"));
        assert!(env.get("TMPDIR").unwrap().contains("ses_123"));
        assert!(env.get("GOCACHE").unwrap().contains("go-cache"));
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:9999")
        );
    }

    #[test]
    fn inherit_minus_secrets_strips_all_secret_patterns() {
        let mut policy = ExecutionPolicy::default_coding();
        policy.sandbox.env.mode = EnvIsolationMode::InheritMinusSecrets;
        let host_env = vec![
            ("SAFE_VAR".into(), "1".into()),
            ("OPENAI_API_KEY".into(), "sk-1".into()),
            ("MY_DB_PASSWORD".into(), "pw".into()),
            ("VOLVOXCODE_HOME".into(), "/home/u/.volvoxcode".into()),
        ];
        let env = build_scrubbed_env(&policy, &host_env, None, None, None);
        assert_eq!(env.get("SAFE_VAR").map(String::as_str), Some("1"));
        assert!(!env.contains_key("OPENAI_API_KEY"));
        assert!(!env.contains_key("MY_DB_PASSWORD"));
        assert!(!env.contains_key("VOLVOXCODE_HOME"));
    }

    #[test]
    fn yolo_inherits_everything() {
        let policy = ExecutionPolicy::yolo();
        let host_env = vec![("OPENAI_API_KEY".into(), "sk-1".into())];
        let env = build_scrubbed_env(&policy, &host_env, None, None, None);
        assert_eq!(env.get("OPENAI_API_KEY").map(String::as_str), Some("sk-1"));
    }
}
