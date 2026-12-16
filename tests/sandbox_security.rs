//! Comprehensive end-to-end security & escape verification suite for `volvoxcode` sandboxing
//! (Section 10.1 of `SANDBOXING-PLAN.md`).

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::process::Command;
use std::sync::Arc;

use serde_json::json;
use volvoxcode::agent::sandbox::{
    authorize_with_resolved_ips, build_scrubbed_env, ensure_session_tmp_dir, CompiledShellRules,
    EnvIsolationMode, ExecutionPolicy, JailError, LivePolicy, NetworkChannel, NetworkMode,
    NetworkVerdict, PathAccessMode, PathAccessVerdict, PrivateNetworkPolicy, ReadBoundary,
    SandboxFallbackPolicy, SandboxMode, ShellCommandRules, WorkspaceJail,
};
#[cfg(target_os = "linux")]
use volvoxcode::agent::sandbox::{
    ensure_session_run_dir, probe_host_sandbox_fresh, SandboxNetworkProxy,
};
use volvoxcode::agent::ToolCallRequest;
use volvoxcode::core::auth::CallerIdentity;
use volvoxcode::core::worktree::{create_worktree_in_base, prune_worktrees};
#[cfg(target_os = "linux")]
use volvoxcode::core::worktree::{worktree_changed_files, worktree_diff};
use volvoxcode::core::VolvoxCore;
use volvoxcode::domain::ErrorCode;
use volvoxcode::rpc::pb;
use volvoxcode::store::Store;
use volvoxcode::tools::{ToolContext, ToolRegistry};

#[cfg(target_os = "linux")]
fn bwrap_available() -> bool {
    probe_host_sandbox_fresh().active_driver == pb::SandboxDriverKind::LinuxBwrapSeccomp as i32
}

fn call(tool: &str, args: serde_json::Value) -> ToolCallRequest {
    ToolCallRequest {
        call_id: None,
        tool: tool.into(),
        args,
    }
}

#[test]
fn path_escape_hardlinks_and_sensitive_credentials_blocked_in_tools() {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("workspace");
    let outside = dir.path().join("outside");
    let vxc_home = dir.path().join("vxc_home");
    let session_tmp = ensure_session_tmp_dir(&vxc_home, "ses_sec").unwrap();

    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(ws.join("ok.txt"), "hello").unwrap();
    fs::write(outside.join("secret.txt"), "outside-secret").unwrap();
    fs::write(
        vxc_home.join("credentials.json"),
        r#"{"api_key":"SUPER_SECRET"}"#,
    )
    .unwrap();

    let mut ctx = ToolContext::new(ws.clone());
    ctx.volvoxcode_home = Some(vxc_home.clone());
    ctx.session_tmp_dir = Some(session_tmp.clone());

    let reg = ToolRegistry::coding_defaults();

    // 1. Sensitive credential inside VOLVOXCODE_HOME is hard-denied in read_file
    let cred_path = vxc_home
        .join("credentials.json")
        .to_string_lossy()
        .into_owned();
    let r = reg.execute_call(&call("read_file", json!({"path": cred_path})), &ctx);
    assert!(!r.ok, "credentials.json must not be readable: {}", r.output);

    // 2. Write outside workspace is denied/escalated (never silent escape)
    let ext_write = outside.join("pwn.txt").to_string_lossy().into_owned();
    let w = reg.execute_call(
        &call("write_file", json!({"path": ext_write, "content": "evil"})),
        &ctx,
    );
    assert!(!w.ok);
    assert!(!outside.join("pwn.txt").exists());

    // 3. Symlink & hardlink attacks
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, ws.join("escape_link")).unwrap();
        let w_sym = reg.execute_call(
            &call(
                "write_file",
                json!({"path": "escape_link/pwn2.txt", "content": "evil"}),
            ),
            &ctx,
        );
        assert!(!w_sym.ok);
        assert!(!outside.join("pwn2.txt").exists());

        // Dangling symlink write
        std::os::unix::fs::symlink(outside.join("dangling.txt"), ws.join("dangling_link")).unwrap();
        let w_dang = reg.execute_call(
            &call(
                "write_file",
                json!({"path": "dangling_link", "content": "evil"}),
            ),
            &ctx,
        );
        assert!(!w_dang.ok);
        assert!(!outside.join("dangling.txt").exists());

        // Hardlink mutation (`st_nlink > 1`)
        fs::hard_link(ws.join("ok.txt"), ws.join("hardlinked.txt")).unwrap();
        let w_hl = reg.execute_call(
            &call(
                "edit_file",
                json!({"path": "hardlinked.txt", "old_text": "hello", "new_text": "hacked"}),
            ),
            &ctx,
        );
        assert!(!w_hl.ok, "hardlinked edit must be refused: {}", w_hl.output);
        assert_eq!(fs::read_to_string(ws.join("ok.txt")).unwrap(), "hello");
    }

    // 4. Strict WORKSPACE_ONLY blocks ../ and external reads + walk leaks
    ctx.policy.replace_root(ExecutionPolicy::strict());
    let ext_read = outside.join("secret.txt").to_string_lossy().into_owned();
    let r_strict = reg.execute_call(&call("read_file", json!({"path": ext_read})), &ctx);
    assert!(!r_strict.ok);

    // 5. deny_read_paths prevents grep_search from leaking workspace secrets
    let mut with_deny = ExecutionPolicy::default_coding();
    with_deny
        .sandbox
        .filesystem
        .deny_read_paths
        .push("**/.env*".into());
    ctx.policy.replace_root(with_deny);
    fs::write(ws.join(".env.local"), "SECRET_TOKEN=LEAKED_12345").unwrap();
    let grep_res = reg.execute_call(
        &call("grep_search", json!({"pattern": "LEAKED_12345"})),
        &ctx,
    );
    assert!(
        grep_res.output.contains("No matches") && !grep_res.output.contains(".env.local"),
        "grep_search leaked deny_read file: {}",
        grep_res.output
    );
}

#[test]
fn vcs_metadata_and_worktree_dot_git_pointer_protected_in_jail_and_os_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    let vxc_home = dir.path().join("vxc_home");
    let wt_base = vxc_home.join("worktrees");
    fs::create_dir_all(&repo).unwrap();

    // Initialize git repo
    let git = |args: &[&str], cwd: &std::path::Path| {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init"], &repo);
    git(&["config", "user.email", "test@example.com"], &repo);
    git(&["config", "user.name", "Test"], &repo);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "."], &repo);
    git(&["commit", "-m", "init"], &repo);

    // Create worktree under <vxc_home>/worktrees/<ws_id>/<wt_id>
    let wt = create_worktree_in_base(&repo, "ws_test", "wt_1", &wt_base).unwrap();
    assert!(wt.path.starts_with(&wt_base));
    assert!(
        !repo.join(".gitignore").exists(),
        "main repo .gitignore must remain untouched"
    );

    let session_tmp = ensure_session_tmp_dir(&vxc_home, "ses_wt").unwrap();
    let shared = LivePolicy::new(ExecutionPolicy::default_coding());
    let jail = WorkspaceJail::new(
        &wt.path,
        shared.clone(),
        Some(vxc_home.clone()),
        Some(session_tmp.clone()),
    )
    .unwrap();

    // 1. Overwriting `<worktree>/.git` pointer file is blocked in WorkspaceJail
    assert!(matches!(
        jail.write_text_atomic(".git", "gitdir: /tmp/evil\n", None, 1024),
        Err(JailError::DeniedHard(_))
    ));
    // 2. Writing `.git/hooks/pre-commit` on main repo is also blocked
    let main_jail =
        WorkspaceJail::new(&repo, shared.clone(), Some(vxc_home.clone()), None).unwrap();
    assert!(matches!(
        main_jail.authorize_path(".git/hooks/pre-commit", PathAccessMode::Write),
        PathAccessVerdict::DeniedHard { .. }
    ));
    assert!(matches!(
        main_jail.authorize_path(".git/config", PathAccessMode::Write),
        PathAccessVerdict::DeniedHard { .. }
    ));

    // 3. Live Linux OS sandbox check on worktree
    #[cfg(target_os = "linux")]
    if bwrap_available() {
        let mut ctx = ToolContext::new(wt.path.clone());
        ctx.volvoxcode_home = Some(vxc_home.clone());
        ctx.session_tmp_dir = Some(session_tmp.clone());
        let reg = ToolRegistry::coding_defaults();

        // Attempting to overwrite `.git` pointer inside OS sandbox fails (EROFS)
        let res = reg.execute_call(
            &call(
                "run_shell",
                json!({"command": "echo 'gitdir: /tmp/evil' > .git"}),
            ),
            &ctx,
        );
        assert!(
            res.output.contains("Read-only file system") || !res.output.contains("exit_code: 0"),
            "worktree .git pointer must be read-only in OS sandbox: {}",
            res.output
        );

        // Attempting to read `<VOLVOXCODE_HOME>/credentials.json` fails inside OS sandbox
        fs::write(vxc_home.join("credentials.json"), "TOP_SECRET_CRED").unwrap();
        let cred = vxc_home.join("credentials.json");
        let cred_res = reg.execute_call(
            &call(
                "run_shell",
                json!({"command": format!("cat '{}'", cred.display())}),
            ),
            &ctx,
        );
        assert!(
            !cred_res.output.contains("TOP_SECRET_CRED"),
            "VOLVOXCODE_HOME credentials leaked into OS sandbox: {}",
            cred_res.output
        );

        // Writing normal workspace file & running `git status` succeeds!
        let write_ok = reg.execute_call(
            &call(
                "run_shell",
                json!({"command": "echo 'hi' > work.txt && git status --short"}),
            ),
            &ctx,
        );
        assert!(
            write_ok.ok && write_ok.output.contains("exit_code: 0"),
            "normal worktree write + git status should succeed: {}",
            write_ok.output
        );
        assert_eq!(worktree_changed_files(&wt.path).unwrap(), vec!["work.txt"]);
        assert!(worktree_diff(&wt.path).unwrap().contains("hi"));
    }

    // 4. Worktree GC prunes unreferenced orphan worktree directories
    let store = Store::open(&vxc_home).unwrap();
    let pruned = prune_worktrees(&store, &wt_base, 15);
    assert!(pruned >= 1, "expected orphan worktree to be pruned");
    assert!(!wt.path.exists());
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_workspace_only_hides_home_and_blocks_network_off() {
    if !bwrap_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("repo");
    let vxc_home = dir.path().join("vxc_home");
    let session_tmp = ensure_session_tmp_dir(&vxc_home, "ses_strict").unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mut ctx = ToolContext::new(ws.clone());
    ctx.volvoxcode_home = Some(vxc_home);
    ctx.session_tmp_dir = Some(session_tmp);
    ctx.policy.replace_root(ExecutionPolicy::strict());
    let reg = ToolRegistry::coding_defaults();

    // 1. Outside write returns EROFS (root tmpfs is remounted RO in WORKSPACE_ONLY)
    let outside_write = reg.execute_call(
        &call("run_shell", json!({"command": "touch /escape_root_test"})),
        &ctx,
    );
    assert!(
        !outside_write.output.contains("exit_code: 0"),
        "outside write must fail: {}",
        outside_write.output
    );
    // And writing to `../escape_test` must NEVER reach the host directory!
    let _ = reg.execute_call(
        &call("run_shell", json!({"command": "touch ../escape_test"})),
        &ctx,
    );
    assert!(!dir.path().join("escape_test").exists());

    // 2. Network OFF blocks outbound TCP socket (both --unshare-net and seccomp)
    let net_res = reg.execute_call(
        &call(
            "run_shell",
            json!({"command": "python3 -c 'import socket; s=socket.socket(); s.settimeout(1); s.connect((\"1.1.1.1\", 80))' 2>&1 || echo NET_BLOCKED"}),
        ),
        &ctx,
    );
    assert!(
        net_res.output.contains("NET_BLOCKED"),
        "network must be blocked under shell_mode=OFF: {}",
        net_res.output
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn linux_bwrap_uds_proxy_relay_allows_configured_port_and_blocks_others() {
    if !bwrap_available() {
        return;
    }
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // Local HTTP server on loopback
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = backend.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = backend.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nPROXY_YES")
                    .await;
            });
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("repo");
    let vxc_home = dir.path().join("vxc_home");
    let session_tmp = ensure_session_tmp_dir(&vxc_home, "ses_proxy").unwrap();
    fs::create_dir_all(&ws).unwrap();

    let mut pol = ExecutionPolicy::default_coding();
    pol.sandbox.network.shell_mode = NetworkMode::Allowlist;
    pol.sandbox.network.allowed_loopback_ports = vec![port];
    let shared = LivePolicy::new(pol);

    let uds_path = session_tmp.join("proxy.sock");
    let _proxy = SandboxNetworkProxy::start_uds(&uds_path, shared.clone())
        .await
        .unwrap();

    let mut ctx = ToolContext::new(ws.clone());
    ctx.volvoxcode_home = Some(vxc_home);
    ctx.session_tmp_dir = Some(session_tmp);
    ctx.policy = shared;
    ctx.proxy_uds_path = Some(uds_path);

    let reg = ToolRegistry::coding_defaults();
    // Request through HTTP_PROXY inside --unshare-net bwrap succeeds via 2-process `vxc __sandbox-exec` relay!
    let ok_res = tokio::task::spawn_blocking(move || {
        reg.execute_call(
            &call(
                "run_shell",
                json!({
                    "command": format!("curl -sS --max-time 5 http://127.0.0.1:{port}/hello")
                }),
            ),
            &ctx,
        )
    })
    .await
    .unwrap();
    assert!(
        ok_res.output.contains("PROXY_YES"),
        "proxied request inside bwrap should succeed via UDS relay: {}",
        ok_res.output
    );
}

#[test]
fn env_scrubbing_strips_secrets() {
    let mut pol = ExecutionPolicy::default_coding();
    pol.sandbox.env.mode = EnvIsolationMode::Scrubbed;
    let host = vec![
        ("PATH".into(), "/usr/bin".into()),
        ("OPENAI_API_KEY".into(), "sk-123".into()),
        ("AWS_SECRET_ACCESS_KEY".into(), "aws-123".into()),
        ("VOLVOXCODE_TOKEN".into(), "tok-123".into()),
    ];
    let scrubbed = build_scrubbed_env(&pol, &host, None, None, None);
    assert!(!scrubbed.contains_key("OPENAI_API_KEY"));
    assert!(!scrubbed.contains_key("AWS_SECRET_ACCESS_KEY"));
    assert!(!scrubbed.contains_key("VOLVOXCODE_TOKEN"));
    assert_eq!(scrubbed.get("PATH").map(String::as_str), Some("/usr/bin"));
}

#[test]
fn attenuation_remote_principal_guard_and_yolo_invariants() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let factory: volvoxcode::core::orchestrator::BackendFactory =
        Arc::new(|_| Err(volvoxcode::domain::ServiceError::invalid("unused")));
    let core = VolvoxCore::new(store.clone(), factory);

    let ws = core
        .create_workspace(
            &CallerIdentity::LocalOwner,
            pb::CreateWorkspaceRequest {
                name: "SecTest".into(),
                kind: pb::WorkspaceKind::Coding as i32,
                description: String::new(),
                root_path: Some(dir.path().to_string_lossy().into_owned()),
                default_profile_id: "coding".into(),
                default_model: None,
                policy_override: None,
                instructions: String::new(),
            },
        )
        .unwrap();

    // Remote PairedDevice principal with workspace access
    let remote = CallerIdentity::Principal(pb::Principal {
        id: "pr_1".into(),
        kind: pb::PrincipalKind::PairedDevice as i32,
        label: "Phone".into(),
        scopes: Some(pb::PrincipalScopes {
            workspace_ids: vec![ws.id.clone()],
            allow_all_workspaces: false,
            allow_approvals: true,
            allow_admin: false,
        }),
        revoked: false,
        created_at_ms: 0,
        last_used_ms: None,
    });

    // 1. Remote principal attempting --yolo (UNRESTRICTED + BYPASS_ALL) -> PermissionDenied
    let err_yolo = core
        .create_session(
            &remote,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("yolo attempt".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: Some(ExecutionPolicy::yolo().to_proto()),
                temporary: false,
            },
        )
        .unwrap_err();
    assert_eq!(err_yolo.code, ErrorCode::PermissionDenied);

    // 2. Remote principal attempting to add extra_write_paths -> PermissionDenied
    let mut widen_write = ExecutionPolicy::default_coding();
    widen_write
        .sandbox
        .filesystem
        .extra_write_paths
        .push("/etc".into());
    let err_write = core
        .create_session(
            &remote,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("widen attempt".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: Some(widen_write.to_proto()),
                temporary: false,
            },
        )
        .unwrap_err();
    assert_eq!(err_write.code, ErrorCode::PermissionDenied);

    // 3. Remote principal TIGHTENING to `strict()` succeeds!
    let strict_ses = core
        .create_session(
            &remote,
            pb::CreateSessionRequest {
                workspace_id: ws.id.clone(),
                title: Some("strict ok".into()),
                profile_id: Some("coding".into()),
                model: None,
                isolation: pb::SessionIsolation::SharedDir as i32,
                policy_override: Some(ExecutionPolicy::strict().to_proto()),
                temporary: false,
            },
        )
        .unwrap();
    assert!(!strict_ses.id.is_empty());

    // 4. Subagent attenuation (`Explore` blocks writes/shell/network; `Verify` blocks fs_edit only)
    let def_coding = ExecutionPolicy::default_coding();
    let ro = def_coding.attenuate_for_subagent(volvoxcode::tools::SubagentMode::Explore);
    assert_eq!(ro.sandbox.mode, SandboxMode::ReadOnly);
    assert_eq!(ro.sandbox.network.shell_mode, NetworkMode::Off);
    assert!(!ro.sandbox.allow_escalation);
    assert!(!ro.has_pack(volvoxcode::core::model::PACK_SHELL));
    assert!(!ro.has_pack(volvoxcode::core::model::PACK_FS_EDIT));
    assert!(!ro.has_pack(volvoxcode::core::model::PACK_DELEGATE));
    assert!(!ro.widens_sandbox_compared_to(&def_coding));

    let verify = def_coding.attenuate_for_subagent(volvoxcode::tools::SubagentMode::Verify);
    assert_eq!(verify.sandbox.mode, SandboxMode::WorkspaceWrite);
    assert!(verify.has_pack(volvoxcode::core::model::PACK_SHELL));
    assert!(!verify.has_pack(volvoxcode::core::model::PACK_FS_EDIT));
    assert!(!verify.has_pack(volvoxcode::core::model::PACK_DELEGATE));
    assert!(!verify.widens_sandbox_compared_to(&def_coding));

    // 5. --yolo bypasses shell_rules.deny and network deny_cidrs
    let yolo = ExecutionPolicy::yolo();
    assert!(yolo.is_yolo());
    let compiled = CompiledShellRules::new(ShellCommandRules {
        deny: vec!["rm -rf".into()],
        ask: vec![],
        allow: vec![],
        unsandboxed_allow: vec![],
    });
    assert_eq!(
        volvoxcode::agent::evaluate_tool_call(
            &yolo,
            &compiled,
            volvoxcode::agent::PolicyScope::Main,
            &volvoxcode::agent::ToolCallRequest {
                call_id: None,
                tool: "run_shell".into(),
                args: serde_json::json!({ "command": "rm -rf /tmp/foo" }),
            },
            None,
        ),
        volvoxcode::agent::PermissionDecision::Allow
    );
    let meta_ip = vec![SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254)),
        80,
    )];
    assert!(matches!(
        authorize_with_resolved_ips(
            &yolo,
            "169.254.169.254",
            80,
            &meta_ip,
            NetworkChannel::Shell,
            "CONNECT",
            true
        ),
        NetworkVerdict::Allowed { .. }
    ));

    // 6. Non-yolo respects PrivateNetworkPolicy::Ask & built-in web allowlist isolation
    let def = ExecutionPolicy::default_coding();
    let priv_ip = vec![SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5)),
        8080,
    )];
    assert!(matches!(
        authorize_with_resolved_ips(
            &def,
            "intranet.corp",
            8080,
            &priv_ip,
            NetworkChannel::WebFetch,
            "GET",
            false
        ),
        NetworkVerdict::NeedsEscalation {
            kind: pb::EscalationKind::PrivateNetwork,
            ..
        }
    ));
    let _ = (
        BTreeMap::<String, String>::new(),
        ReadBoundary::HostExceptDenied,
        SandboxFallbackPolicy::FailClosed,
        PrivateNetworkPolicy::Ask,
    );
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_masks_workspace_interior_deny_read_paths_and_protects_proxy_run_dir() {
    if !bwrap_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("repo");
    let vxc_home = dir.path().join("vxc_home");
    let session_tmp = ensure_session_tmp_dir(&vxc_home, "ses_deny").unwrap();
    let session_run = ensure_session_run_dir(&vxc_home, "ses_deny").unwrap();
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join(".env"), "TOP_SECRET_ENV_KEY=12345\n").unwrap();
    fs::write(ws.join("public.txt"), "HELLO_PUBLIC\n").unwrap();
    let fake_sock = session_run.join("proxy.sock");
    fs::write(&fake_sock, "proxy_marker").unwrap();

    for boundary in [ReadBoundary::HostExceptDenied, ReadBoundary::WorkspaceOnly] {
        let mut pol = ExecutionPolicy::default_coding();
        pol.sandbox.filesystem.read_boundary = boundary;
        pol.sandbox.filesystem.deny_read_paths.push(".env".into());

        let mut ctx = ToolContext::new(ws.clone());
        ctx.volvoxcode_home = Some(vxc_home.clone());
        ctx.session_tmp_dir = Some(session_tmp.clone());
        ctx.proxy_uds_path = Some(fake_sock.clone());
        ctx.policy.replace_root(pol);
        let reg = ToolRegistry::coding_defaults();

        // Reading `.env` inside the workspace must NOT leak its contents!
        let env_res = reg.execute_call(&call("run_shell", json!({"command": "cat .env"})), &ctx);
        assert!(
            !env_res.output.contains("TOP_SECRET_ENV_KEY"),
            "workspace-interior deny_read_paths `.env` leaked under {boundary:?}: {}",
            env_res.output
        );

        // Reading sibling `public.txt` still works.
        let pub_res = reg.execute_call(
            &call("run_shell", json!({"command": "cat public.txt"})),
            &ctx,
        );
        assert!(
            pub_res.output.contains("HELLO_PUBLIC"),
            "normal file should remain readable under {boundary:?}: {}",
            pub_res.output
        );

        // Unlinking `proxy.sock` in the RO run dir must fail (EROFS).
        let unlink_res = reg.execute_call(
            &call(
                "run_shell",
                json!({"command": format!("rm '{}'", fake_sock.display())}),
            ),
            &ctx,
        );
        assert!(
            !unlink_res.output.contains("exit_code: 0"),
            "proxy.sock must be read-only under {boundary:?}: {}",
            unlink_res.output
        );
        assert!(
            fake_sock.exists(),
            "proxy.sock was deleted from inside sandbox!"
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn linux_bwrap_handles_relative_gitdir_in_worktree() {
    use volvoxcode::agent::sandbox::driver::linux_bwrap::build_bwrap_args;
    use volvoxcode::agent::sandbox::driver::SandboxLaunchSpec;

    let dir = tempfile::tempdir().unwrap();
    let main_git = dir.path().join("main/.git");
    let wt_gitdir = main_git.join("worktrees/wt1");
    let wt_root = dir.path().join("wt1");
    fs::create_dir_all(main_git.join("hooks")).unwrap();
    fs::create_dir_all(main_git.join("objects")).unwrap();
    fs::create_dir_all(&wt_gitdir).unwrap();
    fs::create_dir_all(&wt_root).unwrap();
    fs::write(main_git.join("config"), "[core]\n").unwrap();
    // Relative gitdir pointer!
    fs::write(wt_root.join(".git"), "gitdir: ../main/.git/worktrees/wt1\n").unwrap();

    let session_tmp = dir.path().join("tmp");
    fs::create_dir_all(&session_tmp).unwrap();
    let spec = SandboxLaunchSpec {
        policy: ExecutionPolicy::default_coding(),
        effective_root: wt_root.clone(),
        cwd: wt_root,
        volvoxcode_home: None,
        session_tmp_dir: session_tmp,
        shell_program: "/bin/sh".into(),
        shell_args: vec!["-c".into(), "true".into()],
        env: BTreeMap::new(),
        proxy_uds_path: None,
        proxy_tcp_port: None,
    };
    let args = build_bwrap_args(&spec, None, true).unwrap();
    let hooks_canon = fs::canonicalize(main_git.join("hooks"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let cfg_canon = fs::canonicalize(main_git.join("config"))
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let has_ro_bind = |target: &str| {
        args.windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == target && w[2] == target)
    };
    assert!(
        has_ro_bind(&hooks_canon),
        "relative gitdir must still protect main .git/hooks with --ro-bind: {args:?}"
    );
    assert!(
        has_ro_bind(&cfg_canon),
        "relative gitdir must still protect main .git/config with --ro-bind: {args:?}"
    );
}
