//! Local-service commands. Configuration stays local; Google credentials stay in Chrome.
use crate::{domain::*, store::Store};
use fs2::FileExt;
use serde_json::{json, Value};
use std::{
    fs,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub fn app_dir() -> PathBuf {
    crate::browser_host::volvoxcode_home()
}
pub fn root() -> PathBuf {
    crate::rpc::local::workspace_root(&crate::rpc::workspace_client::selected_connection())
}
pub(crate) fn config_root() -> PathBuf {
    app_dir().join("workspace")
}
pub(crate) fn token(root: &Path) -> Result<String> {
    token_with_regenerate(root, false)
}
pub(crate) fn regenerate_token(root: &Path) -> Result<String> {
    token_with_regenerate(root, true)
}
fn token_with_regenerate(root: &Path, regenerate: bool) -> Result<String> {
    fs::create_dir_all(root).map_err(ServiceError::storage)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .map_err(ServiceError::storage)?;
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join("token.lock"))
        .map_err(ServiceError::storage)?;
    lock.lock_exclusive().map_err(ServiceError::storage)?;
    let path = root.join("token");
    if regenerate || !path.exists() {
        let secret = format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        crate::rpc::private_write(&path, secret.as_bytes())?;
    }
    let secret = fs::read_to_string(path).map_err(ServiceError::storage)?;
    if secret.len() != 64 {
        return Err(ServiceError::invalid("local token file is invalid"));
    }
    Ok(secret)
}

pub(crate) fn poll_until<T>(
    interval: Duration,
    cancel: Option<&crate::agent::CancelToken>,
    mut step: impl FnMut() -> Result<std::ops::ControlFlow<T, ()>>,
) -> Result<T> {
    loop {
        if let std::ops::ControlFlow::Break(value) = step()? {
            return Ok(value);
        }
        match cancel {
            Some(token) => {
                token.sleep_or_cancelled(interval);
            }
            None => std::thread::sleep(interval),
        }
    }
}

pub use crate::rpc::workspace_client::Client;
impl Client {
    pub fn clear_web_history(&self, account: &str) -> Result<Value> {
        self.runtime.block_on(self.clear_web_history_async(account))
    }
    pub fn web_history_cleanup(&self, account: &str) -> Result<Value> {
        self.runtime
            .block_on(self.web_history_cleanup_async(account))
    }
    pub fn submit(&self, request: &TurnRequest) -> Result<String> {
        self.create_turn(request)
    }
    pub fn wait(&self, id: &str, cancel: &crate::agent::CancelToken) -> Result<TurnResult> {
        let mut cancellation_sent = false;
        poll_until(Duration::from_millis(100), Some(cancel), || {
            if cancel.is_cancelled() && !cancellation_sent {
                self.cancel_turn(id)?;
                cancellation_sent = true;
            }
            let run = self.get_turn(id)?;
            if let Some(error) = run.error {
                return Err(error);
            }
            if let Some(result) = run.result {
                return Ok(std::ops::ControlFlow::Break(result));
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
    }
}

fn is_env_truthy(var: &str) -> bool {
    std::env::var(var)
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

fn non_empty_env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(unix)]
fn os_hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    let res = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if res == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len])
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    }
}

#[cfg(not(unix))]
fn os_hostname() -> Option<String> {
    None
}

pub(crate) fn local_hostname() -> Option<String> {
    non_empty_env("HOSTNAME")
        .or_else(|| non_empty_env("COMPUTERNAME"))
        .or_else(os_hostname)
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
}

pub(crate) fn client_identity() -> String {
    if is_env_truthy("VOLVOXCODE_ANONYMOUS_CLIENT")
        || is_env_truthy("DO_NOT_TRACK")
        || !is_env_truthy("VOLVOXCODE_SEND_HOST_IDENTITY")
    {
        return format!("volvoxcode ({})", std::env::consts::OS);
    }
    let user = non_empty_env("USER")
        .or_else(|| non_empty_env("USERNAME"))
        .unwrap_or_else(|| "user".into());
    let host = local_hostname().unwrap_or_else(|| "host".into());
    let os = std::env::consts::OS;
    let raw = format!("{user}@{host} ({os})");
    raw.chars()
        .map(|c| {
            if c.is_ascii() && !c.is_ascii_control() {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn wants_help(args: &[String]) -> bool {
    args.first()
        .is_some_and(|a| matches!(a.as_str(), "--help" | "-h" | "help"))
        || args
            .iter()
            .take_while(|a| a.as_str() != "--")
            .any(|a| matches!(a.as_str(), "--help" | "-h"))
}

fn wants_flag_help(args: &[String]) -> bool {
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| matches!(a.as_str(), "--help" | "-h"))
}

const EXEC_HELP: &str = r#"vxc exec [OPTIONS] PROMPT

Run a single task non-interactively and print the answer (equivalent to `vxc -p`).

Options:
  --chat (default)    --agent   --yolo     direct chat | Y/N tool approval | auto-execute all tools
  --temp                                   ephemeral session (no server history, stats-only CoT)
  -m, --model ID      --thinking LEVEL     model override and reasoning effort
  -C, --cd DIR        --json               working directory and NDJSON event stream
  -c, --continue      --resume [ID]        continue or resume a saved session
  --file PATH         -i, --image PATH     native attachment (repeatable)
  --provider ID       --account ID         select provider or account
  --no-shell          --workers N          disable shell tools; set parallel worker pool size
  --pace LEVEL        --timeout SECS       web pacing (fast|low|high|os) and timeout"#;

const IMAGE_HELP: &str = r#"vxc image [OPTIONS] PROMPT

Generate or edit an image via the selected provider/account and print the JSON result.

Options:
  --provider ID       --account ID         select provider or account
  -m, --model ID      --thinking LEVEL     model override and reasoning effort
  -C, --cd DIR        --temp               working directory and ephemeral mode
  --file PATH         -i, --image PATH     reference attachment (repeatable)
  --session ID        --keep-session       reuse or keep provider tab session
  --timeout SECS                           request timeout in seconds"#;

const STATUS_HELP: &str =
    "vxc status\n\nPrint daemon, connection, workspace, provider, and account status as JSON.";

const DOCTOR_HELP: &str = r#"vxc doctor [--live] [--provider ID] [--account ID]

Inspect daemon and provider health as JSON.
  --live, --refresh   actively verify sign-in and refresh the target account's model catalog"#;

const MODEL_HELP: &str = r#"vxc model [--refresh] [--provider ID] [--account ID]   (also: vxc models)

Show the cached model catalog for the active or specified account as JSON.
  --refresh, --live   probe the provider live and refresh cached model choices"#;

const USAGE_HELP: &str = r#"vxc usage [--provider ID] [--account ID]

Show token usage, balances, or web account quota limits as JSON."#;

const ARTIFACT_HELP: &str = r#"vxc artifact get <ACCOUNT> <ID> <DEST>   (also: vxc artifacts)

Download a stored content-addressed artifact to DEST."#;

const MCP_HELP: &str =
    "vxc mcp\n\nServe configured providers and local knowledge tools over stdio MCP.";

const CONNECT_HELP: &str = r#"vxc connect https://HOST:PORT --token STRING [OPTIONS]
vxc connect status | local
vxc connect [--resume ID | TUI options]
vxc --connect URL --token STRING [TUI/CLI options]

Connect this CLI/TUI to a remote `vxc server` with pinned TLS verification.
  First connection: compare the SHA256 and emoji fingerprint with the server, then confirm.
  --tls-pin SHA256    preverified certificate for noninteractive setup
  --ca-file PATH      use an existing trusted CA
  --server-name NAME  override the expected TLS hostname

For generating external AI tool configs (OpenCode, Codex, Claude, Antigravity, MCP), use `vxc integrate`."#;

const INTEGRATE_HELP: &str = r#"vxc integrate <TARGET> [OPTIONS]

Generate or install client configuration so external AI tools connect to your `vxc server` or MCP.

Targets:
  opencode [--schema=1|2] [--install FILE]   OpenCode provider configuration (JSON)
  codex                                      Codex CLI provider configuration (TOML)
  claude [--install FILE]                    Claude Code gateway environment (JSON)
  antigravity [--install FILE]               Antigravity provider configuration (JSON)
  mcp [--install FILE]                       Stdio MCP server entry (JSON)"#;

pub fn run(args: &[String]) -> Result<()> {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    if args.first().map(String::as_str) == Some(crate::browser_surface::VIEWER_SUBCOMMAND) {
        #[cfg(target_os = "linux")]
        return crate::browser_bridge::run_viewer_cli(&args[1..]).map_err(ServiceError::invalid);
        #[cfg(target_os = "windows")]
        return crate::browser_hub_win::run_viewer_cli(&args[1..]).map_err(ServiceError::invalid);
        #[cfg(target_os = "macos")]
        return crate::browser_hub_macos::run_viewer_cli(&args[1..]).map_err(ServiceError::invalid);
    }
    crate::update::cleanup_old_executables();
    if let Some((connection, args)) = crate::rpc::connection::inline(args)? {
        return crate::rpc::workspace_client::with_connection(connection, || run(&args));
    }
    let command = args.first().map(String::as_str).unwrap_or("");
    match command {
        "--version" | "-V" => {
            println!("{}", crate::build_info::cli_version());
            Ok(())
        }
        "update" => crate::update::run(&args[1..]),
        "help" | "--help" | "-h" => {
            println!("{}\n", crate::build_info::help_banner());
            println!(
                r#"vxc [OPTIONS] [PROMPT]                     interactive terminal coding agent (TUI)
  exec [OPTIONS] PROMPT                    run a task non-interactively and print the answer
  image [OPTIONS] PROMPT                   generate or edit an image

Modes & options:
  --chat (default)    --agent   --yolo     direct chat | Y/N tool approval | auto-execute all tools
  --temp                                   ephemeral session (no server history, stats-only CoT)
  -m, --model ID      -C, --cd DIR         model override and working directory
  -p, --print         --json               print final answer or NDJSON session events
  -c, --continue      --resume [ID]        continue or resume a saved session
  --file PATH         -i, --image PATH     native attachment (repeatable)
  --thinking LEVEL    --pace LEVEL         reasoning effort and web pacing (fast|low|high|os)
  --no-shell          --workers N          disable shell tools; set parallel worker pool size
  --provider ID       --account ID         select provider or account
  --connect https://HOST:PORT --token STR  connect to a remote Volvox daemon ([--tls-pin SHA256])

Interactive TUI:
  Type @path, @path:10-20, @[path with spaces], @git:diff+, or @https://... to attach files, ranges, diffs, or URLs.
  Commands: /help /mode /temp /workspace /provider /account /model /thoughts /usage /permissions
            /browser /status /resume /new /clear /copy /theme /cache /pace /prompts /exit
  Keys: Enter send/steer · Esc cancel · Tab complete/cycle · Shift+Tab switch mode · Alt+Enter newline

Remote control, workspaces & channels:
  daemon [OPTIONS]                         persistent local IPC daemon (see `daemon --help`)
  server [IP:PORT] [OPTIONS]               TLS gRPC control plane + HTTPS /v1 gateway (see `server --help`)
  connect [URL --token STR | status | local]  connect CLI/TUI to a remote `vxc server`
  integrate opencode|codex|claude|antigravity|mcp  generate external AI tool client configs
  pair [--label NAME] [--workspace ID]...  issue a scoped bearer token for a remote device
  token list | revoke ID                   manage issued remote principals
  workspace list|create|show|remove ...    manage coding, notebook, and personal workspaces
  channel telegram | slack                 run an external bot adapter bridged to this daemon
  trigger list | fire ID                   inspect or manually fire cron/webhook triggers

Providers, accounts, sessions, browser & diagnostics:
  provider list|show|add|edit|test|remove  configure API (OpenAI/Anthropic/Gemini/custom) & web providers
  account list|status|add|rename|remove|use|login|view|hide|refresh|attach|detach|pause
  browser [OPTIONS] [COMMAND]              control external web pages (open, snapshot, click, screenshot, ...)
  session list|show|follow|steer|cancel|remove|log  manage VolvoxCore conversation sessions
  run list|show|log|cancel|tabs|tab|close|media     inspect low-level provider runs and web tabs
  model [--refresh]                        show or refresh cached model catalog
  thought list|show|search|stats|config|prune       browse, analyze, and prune Chain-of-Thought records
  usage [--provider ID] [--account ID]     check token usage, balances, and quota limits
  knowledge list|add|sync|query ...        local FTS5 knowledge indexing & search
  artifact get ACCOUNT ID DEST             download a stored content-addressed artifact
  cache [stats|prune [DAYS] [--dry-run]]   inspect or prune local cache (default: 7 days)
  mcp                                      run stdio MCP server
  status                                   show daemon, connection, workspace, and account status
  doctor [--live]                          daemon & provider health diagnostics
  update [--check|--nightly|--force]       check or install stable/nightly releases

Run `vxc <command> --help` for subcommand details. Singular and plural resource names are both accepted.
Home: VOLVOXCODE_HOME (default ~/.volvoxcode: state.sqlite3, tui.json, spaces/, profiles/, prompts/, providers/, AGENTS.md)"#
            );
            Ok(())
        }
        "daemon" => crate::rpc::daemon::run(&args[1..]),
        "server" => crate::rpc::server_cmd::run(&args[1..]),
        "sandbox" => sandbox_command(&args[1..]),
        "channel" | "channels" => channel_command(&args[1..]),
        "pair" => pair_command(&args[1..]),
        "token" | "tokens" => token_command(&args[1..]),
        "workspace" | "workspaces" => workspaces_command(&args[1..]),
        "trigger" | "triggers" => triggers_command(&args[1..]),
        "browser" => crate::browser_control::terminal::run(&args[1..]),
        "mcp" => {
            if wants_help(&args[1..]) {
                println!("{MCP_HELP}");
                return Ok(());
            }
            let client = Client::connect()?;
            let result = client
                .runtime
                .block_on(crate::mcp_sdk::serve(client.rpc.clone()));
            client.close()?;
            result
        }
        "connect" => {
            if wants_help(&args[1..]) {
                println!("{CONNECT_HELP}");
                return Ok(());
            }
            if !crate::rpc::connection::handles(&args[1..]) {
                return Err(ServiceError::invalid(
                    "usage: vxc connect https://HOST:PORT --token STR | status | local | [TUI options] (for external tool configs, use `vxc integrate`)",
                ));
            }
            if let Some((connection, passthrough)) = crate::rpc::connection::command(&args[1..])? {
                crate::rpc::workspace_client::with_connection(connection, || run(&passthrough))
            } else {
                Ok(())
            }
        }
        "integrate" => integrate_command(&args[1..]),
        "provider" | "providers" => provider_command(&args[1..]),
        "account" | "accounts" => account_command(&args[1..]),
        "knowledge" => knowledge_command(&args[1..]),
        "thought" | "thoughts" => thoughts_command(&args[1..]),
        "cache" => {
            if wants_help(&args[1..]) {
                println!("{}", crate::store::cache::USAGE);
                return Ok(());
            }
            let options = crate::store::cache::Options::parse(
                &args[1..].iter().map(String::as_str).collect::<Vec<_>>(),
            )?;
            let client = Client::connect()?;
            let report = client.cache(options);
            client.close()?;
            let report = report?;
            print_json(&json!(report));
            if report.stores.iter().any(|store| !store.error.is_empty()) {
                return Err(ServiceError::storage(
                    "cache maintenance was incomplete; see each store's error",
                ));
            }
            Ok(())
        }
        "usage" => {
            if wants_help(&args[1..]) {
                println!("{USAGE_HELP}");
                return Ok(());
            }
            let mut options = PromptOptions::parse(&args[1..])?;
            if !options.words.is_empty() {
                return Err(ServiceError::invalid(
                    "usage [--provider ID] [--account ID]",
                ));
            }
            let client = Client::connect()?;
            options.resolve_account(&client)?;
            print_json(&client.request(
                "GET",
                &format!("/api/accounts/{}/usage", options.account),
                None,
            )?);
            Ok(())
        }
        "status" => {
            if wants_help(&args[1..]) {
                println!("{STATUS_HELP}");
                return Ok(());
            }
            if args.len() > 1 {
                return Err(ServiceError::invalid("usage: vxc status"));
            }
            let client = Client::connect()?;
            print_json(&client.request("GET", "/api/status", None)?);
            Ok(())
        }
        "doctor" => {
            if wants_help(&args[1..]) {
                println!("{DOCTOR_HELP}");
                return Ok(());
            }
            let mut options = PromptOptions::parse(&args[1..])?;
            if let Some(bad) = options
                .words
                .iter()
                .find(|s| !matches!(s.as_str(), "--live" | "--refresh"))
            {
                return Err(ServiceError::invalid(format!(
                    "unexpected argument '{bad}'; usage: vxc doctor [--refresh] [--provider ID] [--account ID]"
                )));
            }
            let refresh = options
                .words
                .iter()
                .any(|s| s == "--live" || s == "--refresh");
            let client = Client::connect()?;
            if refresh {
                options.resolve_account(&client)?;
                print_json(&client.request(
                    "POST",
                    &format!("/api/accounts/{}/refresh", options.account),
                    Some(&json!({})),
                )?);
            } else {
                print_json(&client.request("GET", "/api/status", None)?);
            }
            Ok(())
        }
        "model" | "models" => model_command(&args[1..]),
        "exec" => {
            if wants_flag_help(&args[1..]) {
                println!("{EXEC_HELP}");
                return Ok(());
            }
            run_agent(PromptOptions::parse(&args[1..])?)
        }
        "image" => {
            if wants_flag_help(&args[1..]) {
                println!("{IMAGE_HELP}");
                return Ok(());
            }
            image_command(&args[1..])
        }
        "session" | "sessions" => session_command(&args[1..]),
        "run" | "runs" => run_command(&args[1..]),
        "artifact" | "artifacts" => {
            if wants_help(&args[1..]) {
                println!("{ARTIFACT_HELP}");
                return Ok(());
            }
            if args.len() != 5 || args[1] != "get" {
                return Err(ServiceError::invalid("artifact get ACCOUNT ID DEST"));
            }
            let client = Client::connect()?;
            client.download_artifact(
                identifier(&args[2])?,
                identifier(&args[3])?,
                Path::new(&args[4]),
            )?;
            Ok(())
        }
        _ => {
            let options = PromptOptions::parse(args)?;
            if options.print {
                run_agent(options)
            } else {
                crate::tui::run(options)
            }
        }
    }
}

fn model_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{MODEL_HELP}");
        return Ok(());
    }
    let mut options = PromptOptions::parse(args)?;
    if let Some(bad) = options
        .words
        .iter()
        .find(|s| !matches!(s.as_str(), "--live" | "--refresh"))
    {
        return Err(ServiceError::invalid(format!(
            "unexpected argument '{bad}'; usage: vxc model [--refresh] [--provider ID] [--account ID]"
        )));
    }
    let refresh = options
        .words
        .iter()
        .any(|s| s == "--live" || s == "--refresh");
    if !refresh
        && options.provider.is_none()
        && crate::rpc::workspace_client::selected_connection()
            == crate::rpc::client::Connection::Local
    {
        let store = Store::open(&root())?;
        let account_id = if options.overrides.contains("account") {
            store
                .resolve_account_query(&options.account, None)
                .map(|a| a.id)
                .unwrap_or_else(|_| options.account.clone())
        } else {
            match store.resolve_active_account_id() {
                Ok(id) => id,
                Err(err) if err.code == ErrorCode::NotFound => String::new(),
                Err(err) => return Err(err),
            }
        };
        print_json(&store.model_catalog(&account_id)?);
        return Ok(());
    }
    let client = Client::connect()?;
    options.resolve_account(&client)?;
    if refresh {
        print_json(&client.request(
            "POST",
            &format!("/api/accounts/{}/refresh", options.account),
            Some(&json!({})),
        )?);
    } else {
        print_json(&client.request(
            "GET",
            &format!("/api/accounts/{}/models", options.account),
            None,
        )?);
    }
    Ok(())
}
fn parse_network_mode(raw: &str) -> Result<crate::agent::sandbox::NetworkMode> {
    match raw {
        "off" => Ok(crate::agent::sandbox::NetworkMode::Off),
        "allowlist" => Ok(crate::agent::sandbox::NetworkMode::Allowlist),
        "allow-public" => Ok(crate::agent::sandbox::NetworkMode::AllowPublic),
        "unrestricted" => Ok(crate::agent::sandbox::NetworkMode::Unrestricted),
        _ => Err(ServiceError::invalid(
            "network mode must be off, allowlist, allow-public, or unrestricted",
        )),
    }
}

fn sandbox_command(args: &[String]) -> Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("probe");
    match sub {
        "probe" => {
            let caps = crate::agent::sandbox::probe_host_sandbox_fresh();
            let driver = crate::rpc::pb::SandboxDriverKind::try_from(caps.active_driver)
                .map(|d| format!("{d:?}"))
                .unwrap_or_else(|_| "Unknown".into());
            print_json(&json!({
                "active_driver": driver,
                "available": caps.available,
                "degraded": caps.degraded,
                "supports_workspace_only_read": caps.supports_workspace_only_read,
                "supports_network_isolation": caps.supports_network_isolation,
                "supports_domain_proxy": caps.supports_domain_proxy,
                "bwrap_path": caps.bwrap_path,
                "unavailable_reason": caps.unavailable_reason,
                "remediation_hint": caps.remediation_hint,
            }));
            Ok(())
        }
        "run" => {
            let mut policy = crate::agent::sandbox::ExecutionPolicy::default_coding();
            let mut workspace = std::env::current_dir().map_err(ServiceError::storage)?;
            let mut cmd_args: Vec<String> = Vec::new();
            let mut iter = args[1..].iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--" => {
                        cmd_args.extend(iter.cloned());
                        break;
                    }
                    "--sandbox" => {
                        let raw = iter
                            .next()
                            .ok_or_else(|| ServiceError::invalid("missing --sandbox value"))?;
                        policy.sandbox.mode = match raw.as_str() {
                            "read-only" | "readonly" => crate::agent::sandbox::SandboxMode::ReadOnly,
                            "workspace-write" => crate::agent::sandbox::SandboxMode::WorkspaceWrite,
                            "unrestricted" => crate::agent::sandbox::SandboxMode::Unrestricted,
                            _ => {
                                return Err(ServiceError::invalid(
                                    "--sandbox must be read-only, workspace-write, or unrestricted",
                                ))
                            }
                        };
                    }
                    "--read-boundary" => {
                        let raw = iter.next().ok_or_else(|| {
                            ServiceError::invalid("missing --read-boundary value")
                        })?;
                        policy.sandbox.filesystem.read_boundary = match raw.as_str() {
                            "host-except-denied" => {
                                crate::agent::sandbox::ReadBoundary::HostExceptDenied
                            }
                            "workspace-only" => crate::agent::sandbox::ReadBoundary::WorkspaceOnly,
                            _ => {
                                return Err(ServiceError::invalid(
                                    "--read-boundary must be host-except-denied or workspace-only",
                                ))
                            }
                        };
                    }
                    "--net" => {
                        let raw = iter
                            .next()
                            .ok_or_else(|| ServiceError::invalid("missing --net value"))?;
                        policy.sandbox.network.shell_mode = parse_network_mode(raw)?;
                    }
                    "-C" | "--cd" => {
                        workspace = PathBuf::from(
                            iter.next()
                                .ok_or_else(|| ServiceError::invalid("missing workspace dir"))?,
                        );
                    }
                    other => {
                        cmd_args.push(other.to_string());
                        cmd_args.extend(iter.cloned());
                        break;
                    }
                }
            }
            if cmd_args.is_empty() {
                return Err(ServiceError::invalid(
                    "usage: vxc sandbox run [--sandbox read-only|workspace-write] [--read-boundary ...] [--net off|allowlist|allow-public] -- <command...>",
                ));
            }
            let workspace = crate::domain::canonicalize_clean(&workspace)
                .map_err(ServiceError::storage)?;
            let vxc_home = app_dir();
            let tmp_dir = crate::agent::sandbox::ensure_session_tmp_dir(&vxc_home, "sandbox_cli")
                .map_err(ServiceError::storage)?;
            let host_env: Vec<(String, String)> = std::env::vars().collect();
            let env = crate::agent::sandbox::build_scrubbed_env(
                &policy,
                &host_env,
                Some(&tmp_dir),
                None,
                None,
            );
            let spec = crate::agent::sandbox::SandboxLaunchSpec {
                policy,
                effective_root: workspace.clone(),
                cwd: workspace,
                volvoxcode_home: Some(vxc_home),
                session_tmp_dir: tmp_dir,
                shell_program: cmd_args[0].clone(),
                shell_args: cmd_args[1..].to_vec(),
                env,
                proxy_uds_path: None,
                proxy_tcp_port: None,
            };
            let prepared = crate::agent::sandbox::prepare_sandboxed_command(&spec)
                .map_err(ServiceError::invalid)?;
            if let Some(warn) = &prepared.degraded_warning {
                eprintln!("{warn}");
            }
            let status = std::process::Command::new(&prepared.program)
                .args(&prepared.args)
                .env_clear()
                .envs(&prepared.env)
                .current_dir(&prepared.cwd)
                .status()
                .map_err(ServiceError::storage)?;
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
            Ok(())
        }
        _ => Err(ServiceError::invalid(
            "usage: vxc sandbox [probe | run [--sandbox ...] [--read-boundary ...] [--net ...] -- <command...>]",
        )),
    }
}

fn print_json(value: &impl serde::Serialize) {
    println!("{}", serde_json::to_string_pretty(value).unwrap());
}
fn identifier(value: &str) -> Result<&str> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Err(ServiceError::invalid("invalid identifier"))
    } else {
        Ok(value)
    }
}
fn account_query(value: &str) -> Result<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        Err(ServiceError::invalid("invalid account selector"))
    } else {
        Ok(trimmed)
    }
}
#[derive(Default, Clone)]
pub struct PromptOptions {
    pub(crate) account: String,
    pub(crate) provider: Option<String>,
    pub(crate) provider_name: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) thinking: Option<String>,
    pub(crate) session: Option<String>,
    pub(crate) temporary: bool,
    pub(crate) keep: bool,
    pub(crate) files: Vec<PathBuf>,
    pub(crate) workspace: PathBuf,
    pub(crate) agent: bool,
    pub(crate) yolo: bool,
    pub(crate) no_shell: bool,
    pub(crate) policy: crate::agent::sandbox::ExecutionPolicy,
    pub(crate) timeout: u64,
    pub(crate) knowledge: Option<String>,
    pub(crate) mcp: Option<PathBuf>,
    pub(crate) words: Vec<String>,
    pub(crate) print: bool,
    pub(crate) json: bool,
    pub(crate) resume: Option<String>,
    pub(crate) workers: Option<usize>,
    pub(crate) pace: Option<crate::gemini::HumanPace>,
    pub(crate) overrides: std::collections::HashSet<String>,
}
impl PromptOptions {
    pub fn parse(args: &[String]) -> Result<Self> {
        let mut o = Self {
            account: default_account(),
            workspace: std::env::current_dir().map_err(ServiceError::storage)?,
            no_shell: false,
            policy: crate::agent::sandbox::ExecutionPolicy::default_coding(),
            timeout: 120,
            ..Default::default()
        };
        let mut iter = args.iter().peekable();
        while let Some(arg) = iter.next() {
            let field = match arg.as_str() {
                "-m" | "--model" => Some("model"),
                "--thinking" => Some("thinking"),
                "-C" | "--cd" => Some("workspace"),
                "--provider" => Some("provider"),
                "--account" => Some("account"),
                "--no-shell" => Some("no_shell"),
                "--mcp-config" => Some("mcp"),
                "--knowledge" => Some("knowledge"),
                _ => None,
            };
            if let Some(field) = field {
                o.overrides.insert(field.into());
            }
            match arg.as_str() {
                "--provider" => {
                    o.provider = Some(
                        identifier(
                            iter.next()
                                .ok_or_else(|| ServiceError::invalid("missing provider ID"))?,
                        )?
                        .into(),
                    )
                }
                "--account" => {
                    o.account = account_query(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing account"))?,
                    )?
                    .into()
                }
                "-m" | "--model" => {
                    o.model = Some(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing model"))?
                            .into(),
                    )
                }
                "--thinking" => {
                    o.thinking = Some(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing thinking level"))?
                            .into(),
                    )
                }
                "--session" => {
                    o.session = Some(
                        identifier(
                            iter.next()
                                .ok_or_else(|| ServiceError::invalid("missing session"))?,
                        )?
                        .into(),
                    )
                }
                "--print" | "-p" => o.print = true,
                "--json" => o.json = true,
                "--continue" | "-c" | "--last" => o.resume = Some("last".into()),
                "--resume" => {
                    if let Some(next) = iter.peek().filter(|v| !v.starts_with('-')) {
                        o.resume = Some(identifier(next)?.into());
                        iter.next();
                    } else {
                        o.resume = Some(String::new());
                    }
                }
                "--keep-session" => o.keep = true,
                "--detach" => return Err(ServiceError::invalid("automatic daemons stop after their last client exits; keep the command running until the task finishes")),
                "--yolo" | "--dangerously-bypass-all" => {
                    o.agent = true;
                    o.yolo = true;
                    o.no_shell = false;
                    o.policy = crate::agent::sandbox::ExecutionPolicy::yolo();
                    o.overrides.insert("agent".into());
                    o.overrides.insert("no_shell".into());
                    o.overrides.insert("policy".into());
                }
                "--strict" => {
                    o.agent = true;
                    o.yolo = false;
                    o.policy = crate::agent::sandbox::ExecutionPolicy::strict();
                    o.overrides.insert("agent".into());
                    o.overrides.insert("policy".into());
                }
                "--sandbox" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid(
                            "missing value for --sandbox (read-only|workspace-write|unrestricted)",
                        )
                    })?;
                    o.policy.sandbox.mode = match raw.as_str() {
                        "read-only" | "readonly" => crate::agent::sandbox::SandboxMode::ReadOnly,
                        "workspace-write" => crate::agent::sandbox::SandboxMode::WorkspaceWrite,
                        "unrestricted" => crate::agent::sandbox::SandboxMode::Unrestricted,
                        _ => {
                            return Err(ServiceError::invalid(
                                "--sandbox must be read-only, workspace-write, or unrestricted",
                            ))
                        }
                    };
                    o.agent = true;
                    o.overrides.insert("policy".into());
                }
                "--read-boundary" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid(
                            "missing value for --read-boundary (host-except-denied|workspace-only)",
                        )
                    })?;
                    o.policy.sandbox.filesystem.read_boundary = match raw.as_str() {
                        "host-except-denied" => {
                            crate::agent::sandbox::ReadBoundary::HostExceptDenied
                        }
                        "workspace-only" => crate::agent::sandbox::ReadBoundary::WorkspaceOnly,
                        _ => {
                            return Err(ServiceError::invalid(
                                "--read-boundary must be host-except-denied or workspace-only",
                            ))
                        }
                    };
                    o.overrides.insert("policy".into());
                }
                "--approval" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid(
                            "missing value for --approval (ask|auto-in-sandbox|never-ask)",
                        )
                    })?;
                    match raw.as_str() {
                        "ask" | "ask-all" => {
                            o.policy.approval.mode = crate::agent::sandbox::ApprovalMode::Ask;
                        }
                        "auto-in-sandbox" => {
                            let auto = crate::agent::sandbox::ExecutionPolicy::auto_in_sandbox();
                            let existing_rules = o.policy.approval.shell_rules.clone();
                            o.policy.approval = auto.approval;
                            o.policy.approval.shell_rules = existing_rules;
                        }
                        "never-ask" => {
                            o.policy.approval.mode = crate::agent::sandbox::ApprovalMode::NeverAsk;
                        }
                        _ => {
                            return Err(ServiceError::invalid(
                                "--approval must be ask, auto-in-sandbox, or never-ask",
                            ))
                        }
                    }
                    o.overrides.insert("policy".into());
                }
                "--net" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid(
                            "missing value for --net (off|allowlist|allow-public|unrestricted)",
                        )
                    })?;
                    o.policy.sandbox.network.shell_mode = parse_network_mode(raw)?;
                    o.overrides.insert("policy".into());
                }
                "--web-net" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid(
                            "missing value for --web-net (off|allowlist|allow-public|unrestricted)",
                        )
                    })?;
                    o.policy.sandbox.network.web_fetch_mode = parse_network_mode(raw)?;
                    o.overrides.insert("policy".into());
                }
                "--private-net" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid("missing value for --private-net (ask|deny|allow)")
                    })?;
                    o.policy.sandbox.network.private_network = match raw.as_str() {
                        "ask" => crate::agent::sandbox::PrivateNetworkPolicy::Ask,
                        "deny" => crate::agent::sandbox::PrivateNetworkPolicy::Deny,
                        "allow" => crate::agent::sandbox::PrivateNetworkPolicy::Allow,
                        _ => {
                            return Err(ServiceError::invalid(
                                "--private-net must be ask, deny, or allow",
                            ))
                        }
                    };
                    o.overrides.insert("policy".into());
                }
                "--allow-domain" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing domain pattern"))?;
                    o.policy.sandbox.network.allow_domains.push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--deny-domain" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing domain pattern"))?;
                    o.policy.sandbox.network.deny_domains.push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--allow-cidr" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing CIDR"))?;
                    o.policy.sandbox.network.allow_cidrs.push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--deny-cidr" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing CIDR"))?;
                    o.policy.sandbox.network.deny_cidrs.push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--add-read-dir" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing directory path"))?;
                    o.policy
                        .sandbox
                        .filesystem
                        .extra_read_paths
                        .push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--add-write-dir" => {
                    let v = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing directory path"))?;
                    o.policy
                        .sandbox
                        .filesystem
                        .extra_write_paths
                        .push(v.clone());
                    o.overrides.insert("policy".into());
                }
                "--agent" => {
                    o.agent = true;
                    o.yolo = false;
                    o.overrides.insert("agent".into());
                }
                "--chat" => {
                    o.agent = false;
                    o.yolo = false;
                    o.overrides.insert("agent".into());
                }
                "--temp" | "--temporary" => {
                    o.temporary = true;
                    o.overrides.insert("temporary".into());
                }
                "--no-shell" => {
                    o.no_shell = true;
                    o.policy.set_pack(crate::core::model::PACK_SHELL, false);
                    o.yolo = false;
                }
                "--file" | "-i" | "--image" => o.files.push(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing file"))?,
                )),
                "-C" | "--cd" => {
                    o.workspace = PathBuf::from(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing workspace"))?,
                    )
                }
                "--timeout" => {
                    o.timeout = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing timeout"))?
                        .parse()
                        .map_err(|_| ServiceError::invalid("invalid timeout"))?
                }
                "--workers" => {
                    let workers: usize = iter
                        .next()
                        .ok_or_else(|| ServiceError::invalid("missing worker count"))?
                        .parse()
                        .map_err(|_| ServiceError::invalid("--workers must be 1..16"))?;
                    if !(1..=16).contains(&workers) {
                        return Err(ServiceError::invalid("--workers must be 1..16"));
                    }
                    o.workers = Some(workers);
                }
                "--pace" => {
                    let raw = iter.next().ok_or_else(|| {
                        ServiceError::invalid("missing pace level (fast|low|high|os)")
                    })?;
                    let pace = crate::gemini::HumanPace::parse(raw).ok_or_else(|| {
                        ServiceError::invalid("--pace must be fast, low, high, or os")
                    })?;
                    o.pace = Some(pace);
                }
                "--knowledge" => {
                    o.knowledge = Some(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing source"))?
                            .into(),
                    )
                }
                "--mcp-config" => {
                    o.mcp = Some(PathBuf::from(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing config"))?,
                    ))
                }
                "--live" | "--refresh" => o.words.push(arg.clone()),
                "--" => {
                    o.words.extend(iter.cloned());
                    break;
                }
                "-" => {
                    use std::io::Read;
                    let mut text = String::new();
                    std::io::stdin()
                        .take(48001)
                        .read_to_string(&mut text)
                        .map_err(ServiceError::storage)?;
                    if text.len() > 48000 {
                        return Err(ServiceError::invalid("stdin prompt exceeds 48000 bytes"));
                    }
                    o.words.push(text);
                }
                s if s.starts_with('-') => {
                    return Err(ServiceError::invalid(format!("unknown option {s}")))
                }
                _ => o.words.push(arg.clone()),
            }
        }
        o.workspace =
            crate::domain::canonicalize_clean(&o.workspace).map_err(ServiceError::storage)?;
        if let Some(path) = &o.mcp {
            o.mcp = Some(crate::domain::canonicalize_clean(path).map_err(ServiceError::storage)?);
        }
        if !o.workspace.is_dir() {
            return Err(ServiceError::invalid(
                "working directory must be a directory",
            ));
        }
        Ok(o)
    }
    #[cfg(test)]
    pub(crate) fn inherit(&mut self, request: &crate::domain::AgentRequest) -> Result<()> {
        if self.overrides.contains("workspace") && self.workspace != request.workspace {
            return Err(ServiceError::invalid("resume requires the original working directory; omit -C or start a new conversation"));
        }
        if (self.overrides.contains("account") || self.overrides.contains("provider"))
            && self.account != request.account_id
        {
            return Err(ServiceError::invalid(
                "resume requires the original account",
            ));
        }
        self.workspace = request.workspace.clone();
        self.account = request.account_id.clone();
        if !self.overrides.contains("model") {
            self.model = request.model.clone();
        }
        if !self.overrides.contains("thinking") {
            self.thinking = request.thinking.clone();
        }
        if !self.overrides.contains("agent") {
            self.agent = !request.chat_only;
            self.yolo = self.agent
                && request
                    .policy_override
                    .as_ref()
                    .is_some_and(|p| p.is_yolo())
                && !self.overrides.contains("policy")
                && !(self.overrides.contains("no_shell") && self.no_shell);
        }
        if !self.overrides.contains("policy") {
            if let Some(pol) = &request.policy_override {
                let existing_shell_rules = self.policy.approval.shell_rules.clone();
                let mut next = pol.clone();
                if next.approval.shell_rules.is_empty() && !existing_shell_rules.is_empty() {
                    next.approval.shell_rules = existing_shell_rules;
                }
                self.no_shell = !next.has_pack(crate::core::model::PACK_SHELL);
                self.policy = next;
            }
        }
        if !self.overrides.contains("no_shell") {
            self.no_shell = request.no_shell;
        }
        // Always inherit [temp] from the resumed job: resuming a `[temp]` conversation must stay
        // temporary regardless of the current `self.temporary` state or overrides.  There is no
        // `--no-temp` flag, so the override can only mean `--temp` (which already sets `true`).
        // The `||` preserves active/saved `/temp on` when resuming a normal job so server history
        // is never silently written.
        self.temporary = self.temporary || request.is_temporary();
        if !self.overrides.contains("mcp") {
            self.mcp = request.mcp_config.clone();
        }
        if !self.overrides.contains("knowledge") {
            self.knowledge = request.knowledge.clone();
        }
        Ok(())
    }
    pub(crate) fn inherit_session(
        &mut self,
        restored: &crate::session_restore::RestoredSession,
    ) -> Result<()> {
        if self.overrides.contains("workspace") && self.workspace != restored.workspace {
            return Err(ServiceError::invalid("resume requires the original working directory; omit -C or start a new conversation"));
        }
        if (self.overrides.contains("account") || self.overrides.contains("provider"))
            && self.account != restored.account_id
        {
            return Err(ServiceError::invalid(
                "resume requires the original account",
            ));
        }
        self.workspace = restored.workspace.clone();
        self.account = restored.account_id.clone();
        if !self.overrides.contains("model") {
            self.model = restored.effective_model();
        }
        if !self.overrides.contains("thinking") {
            self.thinking = restored.effective_thinking();
        }
        let restored_policy = restored.effective_policy();
        if !self.overrides.contains("agent") {
            self.agent = !restored.chat_only();
            self.yolo = self.agent
                && restored_policy.as_ref().is_some_and(|p| p.is_yolo())
                && !self.overrides.contains("policy")
                && !(self.overrides.contains("no_shell") && self.no_shell);
        }
        if !self.overrides.contains("policy") {
            if let Some(pol) = restored_policy {
                if !pol.is_yolo() || self.yolo {
                    let existing_shell_rules = self.policy.approval.shell_rules.clone();
                    let mut next = pol;
                    if next.approval.shell_rules.is_empty() && !existing_shell_rules.is_empty() {
                        next.approval.shell_rules = existing_shell_rules;
                    }
                    if !self.overrides.contains("no_shell") {
                        self.no_shell = !next.has_pack(crate::core::model::PACK_SHELL);
                    }
                    self.policy = next;
                } else if self.overrides.contains("no_shell") {
                    self.policy
                        .set_pack(crate::core::model::PACK_SHELL, !self.no_shell);
                }
            } else if !self.overrides.contains("no_shell") {
                self.no_shell = !self.policy.has_pack(crate::core::model::PACK_SHELL);
            }
        }
        self.temporary = self.temporary || restored.is_temporary();
        Ok(())
    }
    pub(crate) fn apply_worker_override(&self) {
        if self.workers.is_none() && self.pace.is_none() {
            return;
        }
        let store = Store::open(&root()).ok();
        if let Some(workers) = self.workers {
            crate::tab_pool::set_worker_tabs(store.as_ref(), workers);
        }
        if let Some(pace) = self.pace {
            crate::gemini::set_human_pace(store.as_ref(), pace);
        }
    }
    pub(crate) fn resolve_account(&mut self, client: &Client) -> Result<()> {
        self.resolve_or_create_account(client, false)?;
        if self.account.is_empty() {
            return Err(ServiceError::new(
                ErrorCode::NotFound,
                "provider",
                "no provider configured. Run `/provider` in the TUI, or `vxc provider add` / `vxc account login --provider <ID>`.",
            ));
        }
        Ok(())
    }
    pub(crate) fn resolve_or_create_account(
        &mut self,
        client: &Client,
        auto_create: bool,
    ) -> Result<bool> {
        let status = match client.request("GET", "/api/status", None) {
            Ok(v) => v,
            Err(e) if self.overrides.contains("provider") => return Err(e),
            Err(_) => return Ok(false),
        };
        let accounts = status["accounts"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let providers = status["providers"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let active_account_id = status["active_account_id"]
            .as_str()
            .filter(|s| !s.trim().is_empty());
        match resolve_account_from_lists(
            &mut self.account,
            &mut self.provider,
            &mut self.provider_name,
            self.overrides.contains("account"),
            self.overrides.contains("provider"),
            active_account_id,
            accounts,
            providers,
        ) {
            Ok(()) => Ok(false),
            Err(err)
                if auto_create
                    && err.code == ErrorCode::NotFound
                    && self.overrides.contains("provider")
                    && !self.overrides.contains("account") =>
            {
                let requested = self.provider.clone().unwrap_or_default();
                let created = client.request(
                    "POST",
                    &format!("/api/providers/{requested}/ensure-account"),
                    Some(&json!({})),
                )?;
                self.account = created["id"]
                    .as_str()
                    .ok_or_else(|| ServiceError::invalid("created account missing id"))?
                    .to_owned();
                let _ = client.request(
                    "POST",
                    "/api/accounts/active",
                    Some(&json!({"account_id": self.account})),
                );
                self.provider_name = providers
                    .iter()
                    .find(|p| p["id"].as_str() == Some(requested.as_str()))
                    .and_then(|p| p["name"].as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Ok(true)
            }
            Err(err) => Err(err),
        }
    }

    pub(crate) fn load_saved_policy(&mut self, root: &Path) {
        let saved = crate::tui::preferences::Preferences::open(root)
            .ok()
            .and_then(|prefs| prefs.execution_policy());
        if self.yolo {
            let mut yolo = crate::agent::sandbox::ExecutionPolicy::yolo();
            if let Some(p) = saved {
                yolo.approval.shell_rules = p.approval.shell_rules;
            } else {
                yolo.approval.shell_rules = self.policy.approval.shell_rules.clone();
            }
            self.policy = yolo;
            self.no_shell = false;
            return;
        }
        if let Some(mut pol) = saved {
            if !self.overrides.contains("policy") {
                if self.overrides.contains("no_shell") {
                    pol.set_pack(crate::core::model::PACK_SHELL, !self.no_shell);
                }
                self.no_shell = !pol.has_pack(crate::core::model::PACK_SHELL);
                self.policy = pol;
            } else if self.policy.approval.shell_rules.is_empty() {
                self.policy.approval.shell_rules = pol.approval.shell_rules;
            }
        }
    }

    pub(crate) fn load_saved_temporary(&mut self, root: &Path) {
        if !self.overrides.contains("temporary") {
            if let Ok(prefs) = crate::tui::preferences::Preferences::open(root) {
                self.temporary = prefs.temporary();
            }
        }
    }

    /// Resolve `temporary` mode for low-level `chat`/`image` commands.
    ///
    /// Unlike `run_agent` (`--resume`), which can branch a normal parent conversation into a new
    /// temporary turn using local context when saved `/temp on` is active, `chat --session <ID>`
    /// targets a specific browser session whose `SessionMode` is fixed on the server
    /// (`Service::submit` rejects mode mismatches). When `--session` is given without `--temp`, we
    /// intentionally skip saved `/temp on` and adopt the target session's recorded mode instead.
    pub(crate) fn resolve_chat_temporary(
        &mut self,
        root: &Path,
        fetch_session: impl FnOnce(&str) -> Result<crate::rpc::pb::ProviderSession>,
    ) {
        if let Some(sid) = self.session.as_deref() {
            if !self.overrides.contains("temporary") {
                if let Ok(session) = fetch_session(sid) {
                    if session_is_temporary(&session) == Some(true) {
                        self.temporary = true;
                    }
                }
            }
        } else {
            self.load_saved_temporary(root);
        }
    }

    pub(crate) fn effective_policy(&self) -> crate::agent::sandbox::ExecutionPolicy {
        if self.yolo {
            let mut pol = crate::agent::sandbox::ExecutionPolicy::yolo();
            pol.approval.shell_rules = self.policy.approval.shell_rules.clone();
            pol
        } else {
            let mut pol = self.policy.clone();
            if self.no_shell {
                pol.set_pack(crate::core::model::PACK_SHELL, false);
            }
            pol
        }
    }

    pub(crate) fn agent_request(
        &self,
        task: String,
        conversation_id: Option<String>,
    ) -> crate::domain::AgentRequest {
        let policy = self.effective_policy();
        let no_shell = !policy.has_pack(crate::core::model::PACK_SHELL);
        crate::domain::AgentRequest {
            environment: None,
            task,
            workspace: self.workspace.clone(),
            account_id: self.account.clone(),
            model: self.model.clone(),
            thinking: self.thinking.clone(),
            session_mode: SessionMode::from_temporary(self.temporary),
            no_shell,
            max_steps: 0,
            knowledge: self.knowledge.clone(),
            mcp_config: self.mcp.clone(),
            artifacts: Vec::new(),
            conversation_id,
            chat_only: !self.agent,
            policy_override: if self.agent { Some(policy) } else { None },
            session_retention: SessionRetention::Unspecified,
        }
    }
}
fn with_temporary_unsupported_hint(
    err: ServiceError,
    temporary: bool,
    cli_temp_override: bool,
) -> ServiceError {
    if temporary {
        let lower = err.message.to_ascii_lowercase();
        let is_temp_unsupported = lower.contains("temporary")
            && (err.code == ErrorCode::UnsupportedCapability
                || lower.contains("does not support temporary sessions")
                || lower.contains("temporary chat control unavailable")
                || lower.contains("unsupported capability"));
        if is_temp_unsupported {
            let mut enriched = err;
            if cli_temp_override {
                enriched.message.push_str(
                    "\nHint: omit `--temp` or select a provider that supports temporary sessions.",
                );
            } else {
                enriched.message.push_str(
                    "\nHint: run `/temp off` in the TUI to disable saved temporary mode, or select a provider that supports temporary sessions.",
                );
            }
            return enriched;
        }
    }
    err
}
fn run_agent(mut o: PromptOptions) -> Result<()> {
    o.apply_worker_override();
    o.load_saved_policy(&root());
    o.load_saved_temporary(&root());
    let client = Client::connect()?;
    o.resolve_account(&client)?;
    let conversation_id = if let Some(id) = &o.resume {
        let restored = client.restore_session(id, &o.workspace, &o.account)?;
        o.inherit_session(&restored)?;
        Some(restored.session.id)
    } else {
        None
    };
    let mut prepared = crate::input::prepare(&o.words.join(" "), &o.workspace, &o.files)?;
    for warning in &prepared.warnings {
        eprintln!("warning: {warning}");
    }
    if prepared.text.trim().is_empty() {
        crate::input::cleanup_temp_attachments(&prepared.attachments);
        return Err(ServiceError::invalid("provide a task or follow-up prompt"));
    }
    let remote_slots: Vec<crate::input::AttachmentSource> = prepared
        .attachments
        .iter()
        .filter(|a| a.is_remote())
        .cloned()
        .collect();
    let policy = o.effective_policy();
    let uploaded = client.upload_attachments(&o.account, prepared.attachments, &policy)?;
    crate::input::resolve_slot_markers(&mut prepared.text, &remote_slots, &uploaded.renamed_slots);
    let cli_temp_override = o.overrides.contains("temporary");
    let mut request = o.agent_request(prepared.text, conversation_id);
    request.artifacts = uploaded.artifact_ids;
    let started = client
        .start_agent(request)
        .map_err(|err| with_temporary_unsupported_hint(err, o.temporary, cli_temp_override))?;
    let id = started.id.as_str();
    let conv_id = started.conversation_id.as_str();
    let mode_desc = if !o.agent {
        "chat".to_owned()
    } else if o.yolo {
        eprintln!("\x1b[1;31mWARNING: --yolo (--dangerously-bypass-all) active — OS sandbox, path/network/shell deny rules, and ALL approval prompts are bypassed (LOCAL_OWNER only).\x1b[0m");
        "agent (--yolo, UNRESTRICTED, bypass-all)".to_owned()
    } else {
        format!("agent ({})", o.effective_policy().summary())
    };
    let mode_desc = if o.temporary {
        format!("{mode_desc}, temporary")
    } else {
        mode_desc
    };
    eprintln!("mode: {mode_desc} | conversation: {conv_id} | agent: {id}");
    follow_agent_from(
        &client,
        id,
        started.seq,
        started.run_id.as_deref(),
        o.json,
        o.print,
    )
    .map_err(|err| with_temporary_unsupported_hint(err, o.temporary, cli_temp_override))
}

fn clip_preview_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

fn push_multiline_preview(lines: &mut Vec<String>, prefix: &str, text: &str, max_lines: usize) {
    let all_lines: Vec<&str> = text.lines().collect();
    if all_lines.is_empty() {
        lines.push(format!("{prefix}(empty)"));
        return;
    }
    for line in all_lines.iter().take(max_lines) {
        lines.push(format!("{prefix}{}", clip_preview_chars(line, 120)));
    }
    if all_lines.len() > max_lines {
        lines.push(format!(
            "{prefix}… ({} more line(s))",
            all_lines.len() - max_lines
        ));
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolPreviewKind {
    Removed,
    Added,
    Code,
    Command,
    Muted,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolPreviewBlock {
    pub(crate) prefix: &'static str,
    pub(crate) text: String,
    pub(crate) kind: ToolPreviewKind,
    pub(crate) max_lines: usize,
}

#[derive(Debug, Clone)]
pub(crate) struct ToolCallPreview {
    pub(crate) tool: String,
    pub(crate) detail: String,
    pub(crate) detail_muted: bool,
    pub(crate) blocks: Vec<ToolPreviewBlock>,
}

pub(crate) fn describe_tool_approval_call(call: &Value) -> ToolCallPreview {
    let tool = call["tool"].as_str().unwrap_or("tool").to_owned();
    let args = &call["args"];
    let mut detail = String::new();
    let mut detail_muted = false;
    let mut blocks = Vec::new();
    match tool.as_str() {
        "edit_file" => {
            let path = args["path"].as_str().unwrap_or("");
            let replace_all = args["replace_all"].as_bool().unwrap_or(false);
            let suffix = if replace_all { " (replace_all)" } else { "" };
            detail = format!(": {path}{suffix}");
            if let Some(old_text) = args["old_text"].as_str() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      - ",
                    text: old_text.to_owned(),
                    kind: ToolPreviewKind::Removed,
                    max_lines: 6,
                });
            }
            if let Some(new_text) = args["new_text"].as_str() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      + ",
                    text: new_text.to_owned(),
                    kind: ToolPreviewKind::Added,
                    max_lines: 6,
                });
            }
        }
        "write_file" => {
            let path = args["path"].as_str().unwrap_or("");
            let content = args["content"].as_str().unwrap_or("");
            let line_count = content.lines().count();
            detail = format!(": {path} ({line_count} lines, {} bytes)", content.len());
            if !content.is_empty() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      | ",
                    text: content.to_owned(),
                    kind: ToolPreviewKind::Code,
                    max_lines: 6,
                });
            }
        }
        "run_shell" | "start_process" => {
            let mut opts = Vec::new();
            if let Some(cwd) = args["cwd"].as_str().filter(|s| !s.is_empty()) {
                opts.push(format!("cwd={cwd}"));
            }
            if let Some(timeout) = args["timeout_secs"].as_u64() {
                opts.push(format!("timeout={timeout}s"));
            }
            if !opts.is_empty() {
                detail = format!(" ({})", opts.join(", "));
                detail_muted = true;
            }
            if let Some(cmd) = args["command"].as_str() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      $ ",
                    text: cmd.to_owned(),
                    kind: ToolPreviewKind::Command,
                    max_lines: 6,
                });
            }
        }
        "read_file" => {
            let path = args["path"].as_str().unwrap_or("");
            let range = match (args["start_line"].as_u64(), args["end_line"].as_u64()) {
                (Some(s), Some(e)) => format!(" (lines {s}..{e})"),
                (Some(s), None) => format!(" (from line {s})"),
                (None, Some(e)) => format!(" (through line {e})"),
                (None, None) => String::new(),
            };
            detail = format!(": {path}{range}");
        }
        "find_files" => {
            let pattern = args["pattern"].as_str().unwrap_or("*");
            let mut meta = Vec::new();
            if let Some(dir) = args["dir"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("dir={dir}"));
            }
            if let Some(limit) = args["limit"].as_u64() {
                meta.push(format!("limit={limit}"));
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            detail = format!(": {pattern}{suffix}");
        }
        "grep_search" => {
            let query = args["pattern"].as_str().unwrap_or("");
            let mut meta = Vec::new();
            if let Some(dir) = args["path"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("path={dir}"));
            }
            if let Some(pat) = args["glob"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("glob={pat}"));
            }
            if let Some(mode) = args["output_mode"].as_str().filter(|s| *s != "content") {
                meta.push(format!("mode={mode}"));
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            detail = format!(": {:?}{suffix}", clip_preview_chars(query, 80));
        }
        "code_outline" => {
            detail = format!(": {}", args["path"].as_str().unwrap_or(""));
        }
        "find_symbol" => {
            let mut meta = Vec::new();
            if let Some(path) = args["path"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("path={path}"));
            }
            if args["include_body"].as_bool() == Some(true) {
                meta.push("body".to_string());
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            detail = format!(": {}{suffix}", args["name"].as_str().unwrap_or(""));
        }
        "find_references" => {
            let mut meta = Vec::new();
            if let Some(path) = args["path"].as_str().filter(|s| !s.is_empty()) {
                meta.push(format!("path={path}"));
            }
            let suffix = if meta.is_empty() {
                String::new()
            } else {
                format!(" ({})", meta.join(", "))
            };
            detail = format!(": {}{suffix}", args["name"].as_str().unwrap_or(""));
        }
        "process_output" | "stop_process" => {
            let proc_id = args["id"]
                .as_u64()
                .map(|v| v.to_string())
                .unwrap_or_else(|| args["id"].to_string());
            let wait = args["wait_secs"]
                .as_u64()
                .map(|w| format!(" (wait={w}s)"))
                .unwrap_or_default();
            detail = format!(": #{proc_id}{wait}");
        }
        "web_fetch" | "browser_fetch" => {
            let url = args["url"].as_str().unwrap_or("");
            detail = format!(": {url}");
        }
        "browser_control" => {
            let action = args["action"].as_str().unwrap_or("?");
            detail = format!(": action={action}");
            if args.as_object().is_some_and(|m| m.len() > 1) {
                let compact =
                    serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
                blocks.push(ToolPreviewBlock {
                    prefix: "      ",
                    text: compact,
                    kind: ToolPreviewKind::Muted,
                    max_lines: 6,
                });
            }
        }
        "spawn_agent" => {
            let label = args["label"].as_str().unwrap_or("worker");
            let mode_str = crate::tools::SubagentMode::parse_from_json(args)
                .map_or("invalid", crate::tools::SubagentMode::as_str);
            let scope_part = args
                .get("scope")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                })
                .filter(|v| !v.is_empty())
                .map(|v| format!(", scope=[{}]", v.join(", ")))
                .unwrap_or_default();
            detail = format!(": [{label}] (mode={mode_str}{scope_part})");
            if let Some(task) = args["task"].as_str() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      ",
                    text: task.to_owned(),
                    kind: ToolPreviewKind::Muted,
                    max_lines: 4,
                });
            }
        }
        "resume_agent" => {
            let agent_id = args["agent_id"].as_str().unwrap_or("worker");
            detail = format!(": [resume {agent_id}]");
            if let Some(task) = args["task"].as_str() {
                blocks.push(ToolPreviewBlock {
                    prefix: "      ",
                    text: task.to_owned(),
                    kind: ToolPreviewKind::Muted,
                    max_lines: 4,
                });
            }
        }
        _ => {
            if !args.is_null() && args.as_object().is_none_or(|m| !m.is_empty()) {
                let compact =
                    serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
                blocks.push(ToolPreviewBlock {
                    prefix: "      ",
                    text: compact,
                    kind: ToolPreviewKind::Muted,
                    max_lines: 6,
                });
            }
        }
    }
    ToolCallPreview {
        tool,
        detail,
        detail_muted,
        blocks,
    }
}

fn format_tool_approval_call(index: usize, total: usize, call: &Value) -> Vec<String> {
    let preview = describe_tool_approval_call(call);
    let mut out = vec![format!(
        "  [{index}/{total}] {}{}",
        preview.tool, preview.detail
    )];
    for block in preview.blocks {
        push_multiline_preview(&mut out, block.prefix, &block.text, block.max_lines);
    }
    out
}

pub(crate) fn format_tool_approval_batch(
    step: &Value,
    calls: &Value,
    source: Option<&str>,
) -> String {
    let calls_slice = calls.as_array().map(Vec::as_slice).unwrap_or(&[]);
    let total = calls_slice.len();
    let step_label = step
        .as_u64()
        .map(|s| s.to_string())
        .unwrap_or_else(|| step.to_string());
    let mut lines = Vec::new();
    let origin = source
        .filter(|s| !s.trim().is_empty())
        .map(|s| format!(" · {s}"))
        .unwrap_or_default();
    lines.push(format!(
        "[tool approval required{origin} · step {step_label} · {total} tool(s)]"
    ));
    for (idx, call) in calls_slice.iter().enumerate() {
        lines.extend(format_tool_approval_call(idx + 1, total, call));
    }
    lines.join("\n")
}

pub(crate) fn parse_approval_answer(answer: &str) -> Option<bool> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(true),
        "n" | "no" | "" => Some(false),
        _ => None,
    }
}

enum StdinLine {
    Line(String),
    Eof,
    Cancelled,
}

fn read_line_cancellable(cancel: &crate::agent::CancelToken) -> std::io::Result<StdinLine> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let res = std::io::stdin().read_line(&mut line).map(|n| (n, line));
        let _ = tx.send(res);
    });
    loop {
        if cancel.is_cancelled() {
            return Ok(StdinLine::Cancelled);
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(Ok((0, _))) => return Ok(StdinLine::Eof),
            Ok(Ok((_, line))) => return Ok(StdinLine::Line(line)),
            Ok(Err(err)) => return Err(err),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(StdinLine::Eof),
        }
    }
}

fn prompt_approval_yn(call_count: usize, cancel: &crate::agent::CancelToken) -> Result<bool> {
    let stderr = std::io::stderr();
    let mut stderr_lock = stderr.lock();
    let prompt = if call_count <= 1 {
        "Approve tool? [y/N]: ".to_owned()
    } else {
        format!("Approve all {call_count} tool(s)? [y/N]: ")
    };
    write!(stderr_lock, "{prompt}").map_err(ServiceError::storage)?;
    stderr_lock.flush().map_err(ServiceError::storage)?;
    loop {
        match read_line_cancellable(cancel) {
            Ok(StdinLine::Eof | StdinLine::Cancelled) => {
                let _ = writeln!(stderr_lock);
                return Ok(false);
            }
            Ok(StdinLine::Line(line)) => {
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                if let Some(approved) = parse_approval_answer(&line) {
                    return Ok(approved);
                }
                write!(stderr_lock, "Please enter Y or N: ").map_err(ServiceError::storage)?;
                stderr_lock.flush().map_err(ServiceError::storage)?;
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    return Ok(false);
                }
                return Err(ServiceError::storage(err));
            }
        }
    }
}

fn extract_latest_idle_response(
    items: &[crate::rpc::pb::TimelineItem],
    expected_run_id: Option<&str>,
) -> (String, Vec<String>) {
    use crate::rpc::pb;
    let mut final_response = String::new();
    let mut files_changed = Vec::new();
    let mut matched_run_id: Option<&str> = expected_run_id.filter(|r| !r.is_empty());
    for item in items.iter().rev() {
        if let Some(expected) = matched_run_id {
            if item.run_id.as_deref().is_some_and(|rid| rid != expected) {
                continue;
            }
        }
        match item.body.as_ref() {
            Some(pb::timeline_item::Body::AssistantMessage(a)) => {
                if matched_run_id.is_none() {
                    matched_run_id = item.run_id.as_deref().filter(|rid| !rid.is_empty());
                }
                if files_changed.is_empty() && !a.files_changed.is_empty() {
                    files_changed = a.files_changed.clone();
                }
                let text = a
                    .parts
                    .iter()
                    .filter_map(|p| match p.kind.as_ref() {
                        Some(pb::content_part::Kind::Text(t)) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    final_response = text;
                    break;
                }
            }
            Some(pb::timeline_item::Body::UserMessage(u))
                if !u.steered && (!files_changed.is_empty() || matched_run_id.is_some()) =>
            {
                break;
            }
            _ => {}
        }
    }
    (final_response, files_changed)
}

fn follow_agent(client: &Client, id: &str, json: bool, quiet: bool) -> Result<()> {
    follow_agent_from(client, id, 0, None, json, quiet)
}

fn follow_agent_from(
    client: &Client,
    id: &str,
    after_seq: i64,
    expected_run_id: Option<&str>,
    json: bool,
    quiet: bool,
) -> Result<()> {
    use crate::rpc::pb;
    use futures_util::StreamExt;

    let cancel = crate::agent::CancelToken::new();
    let c = cancel.clone();
    let _ = ctrlc::set_handler(move || c.cancel());

    client.runtime.block_on(async {
        let mut stream = client
            .rpc
            .subscribe_session(pb::SubscribeSessionRequest {
                session_id: id.to_owned(),
                start_from: Some(pb::subscribe_session_request::StartFrom::AfterSeq(
                    after_seq,
                )),
                include_ephemeral: true,
                run_id: expected_run_id.map(str::to_owned),
            })
            .await?;

        let mut cancelled = false;
        let mut locally_resolved = std::collections::HashSet::new();
        let mut final_response = String::new();
        let mut streamed_step: Option<u32> = None;
        let mut streamed_text = String::new();
        let mut files_changed = Vec::<String>::new();
        let mut terminal_run: Option<pb::RunStatusChanged> = None;

        // For session-wide follow (`expected_run_id == None`), inspect the timeline and return
        // immediately if the session is already idle. For run-scoped follow (`Some(run_id)`),
        // `SubscribeSession` backfills committed items and the persisted terminal `RunChanged`
        // (including `state`, `error`, and `finish_reason`), so always drain the stream.
        let already_idle = if expected_run_id.is_none() {
            client
                .rpc
                .session()
                .get_session(pb::SessionRef { id: id.to_owned() })
                .await
                .is_ok_and(|s| {
                    s.status != pb::SessionStatus::Running as i32
                        && s.status != pb::SessionStatus::WaitingInteraction as i32
                })
        } else {
            false
        };
        if already_idle {
            if let Ok(page) = client
                .rpc
                .session()
                .get_timeline(pb::GetTimelineRequest {
                    session_id: id.to_owned(),
                    before_seq: None,
                    after_seq: (after_seq > 0).then_some(after_seq),
                    limit: 20,
                })
                .await
            {
                let (resp_text, changed) =
                    extract_latest_idle_response(&page.items, expected_run_id);
                final_response = resp_text;
                files_changed = changed;
            }
        }

        if !already_idle {
            loop {
                let next_ev = tokio::select! {
                _ = cancel.cancelled(), if !cancelled => {
                    let _ = client.rpc.session().cancel_run(pb::CancelRunRequest {
                        session_id: id.to_owned(),
                        run_id: None,
                    }).await;
                    cancelled = true;
                    continue;
                }
                item = stream.next() => item,
            };
            let Some(item) = next_ev else {
                break;
            };
            let ev = item?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&ev).map_err(ServiceError::storage)?
                );
            }
            match ev.payload {
                Some(pb::session_event::Payload::InteractionRequested(ix)) => {
                    if quiet || json || !std::io::stdin().is_terminal() {
                        let _ = client
                            .rpc
                            .session()
                            .cancel_run(pb::CancelRunRequest {
                                session_id: id.to_owned(),
                                run_id: None,
                            })
                            .await;
                        return Err(ServiceError::invalid(
                            "interaction requires an interactive terminal; run interactively or pass --yolo to auto-execute tools",
                        ));
                    }
                    match ix.prompt {
                        Some(pb::interaction::Prompt::ToolApproval(prompt)) => {
                            let calls_json: Vec<Value> = prompt
                                .calls
                                .iter()
                                .map(|c| {
                                    json!({
                                        "tool": c.tool_name,
                                        "args": serde_json::from_str::<Value>(&c.args_json)
                                            .unwrap_or(json!({})),
                                    })
                                })
                                .collect();
                            let call_count = calls_json.len();
                            let preview = format_tool_approval_batch(
                                &json!(0),
                                &Value::Array(calls_json),
                                prompt.source_label.as_deref(),
                            );
                            eprintln!("\n{preview}");
                            let approved = prompt_approval_yn(call_count, &cancel)?;
                            if cancel.is_cancelled() {
                                if !cancelled {
                                    let _ = client
                                        .rpc
                                        .session()
                                        .cancel_run(pb::CancelRunRequest {
                                            session_id: id.to_owned(),
                                            run_id: None,
                                        })
                                        .await;
                                    cancelled = true;
                                }
                                continue;
                            }
                            client
                                .rpc
                                .interaction()
                                .respond(pb::RespondInteractionRequest {
                                    interaction_id: ix.id.clone(),
                                    actor: Some(pb::InputOrigin {
                                        channel_id: "cli:local".into(),
                                        actor_id: "owner".into(),
                                        actor_name: "Owner".into(),
                                        external_message_id: None,
                                    }),
                                    decision: Some(
                                        pb::respond_interaction_request::Decision::ToolApproval(
                                            pb::ToolApprovalDecision {
                                                action: if approved {
                                                    pb::ApprovalAction::AllowOnce as i32
                                                } else {
                                                    pb::ApprovalAction::Deny as i32
                                                },
                                                ..Default::default()
                                            },
                                        ),
                                    ),
                                })
                                .await?;
                            locally_resolved.insert(ix.id);
                            eprintln!(
                                "{}",
                                if approved {
                                    format!("[approved {call_count} tool(s)]")
                                } else {
                                    format!("[rejected {call_count} tool(s)]")
                                }
                            );
                        }
                        Some(pb::interaction::Prompt::UserQuestion(prompt)) => {
                            eprintln!("\n[question] {}", prompt.question);
                            for (idx, opt) in prompt.options.iter().enumerate() {
                                if opt.description.is_empty() {
                                    eprintln!("  {}. {}", idx + 1, opt.label);
                                } else {
                                    eprintln!("  {}. {} — {}", idx + 1, opt.label, opt.description);
                                }
                            }
                            eprint!("Answer: ");
                            let _ = std::io::stderr().flush();
                            let answer = match read_line_cancellable(&cancel).map_err(ServiceError::storage)? {
                                StdinLine::Line(line) => line.trim().to_owned(),
                                StdinLine::Eof | StdinLine::Cancelled => String::new(),
                            };
                            let (selected_option_ids, free_text) = if let Some(opt) = answer
                                .parse::<usize>()
                                .ok()
                                .and_then(|n| n.checked_sub(1))
                                .and_then(|i| prompt.options.get(i))
                            {
                                (vec![opt.id.clone()], None)
                            } else {
                                (Vec::new(), (!answer.is_empty()).then_some(answer))
                            };
                            client
                                .rpc
                                .interaction()
                                .respond(pb::RespondInteractionRequest {
                                    interaction_id: ix.id.clone(),
                                    actor: Some(pb::InputOrigin {
                                        channel_id: "cli:local".into(),
                                        actor_id: "owner".into(),
                                        actor_name: "Owner".into(),
                                        external_message_id: None,
                                    }),
                                    decision: Some(
                                        pb::respond_interaction_request::Decision::UserQuestion(
                                            pb::UserQuestionAnswer {
                                                selected_option_ids,
                                                free_text,
                                            },
                                        ),
                                    ),
                                })
                                .await?;
                            locally_resolved.insert(ix.id);
                        }
                        _ => {}
                    }
                }
                Some(pb::session_event::Payload::InteractionResolved(ix)) if !quiet && !json => {
                    if !locally_resolved.remove(&ix.id) {
                        eprintln!("\n[interaction {} resolved]", ix.id);
                    }
                }
                Some(pb::session_event::Payload::ToolStarted(t)) if !quiet && !json => {
                    if t.parent_call_id.is_some() {
                        let args: serde_json::Value =
                            serde_json::from_str(&t.args_json).unwrap_or(serde_json::Value::Null);
                        let target = args
                            .get("path")
                            .or_else(|| args.get("command"))
                            .or_else(|| args.get("pattern"))
                            .or_else(|| args.get("url"))
                            .or_else(|| args.get("name"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if target.is_empty() {
                            eprintln!("  ├─ [{}]", t.tool_name);
                        } else {
                            let brief: String = target.chars().take(60).collect();
                            eprintln!("  ├─ [{}] {}", t.tool_name, brief);
                        }
                    } else {
                        eprintln!("\n[{}]", t.tool_name);
                    }
                }
                Some(pb::session_event::Payload::ToolFinished(t))
                    if !quiet && !json && t.parent_call_id.is_some() && !t.ok =>
                {
                    let summary = t
                        .summary
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("failed");
                    eprintln!("  │  ✗ {summary} ({}ms)", t.elapsed_ms);
                }
                Some(pb::session_event::Payload::SubagentStatus(s)) if !quiet && !json => {
                    match pb::SubagentPhase::try_from(s.phase) {
                        Ok(pb::SubagentPhase::Started) => {
                            eprintln!(
                                "\n[spawn_agent: {}] {} · {}",
                                s.label, s.mode, s.resolved_model
                            );
                        }
                        Ok(pb::SubagentPhase::Fallback) => {
                            let reason = s.detail.as_deref().unwrap_or("");
                            eprintln!(
                                "\n[spawn_agent: {}] fallback→parent ({}) {}",
                                s.label, s.resolved_model, reason
                            );
                        }
                        _ => {}
                    }
                }
                Some(pb::session_event::Payload::ItemAdded(item)) => {
                    if item.seq > 0 && item.seq <= after_seq {
                        continue;
                    }
                    if let Some(expected) = expected_run_id {
                        if item.run_id.as_deref().is_some_and(|rid| rid != expected) {
                            continue;
                        }
                    }
                    if let Some(pb::timeline_item::Body::AssistantMessage(a)) = item.body {
                        let text: String = a
                            .parts
                            .into_iter()
                            .filter_map(|p| match p.kind {
                                Some(pb::content_part::Kind::Text(t)) => Some(t),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !text.is_empty() {
                            final_response = text;
                        }
                        if !a.files_changed.is_empty() {
                            files_changed = a.files_changed;
                        }
                    }
                }
                Some(pb::session_event::Payload::TextDelta(d)) => {
                    if let Some(expected) = expected_run_id {
                        if !d.run_id.is_empty() && d.run_id != expected {
                            continue;
                        }
                    }
                    if streamed_step != Some(d.step) {
                        streamed_step = Some(d.step);
                        streamed_text.clear();
                    }
                    streamed_text.push_str(&d.text);
                }
                Some(pb::session_event::Payload::RunChanged(r)) => {
                    if let Some(expected) = expected_run_id {
                        if !r.run_id.is_empty() && r.run_id != expected {
                            continue;
                        }
                    }
                    let is_terminal = matches!(
                        pb::RunState::try_from(r.state),
                        Ok(pb::RunState::Completed)
                            | Ok(pb::RunState::MaxSteps)
                            | Ok(pb::RunState::Cancelled)
                            | Ok(pb::RunState::Failed)
                            | Ok(pb::RunState::Interrupted)
                    );
                    if is_terminal {
                        terminal_run = Some(r);
                        break;
                    }
                }
                _ => {}
            }
            }
        }

        if final_response.is_empty() && !streamed_text.is_empty() {
            final_response = streamed_text;
        }
        let finish_reason = terminal_run.as_ref().and_then(|r| r.finish_reason.clone());
        let (state_str, err_detail) = match terminal_run {
            Some(r) => {
                let s = crate::core::model::run_state_str(r.state).to_string();
                let e = r.error.map(|d| d.message);
                (s, e)
            }
            None => {
                let ses = client
                    .rpc
                    .session()
                    .get_session(pb::SessionRef { id: id.to_owned() })
                    .await?;
                let s = if ses.status == pb::SessionStatus::Error as i32 {
                    "failed".to_string()
                } else {
                    "completed".to_string()
                };
                (s, None)
            }
        };
        if let Some(reason) = finish_reason.as_deref() {
            match reason {
                "length" => eprintln!("warning: response truncated (finish_reason=length)"),
                "content_filter" => {
                    eprintln!(
                        "warning: response stopped by content filter (finish_reason=content_filter)"
                    )
                }
                _ => {}
            }
        }
        let job = json!({
            "id": id,
            "conversation_id": id,
            "state": state_str,
            "finish_reason": finish_reason,
            "result": {
                "final_response": final_response,
                "files_changed": files_changed,
            },
            "error": err_detail,
        });
        if json {
            println!("{}", json!({"event": "result", "job": job}));
        } else if !final_response.is_empty() {
            println!("{final_response}");
        }
        if state_str != "completed" {
            let detail = err_detail.unwrap_or_else(|| "no details".into());
            return Err(ServiceError::new(
                ErrorCode::Internal,
                "agent",
                format!("agent ended as {state_str}: {detail}"),
            ));
        }
        Ok(())
    })
}
fn session_is_temporary(session: &crate::rpc::pb::ProviderSession) -> Option<bool> {
    match crate::rpc::pb::ProviderSessionMode::try_from(session.mode).ok()? {
        crate::rpc::pb::ProviderSessionMode::Temporary => Some(true),
        crate::rpc::pb::ProviderSessionMode::Chat => Some(false),
        crate::rpc::pb::ProviderSessionMode::Unspecified => None,
    }
}
fn image_command(args: &[String]) -> Result<()> {
    let mut o = PromptOptions::parse(args)?;
    o.load_saved_policy(&root());
    let client = Client::connect()?;
    o.resolve_account(&client)?;
    o.resolve_chat_temporary(&root(), |sid| client.get_session(sid));
    let cli_temp_override = o.overrides.contains("temporary");
    let mut prepared = crate::input::prepare(&o.words.join(" "), &o.workspace, &o.files)?;
    for warning in &prepared.warnings {
        eprintln!("warning: {warning}");
    }
    let remote_slots: Vec<crate::input::AttachmentSource> = prepared
        .attachments
        .iter()
        .filter(|a| a.is_remote())
        .cloned()
        .collect();
    let policy = o.effective_policy();
    let uploaded = client.upload_attachments(&o.account, prepared.attachments, &policy)?;
    crate::input::resolve_slot_markers(&mut prepared.text, &remote_slots, &uploaded.renamed_slots);
    let mut r = TurnRequest::text(prepared.text);
    r.account_id = o.account;
    r.model = o.model;
    r.thinking = o.thinking;
    r.mode = SessionMode::from_temporary(o.temporary);
    r.session_id = o.session;
    r.retention = SessionRetention::for_turn(o.keep);
    r.timeout_secs = o.timeout;
    r.generate_image = true;
    r.artifacts = uploaded.artifact_ids;
    let id = client
        .submit(&r)
        .map_err(|err| with_temporary_unsupported_hint(err, o.temporary, cli_temp_override))?;
    eprintln!("run: {id}");
    let cancel = crate::agent::CancelToken::new();
    let c = cancel.clone();
    let _ = ctrlc::set_handler(move || c.cancel());
    let result = client
        .wait(&id, &cancel)
        .map_err(|err| with_temporary_unsupported_hint(err, o.temporary, cli_temp_override))?;
    print_json(&result);
    Ok(())
}

const SESSION_HELP: &str = r#"vxc session COMMAND [ARGS]   (also: vxc sessions)

Manage VolvoxCore conversation & agent sessions:
  list [--workspace ID] [--all]            list saved sessions
  show <ID>                                inspect session metadata
  follow <ID> [--json]                     stream live session events and approvals
  steer <ID> <MESSAGE...>                  send steering input to an active session
  log <ID>                                 print session event log
  cancel <ID>                              cancel the active run in a session
  remove <ID>                              delete a session (alias: delete)"#;

fn session_command(args: &[String]) -> Result<()> {
    use crate::rpc::pb;
    if wants_help(args) {
        println!("{SESSION_HELP}");
        return Ok(());
    }
    let action = args.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => {
            let mut workspace_id = None;
            let mut include_archived = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--workspace" => {
                        i += 1;
                        let ws = args
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--workspace requires an ID"))?;
                        workspace_id = Some(identifier(ws)?.to_owned());
                    }
                    "--all" | "--archived" => include_archived = true,
                    other => {
                        return Err(ServiceError::invalid(format!(
                            "unexpected option '{other}'; expected session list [--workspace ID] [--all]"
                        )));
                    }
                }
                i += 1;
            }
            let client = Client::connect()?;
            let sessions = client
                .runtime
                .block_on(client.rpc.session().list_sessions(pb::ListSessionsRequest {
                    workspace_id,
                    include_archived,
                    limit: 50,
                    cursor: None,
                }))?
                .sessions;
            print_json(&json!(sessions));
            Ok(())
        }
        "follow" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("session follow <ID> [--json]"))?,
            )?;
            let mut as_json = false;
            for opt in &args[2..] {
                if opt == "--json" {
                    as_json = true;
                } else {
                    return Err(ServiceError::invalid(format!(
                        "unexpected option '{opt}'; expected session follow <ID> [--json]"
                    )));
                }
            }
            let client = Client::connect()?;
            follow_agent(&client, id, false, as_json)
        }
        "show" | "remove" | "delete" | "cancel" | "log" | "steer" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid(format!("session {action} <ID>")))?,
            )?;
            let client = Client::connect()?;
            let value = match action {
                "show" => json!(client.runtime.block_on(
                    client
                        .rpc
                        .session()
                        .get_session(pb::SessionRef { id: id.into() })
                )?),
                "remove" | "delete" => {
                    client.runtime.block_on(
                        client
                            .rpc
                            .session()
                            .delete_session(pb::SessionRef { id: id.into() }),
                    )?;
                    json!({"deleted": true, "session_id": id})
                }
                "cancel" => {
                    client.runtime.block_on(client.rpc.session().cancel_run(
                        pb::CancelRunRequest {
                            session_id: id.into(),
                            run_id: None,
                        },
                    ))?;
                    json!({"cancel_requested": true, "session_id": id})
                }
                "log" => json!(client.events(id, 0)?),
                "steer" => {
                    if args.len() < 3 {
                        return Err(ServiceError::invalid("session steer <ID> <MESSAGE...>"));
                    }
                    let ses = client.runtime.block_on(
                        client
                            .rpc
                            .session()
                            .get_session(pb::SessionRef { id: id.into() }),
                    )?;
                    let ws = client
                        .runtime
                        .block_on(client.rpc.workspace().get_workspace(pb::WorkspaceRef {
                            id: ses.workspace_id,
                        }))?;
                    let root_dir =
                        ws.root_path
                            .as_deref()
                            .map(PathBuf::from)
                            .unwrap_or_else(|| {
                                std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
                            });
                    let account = ses
                        .model
                        .as_ref()
                        .map(|m| m.account_id.clone())
                        .filter(|a| !a.is_empty())
                        .unwrap_or_else(default_account);
                    let policy = ses
                        .policy_override
                        .as_ref()
                        .or(ws.policy_override.as_ref())
                        .map(crate::agent::sandbox::ExecutionPolicy::from_proto)
                        .unwrap_or_else(crate::agent::sandbox::ExecutionPolicy::default_coding);
                    let mut prepared = crate::input::prepare(&args[2..].join(" "), &root_dir, &[])?;
                    for warning in &prepared.warnings {
                        eprintln!("warning: {warning}");
                    }
                    let remote_slots: Vec<crate::input::AttachmentSource> = prepared
                        .attachments
                        .iter()
                        .filter(|a| a.is_remote())
                        .cloned()
                        .collect();
                    let uploaded =
                        client.upload_attachments(&account, prepared.attachments, &policy)?;
                    crate::input::resolve_slot_markers(
                        &mut prepared.text,
                        &remote_slots,
                        &uploaded.renamed_slots,
                    );
                    let mut parts = vec![pb::ContentPart {
                        kind: Some(pb::content_part::Kind::Text(prepared.text)),
                    }];
                    for art_id in uploaded.artifact_ids {
                        parts.push(pb::ContentPart {
                            kind: Some(pb::content_part::Kind::Artifact(pb::ArtifactPart {
                                artifact_id: art_id,
                                name: String::new(),
                                mime: String::new(),
                                size: 0,
                            })),
                        });
                    }
                    let resp = client.runtime.block_on(client.rpc.session().send_input(
                        pb::SendInputRequest {
                            session_id: id.into(),
                            idempotency_key: crate::domain::id("cli"),
                            origin: Some(pb::InputOrigin {
                                channel_id: "cli:local".into(),
                                actor_id: "owner".into(),
                                actor_name: "Owner".into(),
                                external_message_id: None,
                            }),
                            parts,
                            busy_policy: pb::BusyPolicy::Steer as i32,
                            model_override: None,
                        },
                    ))?;
                    json!(resp)
                }
                _ => unreachable!(),
            };
            print_json(&value);
            Ok(())
        }
        _ => Err(ServiceError::invalid(
            "session list|show|follow|steer|log|cancel|remove",
        )),
    }
}

const RUN_HELP: &str = r#"vxc run COMMAND [ARGS]   (also: vxc runs)

Inspect low-level provider runs and live web provider tabs:
  list                                     list recent provider runs
  show <RUN_ID>                            inspect a provider run
  log <RUN_ID>                             print run event stream
  cancel <RUN_ID>                          cancel an active provider run
  tabs                                     list open provider web tab sessions
  tab <TAB_SESSION_ID>                     inspect a provider web tab session
  close <TAB_SESSION_ID>                   close an owned provider web tab session
  media <TAB_SESSION_ID>                   recover generated media artifacts from a tab"#;

fn run_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{RUN_HELP}");
        return Ok(());
    }
    let action = args.first().map(String::as_str).unwrap_or("list");
    let value = match action {
        "list" => {
            let client = Client::connect()?;
            client.request("GET", "/api/turns", None)?
        }
        "tabs" => {
            let client = Client::connect()?;
            client.request("GET", "/api/provider-sessions", None)?
        }
        "show" | "log" | "cancel" | "tab" | "close" | "media" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid(format!("run {action} <ID>")))?,
            )?;
            let client = Client::connect()?;
            match action {
                "show" => client.request("GET", &format!("/api/turns/{id}"), None)?,
                "log" => json!(client.events(id, 0)?),
                "cancel" => {
                    client.request("POST", &format!("/api/turns/{id}/cancel"), Some(&json!({})))?
                }
                "tab" => client.request("GET", &format!("/api/provider-sessions/{id}"), None)?,
                "close" | "media" => client.request(
                    "POST",
                    &format!("/api/provider-sessions/{id}/{action}"),
                    Some(&json!({})),
                )?,
                _ => unreachable!(),
            }
        }
        _ => {
            return Err(ServiceError::invalid(
                "run list|show|log|cancel|tabs|tab|close|media",
            ));
        }
    };
    print_json(&value);
    Ok(())
}
fn find_account_in_list<'a>(
    accounts: &'a [Value],
    query: &str,
    provider_filter: Option<&str>,
) -> Option<&'a Value> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let filtered: Vec<&Value> = accounts
        .iter()
        .filter(|a| provider_filter.is_none_or(|pid| a["provider"].as_str() == Some(pid)))
        .collect();
    filtered
        .iter()
        .copied()
        .find(|a| a["id"].as_str() == Some(q))
        .or_else(|| {
            filtered.iter().copied().find(|a| {
                a["identity"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(q))
            })
        })
        .or_else(|| {
            filtered.iter().copied().find(|a| {
                a["label"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case(q))
            })
        })
        .or_else(|| {
            let prefix_matches: Vec<&Value> = filtered
                .iter()
                .copied()
                .filter(|a| {
                    a["identity"]
                        .as_str()
                        .and_then(|e| e.split('@').next())
                        .is_some_and(|local| local.eq_ignore_ascii_case(q))
                })
                .collect();
            (prefix_matches.len() == 1).then(|| prefix_matches[0])
        })
}

fn resolve_account_from_status(
    client: &Client,
    status: &Value,
    target: Option<&str>,
    explicit_provider: Option<&str>,
) -> Result<String> {
    let accounts = status["accounts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let providers = status["providers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Some(t) = target {
        if let Some(acct) = find_account_in_list(accounts, t, explicit_provider) {
            if let Some(id) = acct["id"].as_str().filter(|s| !s.is_empty()) {
                return Ok(id.to_owned());
            }
        }
        if explicit_provider.is_none() && providers.iter().any(|p| p["id"].as_str() == Some(t)) {
            let ensured = client.request(
                "POST",
                &format!("/api/providers/{t}/ensure-account"),
                Some(&json!({})),
            )?;
            if let Some(id) = ensured["id"].as_str().filter(|s| !s.is_empty()) {
                return Ok(id.to_owned());
            }
        }
        return Err(ServiceError::new(
            ErrorCode::NotFound,
            "account",
            format!(
                "no account or provider matching '{t}'. Run `vxc account list` or `vxc provider list`."
            ),
        ));
    }
    if let Some(pid) = explicit_provider {
        let ensured = client.request(
            "POST",
            &format!("/api/providers/{pid}/ensure-account"),
            Some(&json!({})),
        )?;
        if let Some(id) = ensured["id"].as_str().filter(|s| !s.is_empty()) {
            return Ok(id.to_owned());
        }
    }
    if let Some(aid) = status["active_account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        return Ok(aid.to_owned());
    }
    let ensured = client.request(
        "POST",
        &format!("/api/providers/{}/ensure-account", default_provider()),
        Some(&json!({})),
    )?;
    Ok(ensured["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(default_account))
}

fn wait_for_account_login(client: &Client, account_id: &str) -> Result<()> {
    client.request(
        "POST",
        &format!("/api/accounts/{account_id}/login"),
        Some(&json!({})),
    )?;
    eprintln!("Complete sign-in in the browser for account '{account_id}'. Waiting for verification and models; Ctrl+C cancels.");
    let cancel = crate::agent::CancelToken::new();
    let signal = cancel.clone();
    let _ = ctrlc::set_handler(move || signal.cancel());
    let deadline = std::time::Instant::now() + Duration::from_secs(11 * 60);
    poll_until(Duration::from_millis(250), Some(&cancel), || {
        if cancel.is_cancelled() || std::time::Instant::now() >= deadline {
            return Err(ServiceError::new(
                ErrorCode::Cancelled,
                "login",
                "login wait stopped; use /account login or `vxc account login` to try again",
            ));
        }
        let status = client.request("GET", "/api/status", None)?;
        let acct = status["accounts"].as_array().and_then(|accounts| {
            accounts
                .iter()
                .find(|a| a["id"].as_str() == Some(account_id))
        });
        let login = acct.map(|a| &a["login"]);
        match login.and_then(|value| value["state"].as_str()) {
            Some("ready") => {
                let display = acct
                    .and_then(|a| {
                        a["identity"]
                            .as_str()
                            .or_else(|| a["label"].as_str())
                            .or_else(|| a["id"].as_str())
                    })
                    .unwrap_or(account_id);
                eprintln!("Signed in ({account_id}): {display}. Model choices are ready.");
                return Ok(std::ops::ControlFlow::Break(()));
            }
            Some("failed" | "timed_out") => {
                return Err(ServiceError::invalid(
                    login
                        .and_then(|value| value["error"].as_str())
                        .unwrap_or("login did not complete; run /model refresh after signing in"),
                ))
            }
            _ => {}
        }
        Ok(std::ops::ControlFlow::Continue(()))
    })
}

fn parse_provider_target_args(
    args: &[String],
    usage: &str,
) -> Result<(Option<String>, Option<String>)> {
    let mut target: Option<String> = None;
    let mut provider: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--provider" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing provider ID"))?;
                provider = Some(identifier(raw)?.to_owned());
            }
            s if s.starts_with('-') => {
                return Err(ServiceError::invalid(format!(
                    "unexpected option {s}; expected {usage}"
                )))
            }
            pos => {
                if target.is_some() {
                    return Err(ServiceError::invalid(usage));
                }
                target = Some(account_query(pos)?.to_owned());
            }
        }
    }
    Ok((target, provider))
}

fn parse_attach_args(args: &[String]) -> Result<(Option<String>, Option<String>, u16)> {
    let mut positionals: Vec<&str> = Vec::new();
    let mut provider: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--provider" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing provider ID"))?;
                provider = Some(identifier(raw)?.to_owned());
            }
            s if s.starts_with('-') => {
                return Err(ServiceError::invalid(format!(
                    "unexpected option {s}; expected account attach [TARGET] [--provider ID] PORT"
                )))
            }
            pos => positionals.push(pos),
        }
    }
    let (target, port_raw) = match positionals.as_slice() {
        [port_raw] => (None, *port_raw),
        [target, port_raw] => (Some(account_query(target)?.to_owned()), *port_raw),
        _ => {
            return Err(ServiceError::invalid(
                "account attach [TARGET] [--provider ID] PORT",
            ))
        }
    };
    let port = port_raw
        .parse::<u16>()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| ServiceError::invalid("port must be 1..65535"))?;
    Ok((target, provider, port))
}

fn parse_login_args(args: &[String]) -> Result<(Option<String>, Option<String>)> {
    parse_provider_target_args(args, "account login [TARGET] [--provider ID]")
}

const ACCOUNT_HELP: &str = r#"vxc account COMMAND [ARGS]   (also: vxc accounts)

Account management:
  list                                     list configured accounts and states
  add PROVIDER [--id ID] [--label LABEL]   register an API or web provider account
  rename TARGET LABEL|--clear              set or clear an account label
  remove ID                                delete an account (and its managed profile)
  use TARGET                               set the active default account

Web account session & view:
  login [TARGET] [--provider ID]           sign in to a web account's browser profile
  view [TARGET] [--provider ID]            open the account's browser view (e.g. for CAPTCHA)
  hide [TARGET] [--provider ID]            hide the account's browser view to background
  refresh [TARGET] [--provider ID]         verify sign-in and refresh model choices
  status [TARGET] [--provider ID]          inspect the account's browser session status
  attach [TARGET] [--provider ID] PORT     attach an external Chrome CDP port
  detach [TARGET] [--provider ID]          detach an external Chrome CDP port
  pause TARGET                             pause a web account"#;

fn account_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{ACCOUNT_HELP}");
        return Ok(());
    }
    let action = args.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => {
            if args.len() > 1 {
                return Err(ServiceError::invalid("usage: vxc account list"));
            }
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let summary: Vec<Value> = status["accounts"]
                .as_array()
                .map(|accounts| {
                    accounts
                        .iter()
                        .map(|a| {
                            json!({
                                "id": a["id"],
                                "provider": a["provider"],
                                "state": a["state"],
                                "identity": a["identity"],
                                "label": a["label"],
                                "active": a["active"],
                                "browser": a["browser"],
                                "browser_active": a["browser_active"],
                                "api_key_env": a["api_key_env"],
                                "user_field": a["user_field"],
                                "header_names": a["header_names"],
                                "credentials_configured": a["credentials_configured"],
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            print_json(&summary);
        }
        "status" => {
            let (target, provider) =
                parse_provider_target_args(&args[1..], "account status [TARGET] [--provider ID]")?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            print_json(&client.request(
                "GET",
                &format!("/api/accounts/{account_id}/session"),
                None,
            )?);
        }
        "add" => {
            let req = parse_accounts_add_args(&args[1..])?;
            let client = Client::connect()?;
            let acct = client.upsert_account(req)?;
            print_json(&acct);
        }
        "rename" => {
            let target =
                account_query(args.get(1).ok_or_else(|| {
                    ServiceError::invalid("account rename TARGET LABEL|--clear")
                })?)?;
            let rest = args.get(2..).unwrap_or(&[]);
            if rest.is_empty() {
                return Err(ServiceError::invalid("account rename TARGET LABEL|--clear"));
            }
            let label = if rest.len() == 1 && rest[0] == "--clear" {
                String::new()
            } else {
                rest.join(" ").trim().to_owned()
            };
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let accounts = status["accounts"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let acct = find_account_in_list(accounts, target, None).ok_or_else(|| {
                ServiceError::new(
                    ErrorCode::NotFound,
                    "account",
                    format!("no account matching '{target}'"),
                )
            })?;
            let account_id = acct["id"]
                .as_str()
                .ok_or_else(|| ServiceError::invalid("account missing id"))?
                .to_owned();
            let provider = acct["provider"]
                .as_str()
                .ok_or_else(|| ServiceError::invalid("account missing provider"))?
                .to_owned();
            let updated = client.upsert_account(crate::rpc::pb::UpsertAccountRequest {
                id: Some(account_id),
                provider,
                label: Some(label),
                identity: None,
                credentials: None,
                set_active: false,
            })?;
            print_json(&updated);
        }
        "remove" | "delete" => {
            let id = account_query(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("account remove ID"))?,
            )?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("account remove ID"));
            }
            let client = Client::connect()?;
            client.delete_account(id)?;
            print_json(&json!({"deleted": true, "account_id": id}));
        }
        "use" => {
            let target = account_query(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("account use TARGET"))?,
            )?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("account use TARGET"));
            }
            let client = Client::connect()?;
            print_json(&client.request(
                "POST",
                "/api/accounts/active",
                Some(&json!({"account_id": target})),
            )?);
        }
        "login" => {
            let (target, provider) = parse_login_args(&args[1..])?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            wait_for_account_login(&client, &account_id)?;
        }
        "attach" => {
            let (target, provider, port) = parse_attach_args(&args[1..])?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            print_json(&client.request(
                "POST",
                &format!("/api/accounts/{account_id}/attach"),
                Some(&json!({"port": port})),
            )?);
        }
        "detach" => {
            let (target, provider) =
                parse_provider_target_args(&args[1..], "account detach [TARGET] [--provider ID]")?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            print_json(&client.request(
                "POST",
                &format!("/api/accounts/{account_id}/detach"),
                Some(&json!({})),
            )?);
        }
        "refresh" => {
            let (target, provider) =
                parse_provider_target_args(&args[1..], "account refresh [TARGET] [--provider ID]")?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            print_json(&client.request(
                "POST",
                &format!("/api/accounts/{account_id}/refresh"),
                Some(&json!({})),
            )?);
        }
        "pause" => {
            let raw = account_query(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("account pause TARGET"))?,
            )?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("account pause TARGET"));
            }
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let accounts = status["accounts"]
                .as_array()
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let id = find_account_in_list(accounts, raw, None)
                .and_then(|a| a["id"].as_str())
                .unwrap_or(raw);
            print_json(&client.request(
                "POST",
                &format!("/api/accounts/{id}/pause"),
                Some(&json!({})),
            )?);
        }
        "view" | "hide" => {
            let (target, provider) = parse_provider_target_args(
                &args[1..],
                &format!("account {action} [TARGET] [--provider ID]"),
            )?;
            let client = Client::connect()?;
            let status = client.request("GET", "/api/status", None)?;
            let account_id = resolve_account_from_status(
                &client,
                &status,
                target.as_deref(),
                provider.as_deref(),
            )?;
            print_json(&client.request(
                "POST",
                &format!("/api/accounts/{account_id}/view"),
                Some(&json!({"mode": if action == "hide" { "hidden" } else { "visible" }})),
            )?);
        }
        _ => return Err(ServiceError::invalid(
            "account list|status|add|rename|remove|use|login|view|hide|refresh|attach|detach|pause",
        )),
    }
    Ok(())
}

fn read_api_key_stdin() -> Result<String> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin()
        .take(16 * 1024)
        .read_to_string(&mut buf)
        .map_err(ServiceError::storage)?;
    let trimmed = buf.trim_end_matches(&['\r', '\n'][..]).trim();
    if trimmed.is_empty() {
        return Err(ServiceError::invalid("stdin API key is empty"));
    }
    Ok(trimmed.to_owned())
}

fn parse_header_kv(raw: &str) -> Result<(String, String)> {
    let (k, v) = raw
        .split_once(':')
        .ok_or_else(|| ServiceError::invalid("header must be formatted as 'Name: Value'"))?;
    let name = k.trim();
    let val = v.trim();
    if name.is_empty() {
        return Err(ServiceError::invalid("header name cannot be empty"));
    }
    Ok((name.to_owned(), val.to_owned()))
}

fn parse_accounts_add_args(args: &[String]) -> Result<crate::rpc::pb::UpsertAccountRequest> {
    let mut provider: Option<String> = None;
    let mut id: Option<String> = None;
    let mut label: Option<String> = None;
    let mut identity: Option<String> = None;
    let mut api_key: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut headers: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut user_field: Option<String> = None;
    let mut set_active = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--id" => {
                id = Some(
                    identifier(
                        iter.next()
                            .ok_or_else(|| ServiceError::invalid("missing --id"))?,
                    )?
                    .to_owned(),
                );
            }
            "--label" => {
                label = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --label"))?
                        .clone(),
                );
            }
            "--identity" => {
                identity = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --identity"))?
                        .clone(),
                );
            }
            "--from-env" => {
                let var = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --from-env VAR"))?;
                let val = std::env::var(var)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::invalid(format!(
                            "environment variable '{var}' is not set or empty in current shell"
                        ))
                    })?;
                api_key = Some(val);
            }
            "--api-key-stdin" => {
                api_key = Some(read_api_key_stdin()?);
            }
            "--api-key-env" => {
                api_key_env = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --api-key-env VAR"))?
                        .trim()
                        .to_owned(),
                );
            }
            "--header" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --header 'Name: Value'"))?;
                let (k, v) = parse_header_kv(raw)?;
                headers.insert(k, v);
            }
            "--user-field" => {
                user_field = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --user-field"))?
                        .clone(),
                );
            }
            "--set-active" => set_active = true,
            s if s.starts_with('-') => {
                return Err(ServiceError::invalid(format!("unknown option {s}")));
            }
            pos => {
                if provider.is_some() {
                    return Err(ServiceError::invalid(
                        "account add PROVIDER [--id ID] [--label LABEL] [--from-env VAR | --api-key-stdin | --api-key-env VAR] [--header 'K: V'] [--user-field VAL] [--set-active]",
                    ));
                }
                provider = Some(identifier(pos)?.to_owned());
            }
        }
    }
    let provider = provider.ok_or_else(|| {
        ServiceError::invalid(
            "account add PROVIDER [--id ID] [--label LABEL] [--from-env VAR | --api-key-stdin | --api-key-env VAR] [--header 'K: V'] [--user-field VAL] [--set-active]",
        )
    })?;
    let has_creds =
        api_key.is_some() || api_key_env.is_some() || !headers.is_empty() || user_field.is_some();
    let credentials = has_creds.then_some(crate::rpc::pb::AccountCredentials {
        api_key,
        api_key_env,
        headers,
        user_field,
        clear_api_key: false,
        clear_headers: false,
    });
    Ok(crate::rpc::pb::UpsertAccountRequest {
        id,
        provider,
        label,
        identity,
        credentials,
        set_active,
    })
}

fn parse_auth_mode_flag(raw: &str) -> Result<i32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "optional" | "none" => Ok(crate::rpc::pb::AuthMode::Optional as i32),
        "api_key" | "apikey" | "bearer" => Ok(crate::rpc::pb::AuthMode::ApiKey as i32),
        "browser" => Ok(crate::rpc::pb::AuthMode::Browser as i32),
        _ => Err(ServiceError::invalid(
            "--auth-mode must be optional or api_key",
        )),
    }
}

fn parse_providers_add_args(args: &[String]) -> Result<(String, bool)> {
    let mut path: Option<String> = None;
    let mut do_login = false;
    for arg in args {
        match arg.as_str() {
            "--login" => do_login = true,
            s if s.starts_with('-') => {
                return Err(ServiceError::invalid(format!(
                    "unexpected option {s}; expected provider add DIR_OR_FILE [--login]"
                )))
            }
            pos => {
                if path.is_some() {
                    return Err(ServiceError::invalid("provider add DIR_OR_FILE [--login]"));
                }
                path = Some(pos.to_owned());
            }
        }
    }
    let path = path.ok_or_else(|| ServiceError::invalid("provider add DIR_OR_FILE [--login]"))?;
    Ok((path, do_login))
}

fn parse_api_provider_upsert_args(
    id: String,
    args: &[String],
    existing: Option<&crate::provider::ProviderInfo>,
) -> Result<crate::rpc::pb::UpsertProviderRequest> {
    let mut name: Option<String> = existing.map(|e| e.name.clone());
    let mut preset: Option<String> = existing.and_then(|e| e.preset.clone());
    let mut base_url: Option<String> = existing.and_then(|e| e.endpoint.clone());
    let mut model: Option<String> = existing
        .map(|e| e.default_model.clone())
        .filter(|s| !s.is_empty());
    let mut api_key: Option<String> = None;
    let mut api_key_env: Option<String> = None;
    let mut headers: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut user_field: Option<String> = None;
    let mut max_tokens: Option<u32> = None;
    let mut context_window: Option<u32> = existing.and_then(|e| e.context_window);
    let mut auth_mode: Option<i32> = existing.map(|e| crate::rpc::codec::auth_mode_to(e.auth_mode));
    let mut set_active = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--preset" => {
                preset = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --preset"))?
                        .clone(),
                );
            }
            "--base-url" => {
                base_url = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --base-url"))?
                        .clone(),
                );
            }
            "--model" | "-m" => {
                model = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --model"))?
                        .clone(),
                );
            }
            "--name" => {
                name = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --name"))?
                        .clone(),
                );
            }
            "--from-env" => {
                let var = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --from-env VAR"))?;
                let val = std::env::var(var)
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        ServiceError::invalid(format!(
                            "environment variable '{var}' is not set or empty in current shell"
                        ))
                    })?;
                api_key = Some(val);
            }
            "--api-key-stdin" => {
                api_key = Some(read_api_key_stdin()?);
            }
            "--api-key-env" => {
                api_key_env = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --api-key-env VAR"))?
                        .trim()
                        .to_owned(),
                );
            }
            "--header" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --header 'Name: Value'"))?;
                let (k, v) = parse_header_kv(raw)?;
                headers.insert(k, v);
            }
            "--user-field" => {
                user_field = Some(
                    iter.next()
                        .ok_or_else(|| ServiceError::invalid("missing --user-field"))?
                        .clone(),
                );
            }
            "--max-tokens" => {
                let v: u32 = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --max-tokens"))?
                    .parse()
                    .map_err(|_| ServiceError::invalid("invalid --max-tokens"))?;
                max_tokens = Some(v);
            }
            "--context-window" => {
                let v: u32 = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --context-window"))?
                    .parse()
                    .map_err(|_| ServiceError::invalid("invalid --context-window"))?;
                context_window = Some(v);
            }
            "--auth-mode" => {
                let raw = iter
                    .next()
                    .ok_or_else(|| ServiceError::invalid("missing --auth-mode"))?;
                auth_mode = Some(parse_auth_mode_flag(raw)?);
            }
            "--set-active" => set_active = true,
            s => {
                return Err(ServiceError::invalid(format!("unexpected argument {s}")));
            }
        }
    }
    let preset_lower = preset.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let existing_kind = existing.map(|e| e.kind.as_str());
    let target_kind = match preset_lower.as_deref() {
        Some("anthropic" | "anthropic_api" | "claude") => "anthropic_api",
        Some("gemini" | "gemini_api" | "gemini-api") => "gemini_api",
        Some(_) => "openai_compat",
        None => match existing_kind {
            Some("anthropic_api") => "anthropic_api",
            Some("gemini_api") => "gemini_api",
            _ => "openai_compat",
        },
    };
    let resolved_preset = preset.clone().or_else(|| Some("local".into()));
    let resolved_auth = auth_mode.unwrap_or_else(|| match target_kind {
        "anthropic_api" | "gemini_api" => crate::rpc::pb::AuthMode::ApiKey as i32,
        _ => {
            if let Some(p) = resolved_preset
                .as_deref()
                .and_then(crate::provider::api::openai_compat::presets::preset_defaults)
            {
                crate::rpc::codec::auth_mode_to(p.auth_mode)
            } else {
                crate::rpc::pb::AuthMode::Optional as i32
            }
        }
    });
    let resolved_base_url = base_url.unwrap_or_default();
    let has_creds =
        api_key.is_some() || api_key_env.is_some() || !headers.is_empty() || user_field.is_some();
    let initial_credentials = has_creds.then(|| crate::rpc::pb::AccountCredentials {
        api_key,
        api_key_env: api_key_env.clone(),
        headers,
        user_field,
        clear_api_key: false,
        clear_headers: false,
    });
    let capabilities = existing
        .map(|e| crate::rpc::codec::provider_caps_to(e.capabilities.clone()))
        .unwrap_or_else(|| crate::rpc::pb::ProviderCapabilities {
            streaming: true,
            native_tools: true,
            file_uploads: true,
            vision: true,
            reasoning: true,
            ..Default::default()
        });
    let config = match target_kind {
        "anthropic_api" => crate::rpc::pb::provider_spec::Config::AnthropicApi(
            crate::rpc::pb::AnthropicApiConfig {
                base_url: resolved_base_url,
                auth_mode: resolved_auth,
                default_api_key_env: api_key_env,
                max_tokens,
                context_window,
                ..Default::default()
            },
        ),
        "gemini_api" => {
            crate::rpc::pb::provider_spec::Config::GeminiApi(crate::rpc::pb::GeminiApiConfig {
                base_url: resolved_base_url,
                auth_mode: resolved_auth,
                default_api_key_env: api_key_env,
                max_tokens,
                context_window,
                ..Default::default()
            })
        }
        _ => crate::rpc::pb::provider_spec::Config::OpenaiCompat(
            crate::rpc::pb::OpenAiCompatConfig {
                base_url: resolved_base_url,
                preset: resolved_preset,
                auth_mode: resolved_auth,
                default_api_key_env: api_key_env,
                max_tokens,
                context_window,
                ..Default::default()
            },
        ),
    };
    let spec = crate::rpc::pb::ProviderSpec {
        id: id.clone(),
        name: name.unwrap_or_else(|| id.clone()),
        version: existing
            .map(|e| e.version.clone())
            .unwrap_or_else(|| "v1".into()),
        default_model: model,
        capabilities: Some(capabilities),
        config: Some(config),
    };
    Ok(crate::rpc::pb::UpsertProviderRequest {
        provider: Some(spec),
        ensure_default_account: existing.is_none(),
        initial_credentials,
        set_active,
    })
}

const PROVIDER_HELP: &str = r#"vxc provider COMMAND [ARGS]   (also: vxc providers)

Configure API (OpenAI/Anthropic/Gemini/custom) and web providers:
  list                                     list registered providers
  show <ID>                                inspect a provider configuration
  add <DIR_OR_FILE> [--login]              install or update a web provider manifest
  add <ID> --preset PRESET [OPTIONS]       add an API provider
  edit <ID> [OPTIONS]                      update an API provider (alias: set)
  test <ID> [--account TARGET]             test provider connectivity and models
  remove <ID> [--force]                    delete a provider (alias: delete)"#;

fn provider_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{PROVIDER_HELP}");
        return Ok(());
    }
    let action = args.first().map(String::as_str).unwrap_or("list");
    match action {
        "list" => {
            if args.len() > 1 {
                return Err(ServiceError::invalid("usage: vxc provider list"));
            }
            let client = Client::connect()?;
            print_json(&client.request("GET", "/api/providers", None)?);
        }
        "show" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("provider show ID"))?,
            )?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("provider show ID"));
            }
            let client = Client::connect()?;
            print_json(&client.request("GET", &format!("/api/providers/{id}"), None)?);
        }
        "add" => {
            let first = args.get(1).map(String::as_str).ok_or_else(|| {
                ServiceError::invalid(
                    "provider add DIR_OR_FILE [--login] | provider add ID --preset PRESET [--base-url URL] [--model M] [--from-env VAR | --api-key-stdin | --api-key-env VAR]",
                )
            })?;
            let is_manifest_path = Path::new(first).exists()
                || first.ends_with(".json")
                || first.contains('/')
                || first.contains('\\');
            if is_manifest_path {
                let (path, do_login) = parse_providers_add_args(&args[1..])?;
                let value = read_provider_manifest_for_add(Path::new(&path))?;
                let provider_id = value["id"]
                    .as_str()
                    .ok_or_else(|| ServiceError::invalid("provider manifest missing id"))?
                    .to_owned();
                let client = Client::connect()?;
                let upserted = client.request("POST", "/api/providers", Some(&value))?;
                print_json(&upserted);
                if do_login {
                    let ensured = client.request(
                        "POST",
                        &format!("/api/providers/{provider_id}/ensure-account"),
                        Some(&json!({})),
                    )?;
                    let account_id = ensured["id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| ServiceError::invalid("created account missing id"))?;
                    wait_for_account_login(&client, account_id)?;
                }
            } else {
                let id = identifier(first)?.to_owned();
                let req = parse_api_provider_upsert_args(id, &args[2..], None)?;
                let client = Client::connect()?;
                let info = client.upsert_provider(req)?;
                print_json(&info);
            }
        }
        "edit" | "set" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("provider edit ID [OPTIONS]"))?,
            )?
            .to_owned();
            let client = Client::connect()?;
            let existing = client.get_provider(&id)?;
            if existing.transport != ProviderTransport::Api {
                return Err(ServiceError::invalid(
                    "provider edit currently supports API providers only",
                ));
            }
            let req = parse_api_provider_upsert_args(id, &args[2..], Some(&existing))?;
            let info = client.upsert_provider(req)?;
            print_json(&info);
        }
        "test" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("provider test ID [--account ID]"))?,
            )?
            .to_owned();
            let mut account_id = None;
            let mut iter = args[2..].iter();
            while let Some(arg) = iter.next() {
                match arg.as_str() {
                    "--account" => {
                        account_id = Some(
                            account_query(
                                iter.next()
                                    .ok_or_else(|| ServiceError::invalid("missing --account"))?,
                            )?
                            .to_owned(),
                        );
                    }
                    other => {
                        return Err(ServiceError::invalid(format!("unexpected option {other}")));
                    }
                }
            }
            let client = Client::connect()?;
            let res = client.test_provider(crate::rpc::pb::TestProviderRequest {
                target: Some(crate::rpc::pb::test_provider_request::Target::ProviderId(
                    id,
                )),
                account_id,
            })?;
            print_json(&res);
            if !res.ok {
                return Err(ServiceError::new(
                    ErrorCode::TransportDisconnected,
                    "provider_test",
                    res.detail,
                ));
            }
        }
        "remove" | "delete" => {
            let id = identifier(
                args.get(1)
                    .ok_or_else(|| ServiceError::invalid("provider remove ID [--force]"))?,
            )?;
            let mut force = false;
            for arg in &args[2..] {
                match arg.as_str() {
                    "--force" => force = true,
                    other => {
                        return Err(ServiceError::invalid(format!(
                            "unexpected option {other}; usage: provider remove ID [--force]"
                        )));
                    }
                }
            }
            let client = Client::connect()?;
            client.delete_provider(id, force)?;
            print_json(&json!({"deleted": true, "id": id, "cascade_accounts": force}));
        }
        _ => {
            return Err(ServiceError::invalid(
                "provider list|show ID|add ...|edit ID ...|test ID|remove ID [--force]",
            ))
        }
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
fn resolve_account_from_lists(
    account: &mut String,
    provider: &mut Option<String>,
    provider_name: &mut Option<String>,
    account_overridden: bool,
    provider_overridden: bool,
    active_account_id: Option<&str>,
    accounts: &[Value],
    providers: &[Value],
) -> Result<()> {
    let find_provider_name = |pid: &str| -> Option<String> {
        providers
            .iter()
            .find(|p| p["id"].as_str() == Some(pid))
            .and_then(|p| p["name"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    if !provider_overridden {
        if !account_overridden {
            let chosen = active_account_id
                .and_then(|aid| accounts.iter().find(|a| a["id"].as_str() == Some(aid)))
                .or_else(|| {
                    accounts
                        .iter()
                        .find(|a| a["state"].as_str() == Some("ready"))
                })
                .or_else(|| accounts.first());
            if let Some(chosen) = chosen {
                if let Some(id) = chosen["id"].as_str().filter(|s| !s.is_empty()) {
                    *account = id.to_owned();
                }
                if let Some(found_provider) = chosen["provider"].as_str().filter(|s| !s.is_empty())
                {
                    *provider = Some(found_provider.to_owned());
                    *provider_name = find_provider_name(found_provider);
                }
            } else {
                account.clear();
                *provider = None;
                *provider_name = None;
            }
            return Ok(());
        }
        if let Some(matched) = find_account_in_list(accounts, account, None) {
            if let Some(id) = matched["id"].as_str().filter(|s| !s.is_empty()) {
                *account = id.to_owned();
            }
            if let Some(found_provider) = matched["provider"].as_str().filter(|s| !s.is_empty()) {
                *provider = Some(found_provider.to_owned());
                *provider_name = find_provider_name(found_provider);
            }
            return Ok(());
        }
        if !accounts.is_empty() {
            return Err(ServiceError::new(
                ErrorCode::NotFound,
                "account",
                format!("account '{account}' does not exist. Run `vxc account list`."),
            ));
        }
        return Ok(());
    }
    let requested = provider.clone().unwrap_or_default();
    if !providers.is_empty()
        && !providers
            .iter()
            .any(|p| p["id"].as_str() == Some(requested.as_str()))
    {
        return Err(ServiceError::new(
            ErrorCode::NotFound,
            "provider",
            format!(
                "provider '{requested}' is not registered. Run `vxc provider add <DIR_OR_FILE>` or `vxc provider list`."
            ),
        ));
    }
    if account_overridden {
        let Some(matched) = find_account_in_list(accounts, account, None) else {
            return Err(ServiceError::new(
                ErrorCode::NotFound,
                "account",
                format!("account '{account}' does not exist"),
            ));
        };
        let actual = matched["provider"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::provider::DEFAULT_PROVIDER_ID);
        if actual != requested {
            return Err(ServiceError::invalid(format!(
                "account '{account}' uses provider '{actual}', not '{requested}'"
            )));
        }
        if let Some(id) = matched["id"].as_str().filter(|s| !s.is_empty()) {
            *account = id.to_owned();
        }
        *provider_name = find_provider_name(&requested);
        return Ok(());
    }
    let matching: Vec<&Value> = accounts
        .iter()
        .filter(|a| a["provider"].as_str() == Some(requested.as_str()))
        .collect();
    let chosen = active_account_id
        .and_then(|aid| {
            matching
                .iter()
                .copied()
                .find(|a| a["id"].as_str() == Some(aid))
        })
        .or_else(|| {
            matching
                .iter()
                .copied()
                .find(|a| a["state"].as_str() == Some("ready"))
        })
        .or_else(|| matching.into_iter().next());
    let Some(chosen) = chosen else {
        return Err(ServiceError::new(
            ErrorCode::NotFound,
            "account",
            format!(
                "no account is registered for provider '{requested}'. Run `vxc account login --provider {requested}`."
            ),
        ));
    };
    *account = chosen["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ServiceError::invalid("account entry missing id"))?
        .to_owned();
    *provider_name = find_provider_name(&requested);
    Ok(())
}
fn read_provider_manifest_for_add(path: &Path) -> Result<Value> {
    let manifest_path = if path.is_dir() {
        path.join("provider.json")
    } else {
        path.to_path_buf()
    };
    let mut manifest = crate::provider::ProviderManifest::read_file(&manifest_path)?;
    if manifest.scripts_dir.is_none() {
        if let Some(provider_dir) = crate::domain::canonicalize_clean(&manifest_path)
            .ok()
            .and_then(|p| p.parent().map(Path::to_path_buf))
        {
            let scripts = provider_dir.join("scripts");
            if scripts.is_dir() {
                manifest.scripts_dir = Some(scripts);
            } else if provider_dir.join("driver.js").is_file() {
                manifest.scripts_dir = Some(provider_dir);
            }
        }
    }
    if manifest.scripts.is_empty() {
        if let Some(dir) = &manifest.scripts_dir {
            if let Ok(entries) = fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let file_path = entry.path();
                    if !file_path.is_file() {
                        continue;
                    }
                    let Some(name) = file_path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    if !name.ends_with(".js") {
                        continue;
                    }
                    if let Ok(body) = fs::read_to_string(&file_path) {
                        if body.len() <= 128 * 1024 {
                            manifest.scripts.insert(name.to_owned(), body);
                        }
                    }
                }
            }
        }
    }
    serde_json::to_value(manifest).map_err(ServiceError::storage)
}
const KNOWLEDGE_HELP: &str = r#"vxc knowledge COMMAND [ARGS]

Manage local FTS5 knowledge sources:
  list                                     list registered knowledge sources
  add <ID> <PATH> [NOTEBOOK_URL]           register and index a local folder
  sync <ID>                                re-index an existing knowledge source
  query <TEXT...>                          search indexed knowledge excerpts"#;

fn knowledge_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{KNOWLEDGE_HELP}");
        return Ok(());
    }
    let store = Store::open(&root())?;
    match args.first().map(String::as_str).unwrap_or("list") {
        "list" => print_json(&store.list::<crate::knowledge::Source>("local", "source")?),
        "add" => print_json(&crate::knowledge::add(
            &store,
            args.get(1)
                .ok_or_else(|| ServiceError::invalid("missing source id"))?,
            Path::new(
                args.get(2)
                    .ok_or_else(|| ServiceError::invalid("missing path"))?,
            ),
            args.get(3).cloned(),
        )?),
        "sync" => print_json(&crate::knowledge::sync(
            &store,
            args.get(1)
                .ok_or_else(|| ServiceError::invalid("missing source id"))?,
        )?),
        "query" => print_json(&crate::knowledge::query(
            &store,
            &args[1..].join(" "),
            None,
            5,
        )?),
        _ => {
            return Err(ServiceError::invalid(
                "knowledge list|add ID PATH [NOTEBOOK_URL]|sync ID|query TEXT",
            ))
        }
    }
    Ok(())
}

fn integrate_command(args: &[String]) -> Result<()> {
    if args.is_empty() || wants_help(args) {
        println!("{INTEGRATE_HELP}");
        return Ok(());
    }
    let target = args[0].as_str();
    let base = match crate::rpc::connection::load(&config_root())? {
        Some(crate::rpc::client::Connection::Grpc { endpoint, .. }) => endpoint,
        _ => "https://127.0.0.1:50051".into(),
    };
    let exe = std::env::current_exe().map_err(ServiceError::storage)?;
    let value = match target {
        "opencode" => {
            let reuse_scope = id("opencode");
            let version = std::process::Command::new("opencode")
                .arg("--version")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
            eprintln!(
                "OpenCode: {}",
                version
                    .as_deref()
                    .unwrap_or("not found; select --schema=1 or --schema=2")
            );
            let modern = args.iter().any(|a| a == "--schema=2")
                || version.as_deref().is_some_and(|v| v.starts_with("2."));
            if version.is_none() && !args.iter().any(|a| a.starts_with("--schema=")) {
                return Err(ServiceError::invalid(
                    "cannot detect OpenCode schema; pass --schema=1 or --schema=2",
                ));
            }
            if modern {
                json!({"providers":{"volvoxcode":{"package":"@opencode/ai/providers/openai-compatible","name":"VolvoxCode Local","settings":{"baseURL":format!("{base}/v1"),"apiKey":"{env:VOLVOXCODE_TOKEN}","headers":{"X-Volvoxcode-Reuse-Scope":reuse_scope}},"models":{GATEWAY_DEFAULT_MODEL:{"name":"VolvoxCode active model"}}}}})
            } else {
                json!({"provider":{"volvoxcode":{"npm":"@ai-sdk/openai-compatible","name":"VolvoxCode Local","options":{"baseURL":format!("{base}/v1"),"apiKey":"{env:VOLVOXCODE_TOKEN}","headers":{"X-Volvoxcode-Reuse-Scope":reuse_scope}},"models":{GATEWAY_DEFAULT_MODEL:{"name":"VolvoxCode active model","limit":{"context":24000,"output":8192}}}}}})
            }
        }
        "mcp" => json!({"mcpServers":{"volvoxcode":{"command":exe,"args":["mcp"]}}}),
        "claude" => {
            json!({"env":{"ANTHROPIC_BASE_URL":base,"ANTHROPIC_MODEL":GATEWAY_DEFAULT_MODEL,"ANTHROPIC_DEFAULT_SONNET_MODEL":GATEWAY_DEFAULT_MODEL,"ANTHROPIC_DEFAULT_HAIKU_MODEL":GATEWAY_DEFAULT_MODEL,"ANTHROPIC_DEFAULT_OPUS_MODEL":GATEWAY_DEFAULT_MODEL,"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC":"1"}})
        }
        "antigravity" => {
            json!({"modelProvider":"gemini","model":GATEWAY_DEFAULT_MODEL,"env":{"GOOGLE_GEMINI_BASE_URL":base}})
        }
        "codex" => {
            if args.iter().any(|a| a == "--install") {
                return Err(ServiceError::invalid(
                    "Codex configuration is TOML; merge the printed configuration manually",
                ));
            }

            println!("model_provider = \"volvoxcode\"\nmodel = \"{GATEWAY_DEFAULT_MODEL}\"\nmodel_context_window = 24000\nmodel_auto_compact_token_limit = 18000\n[model_providers.volvoxcode]\nname = \"VolvoxCode Local\"\nbase_url = \"{base}/v1\"\nwire_api = \"responses\"\nenv_key = \"VOLVOXCODE_TOKEN\"");
            eprintln!("Use the token printed by `vxc server` as VOLVOXCODE_TOKEN. Configure the provider client to trust the server certificate.");
            return Ok(());
        }
        _ => {
            return Err(ServiceError::invalid(
                "integrate opencode|codex|claude|antigravity|mcp",
            ))
        }
    };
    if let Some(index) = args.iter().position(|s| s == "--install") {
        let path = PathBuf::from(
            args.get(index + 1)
                .ok_or_else(|| ServiceError::invalid("--install needs a JSON file path"))?,
        );
        let mut merged = if path.exists() {
            serde_json::from_slice::<Value>(&fs::read(&path).map_err(ServiceError::storage)?)
                .map_err(|_| {
                    ServiceError::invalid(
                        "existing file is not JSON; merge printed configuration manually",
                    )
                })?
        } else {
            json!({})
        };
        fn merge(to: &mut Value, from: Value) {
            match (to, from) {
                (Value::Object(to), Value::Object(from)) => {
                    for (k, v) in from {
                        merge(to.entry(k).or_insert(Value::Null), v)
                    }
                }
                (to, from) => *to = from,
            }
        }
        merge(&mut merged, value);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(ServiceError::storage)?;
            }
        }
        if path.exists() {
            fs::copy(
                &path,
                path.with_extension(format!("json.backup-{}", now_ms())),
            )
            .map_err(ServiceError::storage)?;
        }
        let tmp = path.with_extension(format!("json.tmp-{}", id("config")));
        fs::write(
            &tmp,
            serde_json::to_vec_pretty(&merged).map_err(ServiceError::storage)?,
        )
        .map_err(ServiceError::storage)?;
        fs::rename(tmp, &path).map_err(ServiceError::storage)?;
        eprintln!("Wrote {}", path.display());
    } else {
        print_json(&value);
    }
    eprintln!("Use the token printed by `vxc server` as VOLVOXCODE_TOKEN (OpenCode/Codex), ANTHROPIC_AUTH_TOKEN (Claude), or GEMINI_API_KEY (Antigravity). Configure the provider client to trust the server certificate.");
    Ok(())
}

pub(crate) struct UploadAttachmentsResult {
    pub artifact_ids: Vec<String>,
    pub renamed_slots: Vec<(usize, String)>,
}

impl Client {
    pub(crate) async fn request_async(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        crate::rpc::workspace_client::presentation(&self.rpc, method, path, body).await
    }
    pub(crate) async fn upload_attachments_async(
        &self,
        account: &str,
        attachments: Vec<crate::input::AttachmentSource>,
        policy: &crate::agent::sandbox::ExecutionPolicy,
    ) -> Result<UploadAttachmentsResult> {
        // Runs on success, error, and when the TUI aborts this future mid-upload.
        struct TempAttachmentsGuard(Vec<crate::input::AttachmentSource>);
        impl Drop for TempAttachmentsGuard {
            fn drop(&mut self) {
                crate::input::cleanup_temp_attachments(&self.0);
            }
        }
        let guard = TempAttachmentsGuard(attachments);
        if guard.0.len() > crate::input::MAX_FILES {
            return Err(ServiceError::invalid(format!(
                "maximum {} attachments",
                crate::input::MAX_FILES
            )));
        }
        let mut artifact_ids = Vec::with_capacity(guard.0.len());
        let mut renamed_slots = Vec::new();
        for attachment in &guard.0 {
            match attachment {
                crate::input::AttachmentSource::LocalFile(path) => {
                    let path_owned = path.clone();
                    let (resolved, name, mime) = tokio::task::spawn_blocking(move || {
                        let resolved = crate::input::file(Path::new("."), &path_owned)?;
                        let mime = crate::artifact_mime::mime_for_path(&resolved);
                        let name = resolved
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        Ok::<_, ServiceError>((resolved, name, mime))
                    })
                    .await
                    .map_err(ServiceError::storage)??;
                    let value = self
                        .rpc
                        .put_artifact_file(account, &resolved, &name, mime)
                        .await?;
                    artifact_ids.push(value.id);
                }
                crate::input::AttachmentSource::TempFile {
                    path, name, mime, ..
                } => {
                    let path_owned = path.clone();
                    let explicit_mime = *mime;
                    let (resolved, detected_mime) = tokio::task::spawn_blocking(move || {
                        let resolved = crate::input::file(Path::new("."), &path_owned)?;
                        let detected = explicit_mime
                            .unwrap_or_else(|| crate::artifact_mime::mime_for_path(&resolved));
                        Ok::<_, ServiceError>((resolved, detected))
                    })
                    .await
                    .map_err(ServiceError::storage)??;
                    let value = self
                        .rpc
                        .put_artifact_file(account, &resolved, name, detected_mime)
                        .await?;
                    artifact_ids.push(value.id);
                }
                crate::input::AttachmentSource::RemoteUrl {
                    url,
                    suggested_name,
                    slot,
                    ..
                } => {
                    // Exclusively owns the downloaded temp dir until PutArtifact finishes or aborts.
                    let fetched = crate::web::fetch_to_temp_file_async(url, policy)
                        .await
                        .map_err(|e| {
                            ServiceError::invalid(format!("failed to fetch '{url}': {e}"))
                        })?;
                    let path_for_sniff = fetched.path.clone();
                    let head = tokio::task::spawn_blocking(move || {
                        use std::io::Read as _;
                        let mut buf = [0u8; 512];
                        let n = std::fs::File::open(&path_for_sniff)
                            .and_then(|mut f| f.read(&mut buf))
                            .map_err(ServiceError::storage)?;
                        Ok::<_, ServiceError>(buf[..n].to_vec())
                    })
                    .await
                    .map_err(ServiceError::storage)??;
                    let resolved = crate::artifact_mime::resolve_remote_artifact(
                        &head,
                        fetched.content_type.as_deref(),
                        fetched.content_disposition.as_deref(),
                        &fetched.final_url,
                        url,
                    )
                    .map_err(ServiceError::invalid)?;
                    let value = self
                        .rpc
                        .put_artifact_file(account, &fetched.path, &resolved.name, &resolved.mime)
                        .await?;
                    drop(fetched);
                    if &resolved.name != suggested_name {
                        renamed_slots.push((*slot, resolved.name));
                    }
                    artifact_ids.push(value.id);
                }
            }
        }
        Ok(UploadAttachmentsResult {
            artifact_ids,
            renamed_slots,
        })
    }
    pub(crate) async fn conversations_async(
        &self,
        workspace: &Path,
        account: &str,
    ) -> Result<Vec<ConversationSummary>> {
        self.conversations_in_workspace_async(None, workspace, account)
            .await
    }
    pub(crate) async fn conversations_in_workspace_async(
        &self,
        workspace_id: Option<&str>,
        workspace: &Path,
        account: &str,
    ) -> Result<Vec<ConversationSummary>> {
        let Some(ws_id) = crate::rpc::workspace_client::resolve_target_workspace_id(
            &self.rpc,
            workspace_id,
            workspace,
            false,
        )
        .await?
        else {
            return Ok(Vec::new());
        };
        let ws_id = Some(ws_id);
        let list = self
            .rpc
            .session()
            .list_sessions(crate::rpc::pb::ListSessionsRequest {
                workspace_id: ws_id,
                include_archived: false,
                limit: 50,
                cursor: None,
            })
            .await?;
        Ok(list
            .sessions
            .into_iter()
            .map(|s| ConversationSummary {
                id: s.id.clone(),
                latest_agent_id: s.active_run_id.unwrap_or(s.id),
                workspace: workspace.to_path_buf(),
                account_id: s
                    .model
                    .as_ref()
                    .map(|m| m.account_id.clone())
                    .filter(|a| !a.is_empty())
                    .unwrap_or_else(|| account.to_string()),
                title: s.title,
                state: crate::core::model::session_status_str(s.status).into(),
                session_mode: if s.temporary {
                    SessionMode::Temporary
                } else {
                    SessionMode::Chat
                },
                chat_only: s.profile_id == "chat",
                model: s.model.as_ref().and_then(|m| m.model.clone()),
                thinking: s.model.as_ref().and_then(|m| m.thinking.clone()),
                turn_count: s.last_seq.max(0) as u32,
                created_at: s.created_at_ms,
                updated_at: s.updated_at_ms,
            })
            .collect())
    }
    pub(crate) async fn fetch_full_timeline_async(
        &self,
        session_id: &str,
    ) -> Result<(Vec<crate::rpc::pb::TimelineItem>, bool)> {
        use crate::session_restore::{MAX_RESTORED_TIMELINE_ITEMS, TIMELINE_PAGE_LIMIT};
        let mut chunks: Vec<Vec<crate::rpc::pb::TimelineItem>> = Vec::new();
        let mut before_seq: Option<i64> = None;
        let mut total = 0usize;
        let mut truncated = false;
        loop {
            let remaining = MAX_RESTORED_TIMELINE_ITEMS.saturating_sub(total);
            if remaining == 0 {
                truncated = true;
                break;
            }
            let limit = (remaining as u32).min(TIMELINE_PAGE_LIMIT);
            let page = self
                .rpc
                .session()
                .get_timeline(crate::rpc::pb::GetTimelineRequest {
                    session_id: session_id.to_owned(),
                    before_seq,
                    after_seq: None,
                    limit,
                })
                .await?;
            if page.items.is_empty() {
                break;
            }
            let earliest = page.items.first().map(|i| i.seq);
            total = total.saturating_add(page.items.len());
            chunks.push(page.items);
            if !page.has_more {
                break;
            }
            let Some(next_before) = earliest else {
                break;
            };
            if before_seq.is_some_and(|prev| next_before >= prev) {
                break;
            }
            before_seq = Some(next_before);
            if total >= MAX_RESTORED_TIMELINE_ITEMS {
                truncated = true;
                break;
            }
        }
        chunks.reverse();
        let mut items = Vec::with_capacity(total);
        for chunk in chunks {
            items.extend(chunk);
        }
        Ok((items, truncated))
    }
    pub(crate) async fn restore_session_async(
        &self,
        id: &str,
        workspace: &Path,
        account: &str,
    ) -> Result<crate::session_restore::RestoredSession> {
        let conv_id = if id == "last" || id.is_empty() {
            self.conversations_async(workspace, account)
                .await?
                .into_iter()
                .next()
                .ok_or_else(|| {
                    ServiceError::invalid("no saved sessions in this working directory")
                })?
                .id
        } else {
            identifier(id)?.to_owned()
        };
        let (mut items, truncated) = self.fetch_full_timeline_async(&conv_id).await?;
        let session = self
            .rpc
            .session()
            .get_session(crate::rpc::pb::SessionRef {
                id: conv_id.clone(),
            })
            .await?;
        let mut loaded_last_seq = items.iter().map(|i| i.seq).max().unwrap_or(0);
        if session.last_seq > loaded_last_seq {
            loop {
                let page = self
                    .rpc
                    .session()
                    .get_timeline(crate::rpc::pb::GetTimelineRequest {
                        session_id: conv_id.clone(),
                        before_seq: None,
                        after_seq: Some(loaded_last_seq),
                        limit: crate::session_restore::TIMELINE_PAGE_LIMIT,
                    })
                    .await?;
                if page.items.is_empty() {
                    break;
                }
                let next_seq = page.items.last().map_or(loaded_last_seq, |i| i.seq);
                items.extend(page.items);
                if !page.has_more || next_seq <= loaded_last_seq {
                    break;
                }
                loaded_last_seq = next_seq;
            }
        }
        let resolved_workspace = if let Some(wt) = session
            .worktree_path
            .as_deref()
            .filter(|p| !p.trim().is_empty())
        {
            crate::domain::canonicalize_clean(Path::new(wt)).unwrap_or_else(|_| PathBuf::from(wt))
        } else if !session.workspace_id.is_empty() {
            match self
                .rpc
                .workspace()
                .get_workspace(crate::rpc::pb::WorkspaceRef {
                    id: session.workspace_id.clone(),
                })
                .await
            {
                Ok(ws) => ws
                    .root_path
                    .as_deref()
                    .filter(|p| !p.trim().is_empty())
                    .map(|p| {
                        crate::domain::canonicalize_clean(Path::new(p))
                            .unwrap_or_else(|_| PathBuf::from(p))
                    })
                    .unwrap_or_else(|| workspace.to_path_buf()),
                Err(_) => workspace.to_path_buf(),
            }
        } else {
            workspace.to_path_buf()
        };
        Ok(crate::session_restore::reconstruct_session(
            session,
            items,
            resolved_workspace,
            account,
            truncated,
        ))
    }
    pub(crate) async fn delete_conversation_async(
        &self,
        id: &str,
        _workspace: &Path,
        _account: &str,
    ) -> Result<()> {
        let id = identifier(id)?;
        self.rpc
            .session()
            .delete_session(crate::rpc::pb::SessionRef { id: id.into() })
            .await?;
        Ok(())
    }
    pub(crate) async fn events_async(&self, id: &str, after: i64) -> Result<Vec<Event>> {
        if id.starts_with("ses_") {
            let page = self
                .rpc
                .session()
                .get_timeline(crate::rpc::pb::GetTimelineRequest {
                    session_id: id.into(),
                    before_seq: None,
                    after_seq: Some(after),
                    limit: 200,
                })
                .await?;
            return Ok(page
                .items
                .into_iter()
                .map(|item| Event {
                    sequence: item.seq,
                    run_id: item.session_id.clone(),
                    kind: "timeline_item".into(),
                    data: serde_json::to_value(&item).unwrap_or(Value::Null),
                    at: item.created_at_ms,
                })
                .collect());
        }
        let cursor = crate::rpc::pb::TurnEventCursor {
            turn_id: id.into(),
            after,
        };
        let page = self.rpc.read_turn_events(cursor).await?;
        page.events
            .into_iter()
            .map(crate::rpc::codec::event_from)
            .collect()
    }
    pub(crate) async fn agent_async(&self, id: &str) -> Result<crate::rpc::pb::Session> {
        self.rpc
            .session()
            .get_session(crate::rpc::pb::SessionRef { id: id.into() })
            .await
    }
    pub(crate) async fn start_agent_async(
        &self,
        request: crate::domain::AgentRequest,
    ) -> Result<StartedAgent> {
        self.start_agent_in_workspace_async(request, None, "cli:local")
            .await
    }
    pub(crate) async fn start_agent_in_workspace_async(
        &self,
        request: crate::domain::AgentRequest,
        workspace_id: Option<&str>,
        channel_id: &str,
    ) -> Result<StartedAgent> {
        let model_override = Some(crate::rpc::pb::ModelSelection {
            account_id: request.account_id.clone(),
            model: request.model.clone(),
            thinking: request.thinking.clone(),
        });
        let policy_override =
            crate::rpc::workspace_client::execution_policy_from_agent_request(&request);
        let profile_id = if request.chat_only {
            Some("chat")
        } else if request.conversation_id.is_some() || policy_override.is_some() {
            Some("coding")
        } else {
            None
        };
        let temporary = request.session_mode.is_temporary();
        let (session_id, resp) = crate::rpc::workspace_client::send_session_input(
            &self.rpc,
            crate::rpc::workspace_client::SessionInputOptions {
                workspace_id,
                workspace_path: &request.workspace,
                session_id: request.conversation_id.as_deref(),
                task: &request.task,
                artifacts: request.artifacts,
                model_override,
                profile_id,
                temporary,
                policy_override,
                channel_id,
            },
        )
        .await?;
        Ok(StartedAgent {
            id: session_id.clone(),
            conversation_id: session_id,
            run_id: resp.run_id,
            seq: resp.seq,
        })
    }
    pub(crate) async fn clear_web_history_async(&self, account: &str) -> Result<Value> {
        self.request_async(
            "POST",
            &format!("/api/accounts/{account}/clear-history"),
            Some(&json!({})),
        )
        .await
    }
    pub(crate) async fn web_history_cleanup_async(&self, account: &str) -> Result<Value> {
        self.request_async(
            "GET",
            &format!("/api/accounts/{account}/clear-history"),
            None,
        )
        .await
    }
    pub(crate) fn upload_attachments(
        &self,
        account: &str,
        attachments: Vec<crate::input::AttachmentSource>,
        policy: &crate::agent::sandbox::ExecutionPolicy,
    ) -> Result<UploadAttachmentsResult> {
        self.runtime
            .block_on(self.upload_attachments_async(account, attachments, policy))
    }
    pub fn start_agent(&self, request: crate::domain::AgentRequest) -> Result<StartedAgent> {
        self.runtime.block_on(self.start_agent_async(request))
    }
    pub fn conversations(
        &self,
        workspace: &Path,
        account: &str,
    ) -> Result<Vec<ConversationSummary>> {
        self.runtime
            .block_on(self.conversations_async(workspace, account))
    }
    pub fn restore_session(
        &self,
        id: &str,
        workspace: &Path,
        account: &str,
    ) -> Result<crate::session_restore::RestoredSession> {
        self.runtime
            .block_on(self.restore_session_async(id, workspace, account))
    }
    pub fn delete_conversation(&self, id: &str, workspace: &Path, account: &str) -> Result<()> {
        self.runtime
            .block_on(self.delete_conversation_async(id, workspace, account))
    }
    pub fn events(&self, id: &str, after: i64) -> Result<Vec<Event>> {
        self.runtime.block_on(self.events_async(id, after))
    }
}
const THOUGHTS_USAGE: &str = "\
vxc thought list [--conv ID] [--all] [--workspace PATH] [--model M] [--days N] [--limit N] [--json]   (also: vxc thoughts)
vxc thought show <id> [--raw-redacted] [--json]
vxc thought search <query> [--days N] [--limit N] [--json]
vxc thought stats [--days N] [--workspace PATH] [--json]
vxc thought config [--retention-days N|unlimited] [--display minimal|preview|expanded|off] [--preview-lines N]
vxc thought prune [DAYS] [--dry-run] [--json]";

fn thoughts_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{THOUGHTS_USAGE}");
        return Ok(());
    }
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" | "search" => {
            let mut filter = crate::domain::ListThoughtsFilter {
                limit: 50,
                ..Default::default()
            };
            let mut as_json = false;
            let mut rest = &args[1..];
            if sub == "search" {
                let Some(q) = rest.first().filter(|s| !s.starts_with('-')) else {
                    return Err(ServiceError::invalid(
                        "thoughts search <query> [--days N] [--limit N] [--json]",
                    ));
                };
                filter.query = Some(q.clone());
                rest = &rest[1..];
            }
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--json" => as_json = true,
                    "--all" => {
                        filter.conversation_id = None;
                        filter.workspace = None;
                    }
                    "--conv" | "--conversation" => {
                        i += 1;
                        filter.conversation_id = Some(
                            rest.get(i)
                                .ok_or_else(|| ServiceError::invalid("--conv requires an ID"))?
                                .clone(),
                        );
                    }
                    "--workspace" => {
                        i += 1;
                        filter.workspace = Some(
                            rest.get(i)
                                .ok_or_else(|| {
                                    ServiceError::invalid("--workspace requires a path")
                                })?
                                .clone(),
                        );
                    }
                    "--model" => {
                        i += 1;
                        filter.model = Some(
                            rest.get(i)
                                .ok_or_else(|| ServiceError::invalid("--model requires a value"))?
                                .clone(),
                        );
                    }
                    "--days" => {
                        i += 1;
                        let n = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--days requires a number"))?
                            .parse::<u32>()
                            .map_err(|_| ServiceError::invalid("--days must be an integer"))?;
                        filter.days = (n > 0).then_some(n);
                    }
                    "--limit" => {
                        i += 1;
                        filter.limit = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--limit requires a number"))?
                            .parse::<u32>()
                            .map_err(|_| ServiceError::invalid("--limit must be an integer"))?;
                    }
                    other => {
                        return Err(ServiceError::invalid(format!(
                            "unknown flag '{other}'\n{THOUGHTS_USAGE}"
                        )));
                    }
                }
                i += 1;
            }
            let client = Client::connect()?;
            let res = client.list_thoughts(&filter);
            client.close()?;
            let (items, total) = res?;
            if as_json {
                print_json(&json!({ "items": items, "total": total }));
            } else if items.is_empty() {
                println!("No thoughts matched.");
            } else {
                println!("Showing {} of {} thoughts:", items.len(), total);
                for it in &items {
                    let red = if it.redacted_count > 0 {
                        format!(" [{} redacted]", it.redacted_count)
                    } else {
                        String::new()
                    };
                    println!(
                        "{}  step {}  {}  {}ms  {}t  [{}]{}  {}",
                        it.id,
                        it.step,
                        it.model,
                        it.timing.thinking_ms,
                        it.reasoning_tokens.unwrap_or(0),
                        it.status.as_str(),
                        red,
                        it.snippet
                    );
                }
            }
            Ok(())
        }
        "show" => {
            let Some(id) = args.get(1).filter(|s| !s.starts_with('-')) else {
                return Err(ServiceError::invalid(
                    "thoughts show <id> [--raw-redacted] [--json]",
                ));
            };
            let mut raw_redacted = false;
            let mut as_json = false;
            for tok in &args[2..] {
                match tok.as_str() {
                    "--raw-redacted" => raw_redacted = true,
                    "--json" => as_json = true,
                    other => {
                        return Err(ServiceError::invalid(format!("unknown flag '{other}'")));
                    }
                }
            }
            let client = Client::connect()?;
            let res = client.get_thought(id);
            client.close()?;
            let detail = res?;
            if as_json {
                print_json(&json!(detail));
            } else {
                let s = &detail.summary;
                println!("ID: {}", s.id);
                println!("Conversation: {} (step {})", s.conversation_id, s.step);
                println!("Model: {} ({})", s.model, s.provider);
                println!("Status: {}", s.status.as_str());
                println!(
                    "Timing: thinking={}ms answer={}ms tools={}ms",
                    s.timing.thinking_ms, s.timing.answer_ms, s.timing.tools_ms
                );
                println!(
                    "Tokens: reasoning={} out={}",
                    s.reasoning_tokens.unwrap_or(0),
                    s.output_tokens.unwrap_or(0)
                );
                if !s.task_preview.is_empty() {
                    println!("Task: {}", s.task_preview);
                }
                if !s.context_summary.is_empty() {
                    println!("Context: {}", s.context_summary);
                }
                println!();
                if detail.blocks.is_empty() {
                    println!("(no raw blocks stored; status={})", s.status.as_str());
                } else {
                    for (idx, block) in detail.blocks.iter().enumerate() {
                        match block {
                            crate::domain::ThoughtBlock::Plain { text, signature } => {
                                let sig = if signature.is_some() { " [signed]" } else { "" };
                                println!("--- Block {} (plain){sig} ---", idx + 1);
                                println!("{text}");
                            }
                            crate::domain::ThoughtBlock::Redacted { data } => {
                                println!(
                                    "--- Block {} (redacted, {} bytes) ---",
                                    idx + 1,
                                    data.len()
                                );
                                if raw_redacted {
                                    println!("{data}");
                                } else {
                                    println!(
                                        "(encrypted payload hidden; pass --raw-redacted to print)"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Ok(())
        }
        "stats" => {
            let mut days: Option<u32> = Some(30);
            let mut workspace: Option<String> = None;
            let mut as_json = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--json" => as_json = true,
                    "--days" => {
                        i += 1;
                        let v = args
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--days requires a number"))?;
                        if v.eq_ignore_ascii_case("all") || v == "0" {
                            days = None;
                        } else {
                            days =
                                Some(v.trim_end_matches('d').parse::<u32>().map_err(|_| {
                                    ServiceError::invalid("--days must be an integer")
                                })?);
                        }
                    }
                    "--workspace" => {
                        i += 1;
                        workspace = Some(
                            args.get(i)
                                .ok_or_else(|| {
                                    ServiceError::invalid("--workspace requires a path")
                                })?
                                .clone(),
                        );
                    }
                    other => {
                        return Err(ServiceError::invalid(format!("unknown flag '{other}'")));
                    }
                }
                i += 1;
            }
            let client = Client::connect()?;
            let res = client.thought_stats(workspace.as_deref(), days);
            client.close()?;
            let stats = res?;
            if as_json {
                print_json(&json!(stats));
            } else {
                for line in crate::tui::thoughts_view::format_stats_plain(&stats) {
                    println!("{line}");
                }
            }
            Ok(())
        }
        "config" => {
            let store = Store::open(&root())?;
            let mut cfg = store.thoughts_config();
            let mut changed = false;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--retention-days" => {
                        i += 1;
                        let v = args.get(i).ok_or_else(|| {
                            ServiceError::invalid("--retention-days requires N or unlimited")
                        })?;
                        cfg.retention_days = if v.eq_ignore_ascii_case("unlimited") || v == "0" {
                            0
                        } else {
                            let n = v.trim_end_matches('d').parse::<u32>().map_err(|_| {
                                ServiceError::invalid(
                                    "--retention-days must be 1..=3650 or unlimited",
                                )
                            })?;
                            if !(1..=3650).contains(&n) {
                                return Err(ServiceError::invalid(
                                    "--retention-days must be 1..=3650 or unlimited",
                                ));
                            }
                            n
                        };
                        changed = true;
                    }
                    "--display" => {
                        i += 1;
                        let v = args.get(i).ok_or_else(|| {
                            ServiceError::invalid("--display requires minimal|preview|expanded|off")
                        })?;
                        cfg.display =
                            crate::domain::ThoughtsDisplayMode::parse(v).ok_or_else(|| {
                                ServiceError::invalid(
                                    "--display must be minimal|preview|expanded|off",
                                )
                            })?;
                        changed = true;
                    }
                    "--preview-lines" => {
                        i += 1;
                        let v = args.get(i).ok_or_else(|| {
                            ServiceError::invalid("--preview-lines requires 2..=12")
                        })?;
                        let n = v
                            .parse::<u8>()
                            .map_err(|_| ServiceError::invalid("--preview-lines must be 2..=12"))?;
                        if !(2..=12).contains(&n) {
                            return Err(ServiceError::invalid("--preview-lines must be 2..=12"));
                        }
                        cfg.live_preview_lines = n;
                        changed = true;
                    }
                    other => {
                        return Err(ServiceError::invalid(format!("unknown flag '{other}'")));
                    }
                }
                i += 1;
            }
            if changed {
                store.set_thoughts_config(&cfg)?;
            }
            print_json(&json!(cfg));
            Ok(())
        }
        "prune" => {
            let mut days: Option<u32> = None;
            let mut dry_run = false;
            let mut as_json = false;
            for tok in &args[1..] {
                if tok == "--dry-run" {
                    dry_run = true;
                } else if tok == "--json" {
                    as_json = true;
                } else if let Ok(n) = tok.trim_end_matches('d').parse::<u32>() {
                    if n == 0 {
                        return Err(ServiceError::invalid(
                            "thoughts prune [DAYS>=1] [--dry-run]",
                        ));
                    }
                    days = Some(n);
                } else {
                    return Err(ServiceError::invalid(format!(
                        "unknown argument '{tok}'\n{THOUGHTS_USAGE}"
                    )));
                }
            }
            let client = Client::connect()?;
            let res = client.prune_thoughts(days, dry_run);
            client.close()?;
            let res = res?;
            if as_json {
                print_json(&json!(res));
            } else {
                let verb = if res.dry_run { "Would prune" } else { "Pruned" };
                let count = if res.dry_run {
                    res.eligible_steps
                } else {
                    res.pruned_steps
                };
                println!(
                    "{verb} raw CoT for {count} thought step(s) (~{} bytes; retention={}d). Stats preserved.",
                    res.reclaimed_bytes, res.effective_days
                );
            }
            Ok(())
        }
        other => Err(ServiceError::invalid(format!(
            "unknown thoughts subcommand '{other}'\n{THOUGHTS_USAGE}"
        ))),
    }
}

const CHANNEL_HELP: &str = r#"vxc channel <telegram|slack>   (also: vxc channels)

Run an external chat bot adapter bridged to this daemon.
  telegram   uses VOLVOXCODE_TELEGRAM_BOT_TOKEN & VOLVOXCODE_TELEGRAM_ALLOWED_USERS (or channels.json)
  slack      uses VOLVOXCODE_SLACK_BOT_TOKEN, VOLVOXCODE_SLACK_APP_TOKEN & VOLVOXCODE_SLACK_ALLOWED_USERS"#;

fn channel_command(args: &[String]) -> Result<()> {
    if args.is_empty() || wants_help(args) {
        println!("{CHANNEL_HELP}");
        return Ok(());
    }
    let kind = args[0].as_str();
    let client = Client::connect()?;
    let cfg = crate::channels::ChannelsConfig::load(&app_dir());
    let cancel = crate::agent::CancelToken::new();
    let cancel_ctrlc = cancel.clone();
    let _ = ctrlc::set_handler(move || cancel_ctrlc.cancel());
    let res = match kind {
        "telegram" => {
            let tg = cfg.telegram.ok_or_else(|| {
                ServiceError::invalid(
                    "Telegram not configured: set VOLVOXCODE_TELEGRAM_BOT_TOKEN or channels.json",
                )
            })?;
            let adapter = std::sync::Arc::new(crate::channels::telegram::TelegramAdapter::new(
                tg,
                client.rpc.clone(),
            ));
            client.runtime.block_on(adapter.run(cancel))
        }
        "slack" => {
            let sl = cfg.slack.ok_or_else(|| {
                ServiceError::invalid(
                    "Slack not configured: set VOLVOXCODE_SLACK_BOT_TOKEN + VOLVOXCODE_SLACK_APP_TOKEN or channels.json",
                )
            })?;
            let adapter = std::sync::Arc::new(crate::channels::slack::SlackAdapter::new(
                sl,
                client.rpc.clone(),
            ));
            client.runtime.block_on(adapter.run(cancel))
        }
        _ => Err(ServiceError::invalid("usage: vxc channel <telegram|slack>")),
    };
    let _ = client.close();
    res
}

const PAIR_HELP: &str = r#"vxc pair [LABEL] [--label NAME] [--workspace ID]... [--no-approvals] [--admin]

Issue a scoped bearer token for a remote device or client and print JSON.
  --label NAME        human-readable device label (default: "Paired Device")
  --workspace ID      restrict token to one or more workspace IDs (repeatable; omitted = all workspaces)
  --no-approvals      disallow responding to tool approvals and questions
  --admin             grant administrative privileges"#;

#[derive(Debug, PartialEq, Eq)]
struct PairArgs {
    label: String,
    workspace_ids: Vec<String>,
    allow_approvals: bool,
    allow_admin: bool,
}

fn parse_pair_args(args: &[String]) -> Result<PairArgs> {
    let mut label: Option<String> = None;
    let mut workspace_ids: Vec<String> = Vec::new();
    let mut allow_approvals = true;
    let mut allow_admin = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--label" | "-l" => {
                i += 1;
                let value = args
                    .get(i)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ServiceError::invalid("--label requires a non-empty name"))?;
                label = Some(value.to_owned());
            }
            "--workspace" | "-w" => {
                i += 1;
                let value = args
                    .get(i)
                    .ok_or_else(|| ServiceError::invalid("--workspace requires a workspace ID"))?;
                let id = identifier(value)?.to_owned();
                if !workspace_ids.contains(&id) {
                    workspace_ids.push(id);
                }
            }
            "--no-approvals" => allow_approvals = false,
            "--admin" => allow_admin = true,
            other if other.starts_with('-') => {
                return Err(ServiceError::invalid(format!(
                    "unknown option '{other}'; run `vxc pair --help`"
                )));
            }
            pos => {
                if label.is_some() {
                    return Err(ServiceError::invalid(
                        "unexpected positional argument; run `vxc pair --help`",
                    ));
                }
                let trimmed = pos.trim();
                if trimmed.is_empty() {
                    return Err(ServiceError::invalid("device label cannot be empty"));
                }
                label = Some(trimmed.to_owned());
            }
        }
        i += 1;
    }
    Ok(PairArgs {
        label: label.unwrap_or_else(|| "Paired Device".into()),
        workspace_ids,
        allow_approvals,
        allow_admin,
    })
}

fn pair_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{PAIR_HELP}");
        return Ok(());
    }
    let parsed = parse_pair_args(args)?;
    let allow_all_workspaces = parsed.workspace_ids.is_empty();
    let client = Client::connect()?;
    let resp = client
        .runtime
        .block_on(client.rpc.platform().create_principal(
            crate::rpc::pb::CreatePrincipalRequest {
                kind: crate::rpc::pb::PrincipalKind::PairedDevice as i32,
                label: parsed.label,
                scopes: Some(crate::rpc::pb::PrincipalScopes {
                    workspace_ids: parsed.workspace_ids,
                    allow_all_workspaces,
                    allow_approvals: parsed.allow_approvals,
                    allow_admin: parsed.allow_admin,
                }),
            },
        ))?;
    let _ = client.close();
    print_json(&json!({
        "principal": resp.principal,
        "bearer_token": resp.bearer_token,
    }));
    Ok(())
}

const TOKEN_HELP: &str = r#"vxc token COMMAND [ARGS]   (also: vxc tokens)

Manage issued remote principals:
  list                                     list issued principals as JSON
  revoke <PRINCIPAL_ID>                    revoke a principal's bearer token"#;

fn token_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{TOKEN_HELP}");
        return Ok(());
    }
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            if args.len() > 1 {
                return Err(ServiceError::invalid("usage: vxc token list"));
            }
            let client = Client::connect()?;
            let res = (|| {
                let list = client.runtime.block_on(
                    client
                        .rpc
                        .platform()
                        .list_principals(crate::rpc::pb::Empty {}),
                )?;
                print_json(&list.principals);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        "revoke" => {
            let id = args
                .get(1)
                .ok_or_else(|| ServiceError::invalid("usage: vxc token revoke <principal_id>"))?;
            if args.len() > 2 {
                return Err(ServiceError::invalid(
                    "usage: vxc token revoke <principal_id>",
                ));
            }
            let client = Client::connect()?;
            let res = (|| {
                client.runtime.block_on(
                    client
                        .rpc
                        .platform()
                        .revoke_principal(crate::rpc::pb::PrincipalRef { id: id.clone() }),
                )?;
                print_json(&json!({"revoked": true, "principal_id": id}));
                Ok(())
            })();
            let _ = client.close();
            res
        }
        _ => Err(ServiceError::invalid("usage: vxc token <list|revoke <id>>")),
    }
}

const WORKSPACE_HELP: &str = r#"vxc workspace COMMAND [ARGS]   (also: vxc workspaces)

Manage coding, notebook, and personal workspaces:
  list [--all]                             list workspaces as JSON
  create <NAME> [OPTIONS]                  create a workspace (--path DIR, --kind coding|notebook|personal|custom, --profile ID, --description TEXT, --instructions TEXT)
  show <ID>                                inspect a workspace as JSON
  remove <ID>                              delete a workspace (alias: delete)"#;

fn workspaces_command(args: &[String]) -> Result<()> {
    use crate::rpc::pb;
    if wants_help(args) {
        println!("{WORKSPACE_HELP}");
        return Ok(());
    }
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let usage = "usage: vxc workspace <list [--all]|create <name> [--path DIR] [--kind coding|notebook|personal|custom] [--profile ID] [--instructions TEXT]|show <id>|remove <id>>";
    match sub {
        "list" => {
            let mut include_archived = false;
            for arg in args.iter().skip(1) {
                match arg.as_str() {
                    "--all" | "--archived" => include_archived = true,
                    other => {
                        return Err(ServiceError::invalid(format!(
                            "unexpected option '{other}'; usage: vxc workspace list [--all]"
                        )));
                    }
                }
            }
            let client = Client::connect()?;
            let res = (|| {
                let list = client.runtime.block_on(
                    client
                        .rpc
                        .workspace()
                        .list_workspaces(pb::ListWorkspacesRequest { include_archived }),
                )?;
                print_json(&list.workspaces);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        "create" => {
            let mut name = None::<String>;
            let mut root_path = None::<String>;
            let mut kind = pb::WorkspaceKind::Unspecified as i32;
            let mut default_profile_id = String::new();
            let mut description = String::new();
            let mut instructions = String::new();
            let rest = &args[1..];
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--path" | "-C" => {
                        i += 1;
                        let p = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--path requires a directory"))?;
                        let resolved = crate::domain::canonicalize_clean(Path::new(p))
                            .unwrap_or_else(|_| {
                                crate::domain::strip_windows_verbatim_prefix(PathBuf::from(p))
                            })
                            .to_string_lossy()
                            .into_owned();
                        root_path = Some(resolved);
                    }
                    "--kind" => {
                        i += 1;
                        let k = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--kind requires a value"))?;
                        kind = match k.to_ascii_lowercase().as_str() {
                            "coding" => pb::WorkspaceKind::Coding as i32,
                            "notebook" => pb::WorkspaceKind::Notebook as i32,
                            "personal" => pb::WorkspaceKind::Personal as i32,
                            "custom" => pb::WorkspaceKind::Custom as i32,
                            other => {
                                return Err(ServiceError::invalid(format!(
                                    "unknown workspace kind '{other}' (expected coding|notebook|personal|custom)"
                                )))
                            }
                        };
                    }
                    "--profile" => {
                        i += 1;
                        default_profile_id = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--profile requires an ID"))?
                            .clone();
                    }
                    "--description" => {
                        i += 1;
                        description = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--description requires text"))?
                            .clone();
                    }
                    "--instructions" => {
                        i += 1;
                        instructions = rest
                            .get(i)
                            .ok_or_else(|| ServiceError::invalid("--instructions requires text"))?
                            .clone();
                    }
                    arg if !arg.starts_with('-') && name.is_none() => {
                        name = Some(arg.to_string());
                    }
                    other => {
                        return Err(ServiceError::invalid(format!(
                            "unexpected argument '{other}'\n{usage}"
                        )));
                    }
                }
                i += 1;
            }
            let name = name.ok_or_else(|| ServiceError::invalid(usage))?;
            let client = Client::connect()?;
            let res = (|| {
                let ws = client
                    .runtime
                    .block_on(client.rpc.workspace().create_workspace(
                        pb::CreateWorkspaceRequest {
                            name,
                            kind,
                            description,
                            root_path,
                            default_profile_id,
                            default_model: None,
                            policy_override: None,
                            instructions,
                        },
                    ))?;
                print_json(&ws);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        "show" => {
            let id = args
                .get(1)
                .ok_or_else(|| ServiceError::invalid("usage: vxc workspace show <id>"))?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("usage: vxc workspace show <id>"));
            }
            let client = Client::connect()?;
            let res = (|| {
                let ws = client.runtime.block_on(
                    client
                        .rpc
                        .workspace()
                        .get_workspace(pb::WorkspaceRef { id: id.clone() }),
                )?;
                print_json(&ws);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        "remove" | "delete" => {
            let id = args
                .get(1)
                .ok_or_else(|| ServiceError::invalid("usage: vxc workspace remove <id>"))?;
            if args.len() > 2 {
                return Err(ServiceError::invalid("usage: vxc workspace remove <id>"));
            }
            let client = Client::connect()?;
            let res = (|| {
                client.runtime.block_on(
                    client
                        .rpc
                        .workspace()
                        .delete_workspace(pb::WorkspaceRef { id: id.clone() }),
                )?;
                print_json(&json!({"deleted": true, "workspace_id": id}));
                Ok(())
            })();
            let _ = client.close();
            res
        }
        _ => Err(ServiceError::invalid(usage)),
    }
}

const TRIGGER_HELP: &str = r#"vxc trigger COMMAND [ARGS]   (also: vxc triggers)

Inspect or manually fire autonomous cron/webhook triggers:
  list                                     list configured triggers as JSON
  fire <TRIGGER_ID>                        trigger an immediate run"#;

fn triggers_command(args: &[String]) -> Result<()> {
    if wants_help(args) {
        println!("{TRIGGER_HELP}");
        return Ok(());
    }
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            if args.len() > 1 {
                return Err(ServiceError::invalid("usage: vxc trigger list"));
            }
            let client = Client::connect()?;
            let res = (|| {
                let list =
                    client.runtime.block_on(client.rpc.trigger().list_triggers(
                        crate::rpc::pb::ListTriggersRequest { workspace_id: None },
                    ))?;
                print_json(&list.triggers);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        "fire" => {
            let id = args
                .get(1)
                .ok_or_else(|| ServiceError::invalid("usage: vxc trigger fire <trigger_id>"))?;
            if args.len() > 2 {
                return Err(ServiceError::invalid(
                    "usage: vxc trigger fire <trigger_id>",
                ));
            }
            let client = Client::connect()?;
            let res = (|| {
                let resp = client.runtime.block_on(
                    client
                        .rpc
                        .trigger()
                        .fire_trigger_now(crate::rpc::pb::TriggerRef { id: id.clone() }),
                )?;
                print_json(&resp);
                Ok(())
            })();
            let _ = client.close();
            res
        }
        _ => Err(ServiceError::invalid("usage: vxc trigger <list|fire <id>>")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_banner_contains_version_commit_and_build_time() {
        let banner = crate::build_info::help_banner();
        assert!(banner.starts_with(&format!(
            "volvoxcode {}",
            crate::build_info::display_version()
        )));
        assert!(banner.contains("commit: "));
        assert!(banner.contains("built: "));
    }

    #[test]
    fn familiar_flags_and_resume_overrides_are_preserved() {
        let mut options = PromptOptions::parse(&[
            "-m".into(),
            "selected".into(),
            "-p".into(),
            "--no-shell".into(),
            "--workers".into(),
            "4".into(),
            "--pace".into(),
            "high".into(),
            "question".into(),
        ])
        .unwrap();
        assert!(options.print);
        assert!(!options.yolo);
        assert_eq!(options.workers, Some(4));
        assert_eq!(options.pace, Some(crate::gemini::HumanPace::High));
        assert_eq!(options.words, vec!["question"]);
        let previous = options.agent_request("earlier".into(), None);
        assert!(previous.chat_only);
        let mut previous = previous;
        previous.model = Some("old".into());
        previous.no_shell = false;
        options.inherit(&previous).unwrap();
        assert_eq!(options.model.as_deref(), Some("selected"));
        assert!(options.no_shell);

        let dir = tempfile::tempdir().unwrap();
        // Default --agent policy is default_coding().
        let mut default_agent = PromptOptions::parse(&["--agent".into(), "task".into()]).unwrap();
        default_agent.load_saved_policy(dir.path());
        assert_eq!(
            default_agent.effective_policy(),
            crate::agent::sandbox::ExecutionPolicy::default_coding()
        );

        let prefs = crate::tui::preferences::Preferences::open(dir.path()).unwrap();
        let mut saved_pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        saved_pol.set_pack(crate::core::model::PACK_SHELL, false);
        saved_pol.set_pack(crate::core::model::PACK_DELEGATE, false);
        prefs.set_execution_policy(saved_pol.clone()).unwrap();

        let mut agent_opts = PromptOptions::parse(&["--agent".into(), "task".into()]).unwrap();
        agent_opts.load_saved_policy(dir.path());
        assert!(agent_opts.agent);
        assert!(!agent_opts.yolo);
        assert!(agent_opts.no_shell, "--agent must respect saved policy");
        let agent_req = agent_opts.agent_request("task".into(), None);
        assert!(!agent_req.chat_only);
        assert!(agent_req.no_shell);
        assert_eq!(agent_req.policy_override, Some(saved_pol));

        let mut yolo =
            PromptOptions::parse(&["--no-shell".into(), "--yolo".into(), "task".into()]).unwrap();
        yolo.load_saved_policy(dir.path());
        assert!(yolo.agent);
        assert!(yolo.yolo);
        assert!(!yolo.no_shell);
        let yolo_req = yolo.agent_request("task".into(), None);
        assert!(!yolo_req.chat_only);
        assert!(!yolo_req.no_shell);
        assert_eq!(
            yolo_req.policy_override,
            Some(crate::agent::sandbox::ExecutionPolicy::yolo())
        );
    }

    #[test]
    fn yolo_and_resume_preserve_saved_shell_rules() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = crate::tui::preferences::Preferences::open(dir.path()).unwrap();
        let rules = crate::agent::sandbox::ShellCommandRules {
            deny: vec!["git push".into(), r"regex:^git\s+.*commit\b".into()],
            ask: vec![],
            allow: vec!["git status".into()],
            unsandboxed_allow: vec![],
        };
        let mut pol = crate::agent::sandbox::ExecutionPolicy::default_coding();
        pol.set_pack(crate::core::model::PACK_SHELL, false);
        pol.approval.shell_rules = rules.clone();
        prefs.set_execution_policy(pol).unwrap();

        let mut yolo =
            PromptOptions::parse(&["--no-shell".into(), "--yolo".into(), "task".into()]).unwrap();
        yolo.load_saved_policy(dir.path());
        let yolo_req = yolo.agent_request("task".into(), None);
        let mut expected_yolo = crate::agent::sandbox::ExecutionPolicy::yolo();
        expected_yolo.approval.shell_rules = rules.clone();
        assert_eq!(yolo_req.policy_override, Some(expected_yolo));

        // Resuming an older turn whose stored policy lacked shell_rules must keep current saved shell_rules.
        let mut resumed = PromptOptions::parse(&["--agent".into()]).unwrap();
        resumed.load_saved_policy(dir.path());
        let mut stale_job = PromptOptions::default().agent_request("old".into(), None);
        stale_job.policy_override = Some(crate::agent::sandbox::ExecutionPolicy::read_only());
        resumed.inherit(&stale_job).unwrap();
        assert_eq!(resumed.effective_policy().approval.shell_rules, rules);
    }

    #[test]
    fn temporary_flags_persistence_and_resume_overrides_work() {
        let dir = tempfile::tempdir().unwrap();
        let prefs = crate::tui::preferences::Preferences::open(dir.path()).unwrap();

        // Default is non-temporary when nothing is saved.
        let mut default_opts = PromptOptions::parse(&["hello".into()]).unwrap();
        default_opts.load_saved_temporary(dir.path());
        assert!(!default_opts.temporary);

        // Saved temporary preference applies automatically unless overridden.
        prefs.set_temporary(true).unwrap();
        let mut saved_opts = PromptOptions::parse(&["hello".into()]).unwrap();
        saved_opts.load_saved_temporary(dir.path());
        assert!(saved_opts.temporary);
        assert!(saved_opts
            .agent_request("hello".into(), None)
            .is_temporary());

        // `--no-temp` has been removed; `--temp` explicitly enables temporary mode and marks override.
        assert!(PromptOptions::parse(&["--no-temp".into(), "hello".into()]).is_err());

        let temp_flag = PromptOptions::parse(&["--temp".into(), "hello".into()]).unwrap();
        assert!(temp_flag.temporary);
        assert!(temp_flag.overrides.contains("temporary"));

        // Resuming a normal (`SessionMode::Chat`) job while saved `/temp on` is active preserves
        // temporary mode so follow-ups never silently leak to server history.
        let mut normal_job = default_opts.agent_request("normal earlier".into(), None);
        normal_job.session_mode = SessionMode::Chat;
        let mut saved_resuming_normal = PromptOptions::parse(&[]).unwrap();
        saved_resuming_normal.load_saved_temporary(dir.path());
        saved_resuming_normal.inherit(&normal_job).unwrap();
        assert!(saved_resuming_normal.temporary);

        // Explicit `--temp` enables temporary mode when resuming a normal job even when saved pref is off.
        prefs.set_temporary(false).unwrap();
        let mut temp_job = saved_opts.agent_request("temp earlier".into(), None);
        temp_job.session_mode = SessionMode::Temporary;
        let mut forced_temp_on_normal = PromptOptions::parse(&["--temp".into()]).unwrap();
        forced_temp_on_normal.load_saved_temporary(dir.path());
        forced_temp_on_normal.inherit(&normal_job).unwrap();
        assert!(forced_temp_on_normal.temporary);

        // When saved preference is `/temp off`, resuming a `[temp]` job still keeps it temporary,
        // even if `"temporary"` was somehow in `overrides` with `temporary == false`.
        let mut off_resuming_temp = PromptOptions::parse(&[]).unwrap();
        off_resuming_temp.load_saved_temporary(dir.path());
        off_resuming_temp.inherit(&temp_job).unwrap();
        assert!(off_resuming_temp.temporary);

        let mut overridden_false_resuming_temp = PromptOptions::parse(&[]).unwrap();
        overridden_false_resuming_temp
            .overrides
            .insert("temporary".into());
        overridden_false_resuming_temp.temporary = false;
        overridden_false_resuming_temp.inherit(&temp_job).unwrap();
        assert!(overridden_false_resuming_temp.temporary);

        // `--session` mode auto-detection distinguishes `temporary` vs `chat` sessions cleanly
        // via `SessionService.GetSession` (`pb::SessionMode`), and `resolve_chat_temporary`
        // intentionally ignores saved `/temp on` when an explicit `--session` is provided.
        let chat_session = crate::rpc::pb::ProviderSession {
            id: "sess-chat".into(),
            mode: crate::rpc::pb::ProviderSessionMode::Chat as i32,
            ..Default::default()
        };
        let temp_session = crate::rpc::pb::ProviderSession {
            id: "sess-temp".into(),
            mode: crate::rpc::pb::ProviderSessionMode::Temporary as i32,
            ..Default::default()
        };
        assert_eq!(session_is_temporary(&chat_session), Some(false));
        assert_eq!(session_is_temporary(&temp_session), Some(true));
        assert_eq!(
            session_is_temporary(&crate::rpc::pb::ProviderSession::default()),
            None
        );

        let fetch_session = |sid: &str| match sid {
            "sess-chat" => Ok(chat_session.clone()),
            "sess-temp" => Ok(temp_session.clone()),
            _ => Err(ServiceError::new(
                ErrorCode::NotFound,
                "store",
                "session not found",
            )),
        };

        prefs.set_temporary(true).unwrap();
        let mut chat_no_session = PromptOptions::parse(&["hello".into()]).unwrap();
        chat_no_session.resolve_chat_temporary(dir.path(), |_| {
            panic!("sessions endpoint must not be queried without --session")
        });
        assert!(chat_no_session.temporary);

        let mut chat_explicit_normal_session =
            PromptOptions::parse(&["--session".into(), "sess-chat".into(), "hello".into()])
                .unwrap();
        chat_explicit_normal_session.resolve_chat_temporary(dir.path(), fetch_session);
        assert!(
            !chat_explicit_normal_session.temporary,
            "explicit --session for a normal chat session must ignore saved /temp on"
        );

        prefs.set_temporary(false).unwrap();
        let mut chat_explicit_temp_session =
            PromptOptions::parse(&["--session".into(), "sess-temp".into(), "hello".into()])
                .unwrap();
        chat_explicit_temp_session.resolve_chat_temporary(dir.path(), fetch_session);
        assert!(
            chat_explicit_temp_session.temporary,
            "explicit --session for a temporary session must adopt temporary mode"
        );

        // Hints attach on temporary-capability errors (both sync UnsupportedCapability and wrapped
        // agent Internal errors), distinguishing saved `/temp on` from explicit `--temp` CLI flag,
        // and never fire on unrelated capability failures like image generation.
        let err = ServiceError::new(
            ErrorCode::Internal,
            "agent",
            "agent ended as failed: provider 'claude-web' does not support temporary sessions",
        );
        let hinted_saved = with_temporary_unsupported_hint(err.clone(), true, false);
        assert!(hinted_saved.message.contains("/temp off"));
        assert!(!hinted_saved.message.contains("omit `--temp`"));
        let hinted_cli = with_temporary_unsupported_hint(err.clone(), true, true);
        assert!(hinted_cli.message.contains("omit `--temp`"));
        assert!(!hinted_cli.message.contains("disable saved temporary mode"));
        let unhinted = with_temporary_unsupported_hint(err, false, false);
        assert!(!unhinted.message.contains("Hint:"));

        let sync_temp_err = ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "prepare",
            "provider 'claude-web' does not support temporary sessions",
        );
        assert!(
            with_temporary_unsupported_hint(sync_temp_err.clone(), true, false)
                .message
                .contains("/temp off")
        );
        assert!(with_temporary_unsupported_hint(sync_temp_err, true, true)
            .message
            .contains("omit `--temp`"));

        let control_err = ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "backend",
            "unsupported capability: temporary chat control unavailable",
        );
        assert!(with_temporary_unsupported_hint(control_err, true, false)
            .message
            .contains("/temp off"));

        let unrelated_image_err = ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "download",
            "provider 'chatgpt-web' does not support image generation",
        );
        let untouched_image_err = with_temporary_unsupported_hint(unrelated_image_err, true, false);
        assert!(!untouched_image_err.message.contains("Hint:"));

        let unrelated_upload_err = ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "upload",
            "provider 'custom' does not support file uploads",
        );
        assert!(
            !with_temporary_unsupported_hint(unrelated_upload_err, true, true)
                .message
                .contains("Hint:")
        );
    }

    #[test]
    fn provider_flag_parses_and_resolves_ready_account_or_validates_mismatch() {
        let mut opts =
            PromptOptions::parse(&["--provider".into(), "claude-web".into(), "hello".into()])
                .unwrap();
        assert_eq!(opts.provider.as_deref(), Some("claude-web"));
        assert!(opts.overrides.contains("provider"));

        let accounts = vec![
            json!({"id": "gemini-alice", "provider": "gemini-web", "state": "ready", "identity": "alice@example.com"}),
            json!({"id": "gemini-bob", "provider": "gemini-web", "state": "ready", "identity": "bob@example.com"}),
            json!({"id": "claude-auth", "provider": "claude-web", "state": "auth_required"}),
            json!({"id": "claude-ready", "provider": "claude-web", "state": "ready"}),
        ];
        let providers = vec![
            json!({"id": "gemini-web", "name": "Gemini Web"}),
            json!({"id": "claude-web", "name": "Claude Web"}),
            json!({"id": "chatgpt-web", "name": "ChatGPT Web"}),
        ];
        resolve_account_from_lists(
            &mut opts.account,
            &mut opts.provider,
            &mut opts.provider_name,
            opts.overrides.contains("account"),
            opts.overrides.contains("provider"),
            Some("gemini-bob"),
            &accounts,
            &providers,
        )
        .unwrap();
        assert_eq!(opts.account, "claude-ready");
        assert_eq!(opts.provider_name.as_deref(), Some("Claude Web"));

        // Omitting both --provider and --account uses the daemon active account.
        let mut default_opts = PromptOptions::parse(&["hello".into()]).unwrap();
        resolve_account_from_lists(
            &mut default_opts.account,
            &mut default_opts.provider,
            &mut default_opts.provider_name,
            false,
            false,
            Some("gemini-bob"),
            &accounts,
            &providers,
        )
        .unwrap();
        assert_eq!(default_opts.account, "gemini-bob");
        assert_eq!(default_opts.provider.as_deref(), Some("gemini-web"));

        // --account resolves email and slot queries to canonical account id.
        let mut by_email =
            PromptOptions::parse(&["--account".into(), "alice@example.com".into()]).unwrap();
        resolve_account_from_lists(
            &mut by_email.account,
            &mut by_email.provider,
            &mut by_email.provider_name,
            true,
            false,
            Some("gemini-bob"),
            &accounts,
            &providers,
        )
        .unwrap();
        assert_eq!(by_email.account, "gemini-alice");

        let mut by_localpart = PromptOptions::parse(&["--account".into(), "bob".into()]).unwrap();
        resolve_account_from_lists(
            &mut by_localpart.account,
            &mut by_localpart.provider,
            &mut by_localpart.provider_name,
            true,
            false,
            Some("gemini-alice"),
            &accounts,
            &providers,
        )
        .unwrap();
        assert_eq!(by_localpart.account, "gemini-bob");

        // Both --provider and --account matching works; mismatch errors cleanly.
        let mut both_ok = PromptOptions::parse(&[
            "--provider".into(),
            "claude-web".into(),
            "--account".into(),
            "claude-auth".into(),
        ])
        .unwrap();
        resolve_account_from_lists(
            &mut both_ok.account,
            &mut both_ok.provider,
            &mut both_ok.provider_name,
            true,
            true,
            None,
            &accounts,
            &providers,
        )
        .unwrap();
        assert_eq!(both_ok.account, "claude-auth");

        let mut mismatch = PromptOptions::parse(&[
            "--provider".into(),
            "claude-web".into(),
            "--account".into(),
            "gemini-alice".into(),
        ])
        .unwrap();
        let err = resolve_account_from_lists(
            &mut mismatch.account,
            &mut mismatch.provider,
            &mut mismatch.provider_name,
            true,
            true,
            None,
            &accounts,
            &providers,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest);

        // Registered provider with no account reports setup command.
        let mut missing_acct =
            PromptOptions::parse(&["--provider".into(), "chatgpt-web".into()]).unwrap();
        let err = resolve_account_from_lists(
            &mut missing_acct.account,
            &mut missing_acct.provider,
            &mut missing_acct.provider_name,
            false,
            true,
            None,
            &accounts,
            &providers,
        )
        .unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);
        assert!(err.message.contains("account login --provider chatgpt-web"));

        // First run with zero configured accounts leaves account and provider empty
        // instead of implicitly selecting gemini-web.
        let mut fresh_opts = PromptOptions::parse(&[]).unwrap();
        resolve_account_from_lists(
            &mut fresh_opts.account,
            &mut fresh_opts.provider,
            &mut fresh_opts.provider_name,
            false,
            false,
            None,
            &[],
            &providers,
        )
        .unwrap();
        assert!(fresh_opts.account.is_empty());
        assert!(fresh_opts.provider.is_none());
        assert!(fresh_opts.provider_name.is_none());
    }

    #[test]
    fn providers_add_helper_resolves_relative_scripts_dir_and_directory_path() {
        let dir = tempfile::tempdir().unwrap();
        let provider_dir = dir.path().join("claude-web");
        std::fs::create_dir_all(provider_dir.join("scripts")).unwrap();
        std::fs::write(provider_dir.join("scripts/driver.js"), "() => ({})").unwrap();
        let manifest_path = provider_dir.join("provider.json");
        assert_ne!(std::env::current_dir().unwrap(), provider_dir);
        let expected_scripts =
            crate::domain::canonicalize_clean(&provider_dir.join("scripts")).unwrap();
        for scripts_dir in [None, Some("scripts")] {
            std::fs::write(
                &manifest_path,
                serde_json::to_string(&json!({
                    "id": "claude-web",
                    "name": "Claude Web",
                    "entry_url": "https://claude.ai/new",
                    "scripts_dir": scripts_dir,
                }))
                .unwrap(),
            )
            .unwrap();
            let value = read_provider_manifest_for_add(&manifest_path).unwrap();
            assert_eq!(value["scripts_dir"].as_str(), expected_scripts.to_str());
            assert_eq!(value["scripts"]["driver.js"].as_str(), Some("() => ({})"));

            // Passing the provider directory directly also works.
            let from_dir = read_provider_manifest_for_add(&provider_dir).unwrap();
            assert_eq!(from_dir["scripts_dir"].as_str(), expected_scripts.to_str());
            assert_eq!(
                from_dir["scripts"]["driver.js"].as_str(),
                Some("() => ({})")
            );
        }
    }

    #[test]
    fn providers_add_preserves_absolute_scripts_dir_and_inline_scripts() {
        let dir = tempfile::tempdir().unwrap();
        let provider_dir = dir.path().join("provider");
        let scripts_dir = dir.path().join("shared-scripts");
        fs::create_dir_all(&provider_dir).unwrap();
        fs::create_dir_all(&scripts_dir).unwrap();
        fs::write(scripts_dir.join("driver.js"), "() => 'disk'").unwrap();
        fs::write(
            provider_dir.join("provider.json"),
            serde_json::to_string(&json!({
                "id": "test-web",
                "name": "Test Web",
                "scripts_dir": scripts_dir,
                "scripts": {"driver.js": "() => 'inline'"},
            }))
            .unwrap(),
        )
        .unwrap();

        let value = read_provider_manifest_for_add(&provider_dir).unwrap();
        assert_eq!(value["scripts_dir"].as_str(), scripts_dir.to_str());
        assert_eq!(
            value["scripts"]["driver.js"].as_str(),
            Some("() => 'inline'")
        );
    }

    #[test]
    fn provider_attach_and_login_parsers_handle_optional_target_and_flags() {
        assert_eq!(
            parse_attach_args(&["9222".into()]).unwrap(),
            (None, None, 9222)
        );
        assert_eq!(
            parse_attach_args(&["--provider".into(), "claude-web".into(), "9223".into()]).unwrap(),
            (None, Some("claude-web".into()), 9223)
        );
        assert_eq!(
            parse_attach_args(&["gemini-web".into(), "9224".into()]).unwrap(),
            (Some("gemini-web".into()), None, 9224)
        );
        assert_eq!(
            parse_login_args(&["claude-web".into()]).unwrap(),
            (Some("claude-web".into()), None)
        );
        assert_eq!(
            parse_login_args(&["--provider".into(), "chatgpt-web".into()]).unwrap(),
            (None, Some("chatgpt-web".into()))
        );
        assert_eq!(
            parse_providers_add_args(&["./providers/claude-web".into(), "--login".into(),])
                .unwrap(),
            ("./providers/claude-web".into(), true)
        );
    }

    #[test]
    fn pair_args_parse_flags_scopes_and_reject_unknown_options() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_pair_args(&[]).unwrap(),
            PairArgs {
                label: "Paired Device".into(),
                workspace_ids: vec![],
                allow_approvals: true,
                allow_admin: false,
            }
        );
        assert_eq!(
            parse_pair_args(&s(&["phone"])).unwrap(),
            PairArgs {
                label: "phone".into(),
                workspace_ids: vec![],
                allow_approvals: true,
                allow_admin: false,
            }
        );
        assert_eq!(
            parse_pair_args(&s(&[
                "--label",
                "Work Laptop",
                "--workspace",
                "ws_personal",
                "--workspace",
                "ws_coding",
                "--workspace",
                "ws_personal",
                "--no-approvals",
                "--admin",
            ]))
            .unwrap(),
            PairArgs {
                label: "Work Laptop".into(),
                workspace_ids: vec!["ws_personal".into(), "ws_coding".into()],
                allow_approvals: false,
                allow_admin: true,
            }
        );
        assert!(parse_pair_args(&s(&["--bogus"])).is_err());
        assert!(parse_pair_args(&s(&["--label"])).is_err());
        assert!(parse_pair_args(&s(&["--workspace"])).is_err());
        assert!(parse_pair_args(&s(&["--workspace", "bad id"])).is_err());
        assert!(wants_help(&s(&["--help"])));
        assert!(wants_help(&s(&["list", "-h"])));
        assert!(!wants_help(&s(&["--", "--help"])));
        assert!(wants_flag_help(&s(&["--help"])));
        assert!(!wants_flag_help(&s(&["help"])));
        assert!(!wants_flag_help(&s(&["--", "--help"])));
    }

    #[test]
    fn test_client_identity_and_version() {
        let v = crate::build_info::client_version();
        assert!(v.starts_with(&format!(
            "volvoxcode {} ",
            crate::build_info::display_version()
        )));

        let id = client_identity();
        assert!(!id.is_empty());
        assert!(!id.contains('\n') && !id.contains('\r'));
    }

    #[test]
    fn agent_approval_mode_and_batch_yn_helpers_work() {
        let agent_opts = PromptOptions::parse(&["--agent".into(), "task".into()]).unwrap();
        let ask_req = agent_opts.agent_request("task".into(), None);
        assert!(ask_req
            .policy_override
            .as_ref()
            .is_some_and(|p| !p.is_yolo()));
        assert!(!ask_req.chat_only);

        let yolo_opts = PromptOptions::parse(&["--yolo".into(), "task".into()]).unwrap();
        let auto_req = yolo_opts.agent_request("task".into(), None);
        assert!(auto_req
            .policy_override
            .as_ref()
            .is_some_and(|p| p.is_yolo()));

        let chat_opts = PromptOptions::parse(&["task".into()]).unwrap();
        let chat_req = chat_opts.agent_request("task".into(), None);
        assert!(chat_req.policy_override.is_none());
        assert!(chat_req.chat_only);

        let mut resumed_yolo = PromptOptions::parse(&[]).unwrap();
        resumed_yolo.inherit(&auto_req).unwrap();
        assert!(resumed_yolo.agent && resumed_yolo.yolo);

        let mut resumed_no_shell = PromptOptions::parse(&["--no-shell".into()]).unwrap();
        resumed_no_shell.inherit(&auto_req).unwrap();
        assert!(resumed_no_shell.agent);
        assert!(
            !resumed_no_shell.yolo,
            "explicit --no-shell override must not inherit --yolo"
        );

        let mut resumed_perms = PromptOptions::parse(&[]).unwrap();
        resumed_perms.overrides.insert("policy".into());
        resumed_perms.inherit(&auto_req).unwrap();
        assert!(
            !resumed_perms.yolo,
            "explicit policy override must not inherit --yolo"
        );

        let mut resumed_ask = PromptOptions::parse(&[]).unwrap();
        resumed_ask.inherit(&ask_req).unwrap();
        assert!(resumed_ask.agent && !resumed_ask.yolo);

        assert_eq!(parse_approval_answer("y"), Some(true));
        assert_eq!(parse_approval_answer(" Y\n"), Some(true));
        assert_eq!(parse_approval_answer("Yes"), Some(true));
        assert_eq!(parse_approval_answer("n"), Some(false));
        assert_eq!(parse_approval_answer("NO"), Some(false));
        assert_eq!(parse_approval_answer(""), Some(false));
        assert_eq!(parse_approval_answer("   \r\n"), Some(false));
        assert_eq!(parse_approval_answer("maybe"), None);
        assert_eq!(parse_approval_answer("yy"), None);

        let batch = format_tool_approval_batch(
            &json!(2),
            &json!([
                {
                    "tool": "edit_file",
                    "args": {"path": "src/lib.rs", "old_text": "foo()", "new_text": "bar()"}
                },
                {
                    "tool": "run_shell",
                    "args": {"command": "cargo test --lib"}
                },
                {
                    "tool": "write_file",
                    "args": {"path": "README.md", "content": "hello\nworld"}
                }
            ]),
            Some("worker: inspect"),
        );
        assert!(batch.contains("[tool approval required · worker: inspect · step 2 · 3 tool(s)]"));
        assert!(batch.contains("[1/3] edit_file: src/lib.rs"));
        assert!(batch.contains("- foo()"));
        assert!(batch.contains("+ bar()"));
        assert!(batch.contains("[2/3] run_shell"));
        assert!(batch.contains("$ cargo test --lib"));
        assert!(batch.contains("[3/3] write_file: README.md (2 lines, 11 bytes)"));
    }

    #[test]
    fn account_help_and_offline_validation_reject_bad_args_before_connect() {
        let s = |vals: &[&str]| vals.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>();

        // `--help` in any position on `account` prints help without touching a daemon.
        assert!(account_command(&s(&["rename", "work", "--help"])).is_ok());
        assert!(account_command(&s(&["add", "--help"])).is_ok());
        assert!(account_command(&s(&["view", "-h"])).is_ok());

        // Invalid subcommands / missing args fail with InvalidRequest before Client::connect().
        for err in [
            account_command(&s(&["bogus"])).unwrap_err(),
            account_command(&s(&["rename", "work"])).unwrap_err(),
            account_command(&s(&["remove"])).unwrap_err(),
            provider_command(&s(&["bogus"])).unwrap_err(),
            provider_command(&s(&["remove"])).unwrap_err(),
            token_command(&s(&["bogus"])).unwrap_err(),
            token_command(&s(&["revoke"])).unwrap_err(),
            workspaces_command(&s(&["bogus"])).unwrap_err(),
            workspaces_command(&s(&["show"])).unwrap_err(),
            triggers_command(&s(&["bogus"])).unwrap_err(),
            triggers_command(&s(&["fire"])).unwrap_err(),
            model_command(&s(&["unexpected-arg"])).unwrap_err(),
        ] {
            assert_eq!(err.code, ErrorCode::InvalidRequest, "{}", err.message);
        }
    }

    #[test]
    fn extract_latest_idle_response_preserves_text_across_metadata_item_without_crossing_turns() {
        use crate::rpc::pb;
        let text_part = |s: &str| pb::ContentPart {
            kind: Some(pb::content_part::Kind::Text(s.into())),
        };
        let items = vec![
            pb::TimelineItem {
                id: "ti_1".into(),
                session_id: "ses".into(),
                seq: 1,
                run_id: Some("run_1".into()),
                created_at_ms: 1,
                body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                    origin: None,
                    parts: vec![text_part("turn 1")],
                    steered: false,
                })),
            },
            pb::TimelineItem {
                id: "ti_2".into(),
                session_id: "ses".into(),
                seq: 2,
                run_id: Some("run_1".into()),
                created_at_ms: 2,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![text_part("Updating it now.")],
                        ..Default::default()
                    },
                )),
            },
            pb::TimelineItem {
                id: "ti_3".into(),
                session_id: "ses".into(),
                seq: 3,
                run_id: Some("run_1".into()),
                created_at_ms: 3,
                body: Some(pb::timeline_item::Body::AssistantMessage(
                    pb::AssistantMessageItem {
                        parts: vec![],
                        files_changed: vec!["a.txt".into()],
                        ..Default::default()
                    },
                )),
            },
        ];
        assert_eq!(
            extract_latest_idle_response(&items, None),
            ("Updating it now.".into(), vec!["a.txt".into()])
        );

        let mut two_turns = items;
        two_turns.push(pb::TimelineItem {
            id: "ti_4".into(),
            session_id: "ses".into(),
            seq: 4,
            run_id: Some("run_2".into()),
            created_at_ms: 4,
            body: Some(pb::timeline_item::Body::UserMessage(pb::UserMessageItem {
                origin: None,
                parts: vec![text_part("turn 2")],
                steered: false,
            })),
        });
        two_turns.push(pb::TimelineItem {
            id: "ti_5".into(),
            session_id: "ses".into(),
            seq: 5,
            run_id: Some("run_2".into()),
            created_at_ms: 5,
            body: Some(pb::timeline_item::Body::AssistantMessage(
                pb::AssistantMessageItem {
                    parts: vec![],
                    files_changed: vec!["b.txt".into()],
                    ..Default::default()
                },
            )),
        });
        assert_eq!(
            extract_latest_idle_response(&two_turns, None),
            (String::new(), vec!["b.txt".into()])
        );
    }
}
