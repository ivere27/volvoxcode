# Sandboxing & Execution Policy

`volvoxcode` enforces workspace directory, process, network, and environment isolation from a single source of truth: the orthogonal **5-axis `ExecutionPolicy`** (`proto/volvox/v1/agent.proto`). The same policy drives both in-process tools (`WorkspaceJail`, `NetworkRuleEvaluator`) and OS-level process confinement (`bwrap` + `seccomp`, `Landlock`, macOS `sandbox-exec`, and Windows sandboxing).

```mermaid
flowchart TD
    Preset["CLI Flags / TUI / Profile\n(default | read-only | strict | ci-headless | --yolo)"] --> Auth["VolvoxCore Auth Guard\n(policy widening & --yolo => LOCAL_OWNER only)"]
    Auth --> Resolve["ExecutionPolicy Resolver\nProfile -> Workspace -> Session -> Runtime Grants"]
    Resolve --> Atten["Monotonic Attenuation\n(Subagent <= Parent)"]

    Atten --> Jail["WorkspaceJail (File / Search / AST Tools)\nopenat2 / O_NOFOLLOW + renameat + Hardlink & VCS Guard"]
    Atten --> Driver["OS SandboxDriver (run_shell / start_process / sandboxed MCP)\nLinux bwrap+seccomp (Landlock Tier-2) | macOS Seatbelt | Windows (planned; WSL2 recommended)"]
    Atten --> Net["NetworkRuleEvaluator (Domain + CIDR + DNS IP-Pinning)\nShared by Host Proxy AND web_fetch / browser_fetch"]
    Atten --> Env["EnvironmentScrubber\nSafe Allowlist + Per-Session TMPDIR/Cache Redirection"]
```

---

## 1. Execution Policy Presets

| Preset / CLI | `SandboxMode` | `ReadBoundary` | `shell_mode` | `web_fetch_mode` | `private_network` | `builtin_web_allowlist` | `EnvIsolation` | `ApprovalMode` | `allow_escalation` |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :---: |
| **`default`** *(coding)* | `WORKSPACE_WRITE` | `HOST_EXCEPT_DENIED` | `ALLOW_PUBLIC` | `ALLOW_PUBLIC` | `ASK` | `SEARCH_AND_DEV_DOCS` | `SCRUBBED` | `ASK` | `true` |
| **`auto`** (`/sandbox auto`) | `WORKSPACE_WRITE` | `HOST_EXCEPT_DENIED` | `ALLOW_PUBLIC` | `ALLOW_PUBLIC` | `ASK` | `SEARCH_AND_DEV_DOCS` | `SCRUBBED` | `ASK` *(explicit packs/tools)* | `true` |
| **`read-only`** | `READ_ONLY` | `HOST_EXCEPT_DENIED` | `ALLOW_PUBLIC` | `ALLOW_PUBLIC` | `ASK` | `SEARCH_AND_DEV_DOCS` | `SCRUBBED` | `ASK` | `true` |
| **`strict`** | `WORKSPACE_WRITE` | `WORKSPACE_ONLY` | `OFF` | `OFF` | `DENY` | `DISABLED` | `SCRUBBED` | `ASK` | `false` |
| **`ci-headless`** | `WORKSPACE_WRITE` | `HOST_EXCEPT_DENIED` | `ALLOW_PUBLIC` | `ALLOW_PUBLIC` | `DENY` | `SEARCH_AND_DEV_DOCS` | `SCRUBBED` | `NEVER_ASK` | `false` |
| **`--yolo`** | `UNRESTRICTED` | *(bypassed)* | `UNRESTRICTED` | `UNRESTRICTED` | `ALLOW` | *(bypassed)* | `INHERIT_ALL` | `BYPASS_ALL` | `true` |

### `--yolo` vs `--approval never-ask`
- **`--yolo` (`--dangerously-bypass-all`)**: Maps to `SandboxMode::Unrestricted` + `NetworkMode::Unrestricted` + `EnvIsolationMode::InheritAll` + `ApprovalMode::BypassAll`. It bypasses the OS sandbox, `shell_rules.deny`, `deny_read`/`deny_write`, `deny_domains`/`deny_cidrs`, VCS protection, private-network checks, and all approval prompts. Restricted strictly to **`LOCAL_OWNER`** with a red startup warning banner.
- **`--approval never-ask`** (or `ci-headless` preset): For headless CI runs where the OS sandbox and policy boundaries stay strictly enforced, auto-approved in-boundary actions run without prompts, and anything requiring escalation is immediately denied.

---

## 2. Filesystem Isolation (`WorkspaceJail` & Built-In Protections)

All in-process file, search, and AST tools (`read_file`, `edit_file`, `write_file`, `find_files`, `grep_search`, `code_outline`, `find_symbol`, `find_references`) go through `WorkspaceJail` ([fs_jail.rs](../src/agent/sandbox/fs_jail.rs)):

- **Default Read Boundary (`HOST_EXCEPT_DENIED`)**: System headers, compilers, and toolchains are readable out-of-the-box, while sensitive host credentials are always denied and masked (both logical paths and canonical symlink targets):
  - `<VOLVOXCODE_HOME>` (carving out only the active session's worktree and `session_tmp_dir`)
  - `~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.netrc`, `~/.git-credentials`, `~/.docker/config.json`, `~/.npmrc`, `~/.pypirc`, `~/.config/gh`
- **Strict Read Boundary (`WORKSPACE_ONLY`)**: Enabled via `--strict` or `--read-boundary workspace-only`. Hides `$HOME` and unrelated repos; exposes only the active workspace/worktree, minimal OS runtime dirs, read-only toolchains, `extra_read_paths`, and session temp.
- **VCS & Agent Metadata Write Protection**: Even in `WORKSPACE_WRITE`, writes to `.git/hooks`, `.git/config`, `.volvox`, `.agents`, `.claude`, and `.codex` are blocked (unless `allow_vcs_metadata_write = true` or `--yolo`). In `GIT_WORKTREE` sessions, the `<worktree_path>/.git` pointer file itself is write-protected so an agent cannot redirect `gitdir:` to an attacker-controlled repository.
- **TOCTOU & Hardlink Hardening**:
  - Uses Linux `openat2(RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` (probed at runtime with `OnceLock<bool>`, falling back transparently to component-wise `openat(..., O_NOFOLLOW | O_CLOEXEC)`).
  - Atomic writes pin the parent directory fd (`O_DIRECTORY | O_NOFOLLOW`), refuse symlink targets and hardlinked files (`st_nlink > 1`), write + `fsync` to a unique temp file, verify expected content, and commit with `renameat` + directory `fsync`.
  - Directory walks (`find_files`, `grep_search`, AST) enforce `WalkBuilder::follow_links(false)` and filter every entry through `WorkspaceJail::allows_walk_entry` so `deny_read_paths` never leak through search.

---

## 3. OS Process Confinement Drivers

### Linux (Tier 1: `bwrap` + `vxc __sandbox-exec`, Tier 2: `Landlock` + `seccomp`)
- **Tier 1 (`LinuxBwrapSeccomp`)**: Runs commands inside system `bwrap` (`--unshare-user --unshare-pid --unshare-ipc --unshare-uts --die-with-parent --new-session`, plus `--unshare-net` when `shell_mode` is `OFF`, `ALLOWLIST`, or `ALLOW_PUBLIC`).
  - Inside `bwrap`, the hidden `vxc __sandbox-exec` helper applies `PR_SET_NO_NEW_PRIVS` and a compact `seccomp-bpf` filter blocking `ptrace`, `process_vm_readv/writev`, `mount`, `umount2`, `bpf`, `kexec_load`, `init_module`, `finit_module`, `AF_VSOCK`, and (when `shell_mode == OFF`) `AF_INET`/`AF_INET6`.
  - When `shell_mode` is `ALLOWLIST` or `ALLOW_PUBLIC`, `vxc __sandbox-exec` runs a two-process supervisor/child loopback TCP↔UDS relay (zero `socat` dependency) bridging the `--unshare-net` sandbox to the host `SandboxNetworkProxy`, with `PR_SET_PDEATHSIG(SIGKILL)` ensuring zero orphaned descendants.
  - On WSL2, `/run/WSL` and `/mnt/wslg/distro` are masked and `AF_VSOCK` is blocked.
  - If Ubuntu 24.04+ AppArmor restricts unprivileged user namespaces (`kernel.apparmor_restrict_unprivileged_userns=1`), `vxc sandbox probe` reports the exact remediation hint.
- **Tier 2 (`LinuxLandlockSeccomp`)**: Optional degraded fallback activated only when `bwrap` is unavailable, `fallback == ALLOW_DEGRADED_BACKEND`, and `read_boundary == HOST_EXCEPT_DENIED`. Restricts filesystem writes via Landlock (Linux 5.13+) and blocks network sockets via `seccomp`.

### macOS (`MacosSeatbelt`)
- Generates a dynamic SBPL profile starting from `(version 1) (deny default)` with `/private` path canonicalization, masking sensitive host credentials, carving out the active worktree/session temp, write-protecting VCS/agent metadata, and restricting outbound network to `(deny network*)` or the host proxy loopback port.

### Windows (`WindowsAppcontainer` / `WindowsRestrictedToken` — *Planned / Not Yet Implemented*)
> [!NOTE]
> Native Windows OS process sandboxing (AppContainer / Restricted Token process wrapping) is **not yet implemented** in the current build (`WindowsTier::Unavailable` / `SandboxDriverKind::None`). Under the default `FAIL_CLOSED` fallback policy, `volvoxcode` refuses to run unsandboxed shell commands on native Windows; run inside **WSL2** (for full Linux `bwrap`+`seccomp` isolation) or explicitly opt into `ALLOW_UNSANDBOXED_WITH_WARNING` (or `--yolo`).

Planned two-tier design (capability & fallback evaluation is already wired in [windows.rs](../src/agent/sandbox/driver/windows.rs)):
- **Tier 1 (Windows 11 24H2+)**: AppContainer isolation (`supports_network_isolation = true`).
- **Tier 2 (Windows 10 / Windows 11 < 24H2)**: Restricted Token + Low Integrity (`S-1-16-4096`) + `WindowsJob`. Because Tier 2 does not block outbound sockets at the kernel level, it honestly reports `degraded = true, supports_network_isolation = false` and refuses execution under `FAIL_CLOSED` when `shell_mode` requires network isolation unless the user explicitly opts into `ALLOW_DEGRADED_BACKEND` / `PROMPT_UNSANDBOXED` or runs inside WSL2.

### Fallback Policy (`SandboxFallbackPolicy`)
Default is **`FAIL_CLOSED`**: if OS process sandboxing is required (`READ_ONLY` or `WORKSPACE_WRITE`) and unavailable on the host, `volvoxcode` refuses to run shell commands unsandboxed and returns an actionable diagnostic and remediation hint.

---

## 4. Unified Network Policy & Host Proxy

`NetworkRuleEvaluator` ([net_policy.rs](../src/agent/sandbox/net_policy.rs)) is shared by both the host HTTP CONNECT / plain HTTP / SOCKS5 proxy ([proxy.rs](../src/agent/sandbox/proxy.rs)) for sandboxed shells and `web_fetch` ([web.rs](../src/web.rs)):

- **Precedence** (unless `--yolo`):
  1. **Cloud metadata hard-deny** (`169.254.169.254/32`, `169.254.170.2/32`, `fd00:ec2::254/128`, `100.100.100.200/32`, `metadata.google.internal`, `metadata.goog`, `instance-data`)
  2. **`deny_domains` & `deny_cidrs`** (checked on hostname and every DNS-resolved IP)
  3. **`private_network` policy** (`ASK` by default, `DENY`, or `ALLOW`; explicit `allow_cidrs` and `allowed_loopback_ports` bypass prompts; public→private HTTP redirects are blocked unless `ALLOW`)
  4. **Channel mode (`shell_mode` / `web_fetch_mode`)**: `OFF`, `ALLOWLIST`, `ALLOW_PUBLIC` (default for both `shell_mode` and `web_fetch_mode`), `UNRESTRICTED`
- **Built-In Preapproved Web Domains (`SEARCH_AND_DEV_DOCS`)**: Auto-allows read-only `GET`/`HEAD` requests in `web_fetch`/`browser_fetch` to search engines (`google.com`, `duckduckgo.com`, `search.brave.com`, `bing.com`) and a broad developer set of code hosts/APIs (`github.com`, `api.github.com`, `raw.githubusercontent.com`, `gitlab.com`, `bitbucket.org`, `codeberg.org`), language/package docs & registries (`docs.rs`, `crates.io`, `developer.mozilla.org`, `npmjs.com`, `registry.npmjs.org`, `docs.python.org`, `pypi.org`, `pkg.go.dev`, `cppreference.com`, `learn.microsoft.com`, etc.), database/infra/cloud docs (`postgresql.org`, `kubernetes.io`, `docs.docker.com`, `docs.aws.amazon.com`, `cloud.google.com`, `developers.cloudflare.com`), AI API docs (`docs.anthropic.com`, `docs.claude.com`, `ai.google.dev`), and standards/advisories (`w3.org`, `rfc-editor.org`, `protobuf.dev`, `grpc.io`, `osv.dev`, `*.wikipedia.org`). Excludes dashboard/mail consoles, is never inherited by `run_shell`/`start_process` or `browser_control`, never auto-allows `POST`/`PUT`/`DELETE`, is always overridden by `deny_domains`, and is disabled under `--strict`.
- **DNS Rebinding Protection (IP Pinning)**: Both `web_fetch` and `SandboxNetworkProxy` resolve DNS once, validate every returned IP, and connect upstream strictly via `TcpStream::connect(pinned_addr)`.
- **Lazy Host Proxy (`LiveNetworkProxy`)**: Runs that start with `shell_mode = OFF` or `--yolo` do not spawn a proxy upfront; if a mid-turn live policy update switches `shell_mode` to `ALLOWLIST` or `ALLOW_PUBLIC`, `LiveNetworkProxy` starts the host UDS/TCP proxy lazily on the next `run_shell`, `start_process`, or write-enabled subagent call.

---

## 5. Environment Scrubbing & Cache Redirection

`EnvironmentScrubber` ([env.rs](../src/agent/sandbox/env.rs)) isolates child process environments:

- **`SCRUBBED` (default)**: Passes only a safe baseline (`PATH`, `LANG`, `LC_*`, `TERM`, `TZ`, `USER`, toolchain roots) plus `env.pass_env` (minus `env.deny_env`). Secrets like `OPENAI_API_KEY`, `AWS_SECRET_ACCESS_KEY`, and `VOLVOXCODE_TOKEN` never enter child processes.
- **`INHERIT_MINUS_SECRETS`**: Inherits host environment minus secret prefix/suffix patterns (`*_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, `AWS_*`, `VOLVOXCODE_*`, etc.).
- **Writable Session Caches**: Redirects `TMPDIR`, `TEMP`, `TMP`, `XDG_CACHE_HOME`, `GOCACHE`, `PIP_CACHE_DIR`, and `npm_config_cache` to `<VOLVOXCODE_HOME>/tmp/<session_id>/` so compilers and package managers work inside read-only host mounts.

---

## 6. Managed Git Worktrees & GC

`GIT_WORKTREE` sessions check out into:

```text
<VOLVOXCODE_HOME>/worktrees/<workspace_id>/<wt_id>
```

(overridable via `VOLVOXCODE_WORKTREE_ROOT`). Keeping worktrees outside the main repo leaves `.gitignore` untouched and prevents `SHARED_DIR` sessions from seeing sibling worktrees. All host `git` invocations pass `-c core.hooksPath=/dev/null -c core.fsmonitor=false -c core.pager=cat -c protocol.ext.allow=never`. Orphaned, broken, and excess clean archived worktrees (`DEFAULT_WORKTREE_KEEP_COUNT = 15`) are pruned automatically on daemon startup and via `vxc cache prune` (`CacheStats.pruned_worktrees`).

---

## 7. CLI, TUI, MCP & Remote Principal Guards

### CLI Flags & Diagnostics

```sh
# Probe host OS sandbox driver, capabilities, and remediation hints
vxc sandbox probe

# Run a command directly inside volvoxcode's OS sandbox
vxc sandbox run -- sh -c 'touch /tmp/ok && touch ../should_fail'
vxc sandbox run --sandbox read-only --read-boundary workspace-only --net off -- ls -la

# Policy & preset flags for agent runs
vxc --agent --sandbox workspace-write --read-boundary host-except-denied "run tests"
vxc --strict "audit untrusted repository"
vxc --agent --approval never-ask "run CI checks"
vxc --agent --net allowlist --allow-domain crates.io --allow-domain static.crates.io "cargo test"
vxc --agent --private-net ask --add-write-dir /path/to/output "generate report"
vxc --yolo "unrestricted local run (LOCAL_OWNER only)"
```

### TUI `/sandbox` & Live Runtime Policy Updates
Inside the interactive TUI:
- `/sandbox` — opens an interactive TUI picker showing the active OS driver, policy summary, presets, and unified network modes.
- `/sandbox status` — shows active OS driver capabilities, current policy summary, `shell`/`web_fetch`/`private` network modes, extra write dirs, and allowed domains.
- `/sandbox help` — prints concise help for presets and network modes.
- `/sandbox default | auto | read-only | strict` — switches presets while preserving saved shell rules (`auto` = `auto-in-sandbox`).
- `/sandbox net off | allowlist | public` — sets a unified network level for both shell and `web_fetch` (while power users can still customize `shell_mode` and `web_fetch_mode` independently in settings JSON):
  - `off`: `shell_mode = OFF`, `web_fetch_mode = ALLOWLIST` (preserves `web_fetch_mode = OFF` when already under `strict`).
  - `allowlist`: `shell_mode = ALLOWLIST`, `web_fetch_mode = ALLOWLIST`.
  - `public`: `shell_mode = ALLOW_PUBLIC`, `web_fetch_mode = ALLOW_PUBLIC` (private/LAN/metadata IPs remain blocked).
- **Live Mid-Turn Updates**: Changing `/mode yolo`, `/mode agent`, `/sandbox ...`, or `/permissions ...` (including `allow`/`deny`/`rm-allow`/`rm-deny` shell rules) or clicking `[A]` (`AllowSession`/`AllowWorkspace`) during an active session flows through `VolvoxCore`'s single policy gateway, which updates SQLite, atomically replaces the running turn's `LivePolicy` root (immediately visible to the main agent AND all running subagent scoped views), broadcasts `SessionUpdated`, and immediately re-evaluates any pending `InteractionGate` approval prompts (auto-approving newly allowed prompts and auto-denying newly blocked ones)—including lazily starting `SandboxNetworkProxy` if `shell_mode` transitions to `ALLOWLIST`/`ALLOW_PUBLIC`. Switching to `/mode chat` (or toggling to Chat via `Shift+Tab`) applies from the **next** turn without altering an active agent run.
- **Daemon Rejection & Rollback**: If the daemon rejects a policy update (for example, a remote non-`LOCAL_OWNER` principal requesting `--yolo` or sandbox widening), the TUI displays a warning instead of silently ignoring the error and rolls back local mode/policy state (and persisted preferences when applicable) using a monotonic sequence guard so out-of-order responses never clobber newer changes.

### Opt-In Sandboxed MCP Servers
Local stdio MCP servers configured on a workspace default to host-trusted (`sandboxed = false`). Setting `McpServerConfig.sandboxed = true` wraps the MCP server child process through the OS sandbox driver and `EnvironmentScrubber` ([mcp_client.rs](../src/mcp_client.rs)).

### Authorization & Attenuation Invariants
- **Remote Principals**: Remote paired devices, API clients, and channel adapters may only **tighten** an inherited `ExecutionPolicy`. Any widening change (expanding `SandboxMode`, `ReadBoundary`, `extra_read/write_paths`, removing `deny_*`, enabling `allow_vcs_metadata_write`, widening network/env/fallback, or requesting `--yolo` / `UNRESTRICTED` / `BYPASS_ALL` / `confirm_unsandboxed`) requires `CallerIdentity::LocalOwner` and otherwise fails with `PERMISSION_DENIED`.
- **Subagents (`spawn_agent`)**: Always share the parent run's `LivePolicy` via an O(1) scoped view (`PolicyScope::Subagent(mode)`) that dynamically applies monotonic attenuation (`child <= parent`) on every evaluation and sandbox check, with `delegate`, `interact`, and `schedule` removed (depth = 1 fixed; user prompts and triggers remain exclusive to the main agent):
  - `explore` & `review`: force `SandboxMode::ReadOnly`, remove `fs_edit` and `shell`, exclude `browser_control` and `save_note`, clear `extra_write_paths`, disable VCS metadata writes and escalation, set `shell_mode = OFF` (no host network proxy), and downgrade `BypassAll` to `Ask`.
  - `verify`: removes `fs_edit`, excludes `browser_control` and `save_note`, keeps the parent's sandbox mode, `shell` pack, and host network proxy so test/build suites can write build artifacts without editing source files (and flags any shell-mutated workspace files).
  - `edit`: inherits the parent's remaining packs, sandbox, and host network proxy (minus `delegate`/`interact`/`schedule`), and when `scope` prefixes are specified, `WorkspaceJail` hard-denies any file writes outside those prefixes.

---

## 8. Code Map & Verification

| Component | Path |
| :--- | :--- |
| Policy types, presets, attenuation & widening checks | [src/agent/sandbox/policy.rs](../src/agent/sandbox/policy.rs) |
| In-process `WorkspaceJail` (`openat2`, `renameat`, hardlink/VCS guard) | [src/agent/sandbox/fs_jail.rs](../src/agent/sandbox/fs_jail.rs) |
| Unified domain + CIDR + DNS IP-pinning evaluator | [src/agent/sandbox/net_policy.rs](../src/agent/sandbox/net_policy.rs) |
| Host HTTP CONNECT / HTTP / SOCKS5 proxy | [src/agent/sandbox/proxy.rs](../src/agent/sandbox/proxy.rs) |
| Environment scrubber & session temp/cache redirection | [src/agent/sandbox/env.rs](../src/agent/sandbox/env.rs) |
| Shell parser & `deny > ask > allow` / `unsandboxed_allow` evaluator | [src/agent/sandbox/shell_parse.rs](../src/agent/sandbox/shell_parse.rs), [src/agent/sandbox/shell_policy.rs](../src/agent/sandbox/shell_policy.rs) |
| OS sandbox drivers (Linux `bwrap`/`seccomp`/`Landlock`, macOS Seatbelt, Windows) | [src/agent/sandbox/driver/](../src/agent/sandbox/driver/) |
| End-to-end security & escape test suite | [tests/sandbox_security.rs](../tests/sandbox_security.rs) |

Run the security test suite:

```sh
cargo test --lib agent::sandbox
cargo test --test sandbox_security -- --nocapture
```
