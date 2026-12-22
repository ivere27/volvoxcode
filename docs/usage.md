# Usage and Configuration

## Quick Start

[Install volvoxcode](building.md), then run in your project directory:

```sh
vxc          # Chat mode (default: direct chat, no tool overhead)
vxc --temp   # Ephemeral session for this run (no server history, stats-only CoT)
vxc --agent  # Agent mode (coding tools with interactive Y/N approval & /permissions)
vxc --yolo   # Agent mode with all permissions auto-approved
```

Use `/provider` to configure an API provider (OpenAI, Anthropic, Gemini, or any OpenAI-compatible endpoint) or `/account login` to sign in to a web provider in Chrome. Press `Shift+Tab` to toggle between Chat and Agent mode, or use `/mode` (`/mode chat`, `/mode agent`, `/mode yolo`), `/temp` (`/temp on` / `/temp off`), and `/workspace` to switch workspace context at runtime. For custom providers, see [provider setup](../providers/README.md).

## CLI & Non-Interactive Commands

```sh
vxc --agent -C ./project 'Investigate the failing tests'
vxc exec --yolo --json -C ./project 'Fix the reported bug'
vxc --last -C ./project
vxc exec --resume SESSION_ID 'Add a regression test'
vxc session list
vxc session follow SESSION_ID
vxc workspace list
vxc workspace create "Research Notes" --kind notebook --profile notebook
```

Common flags: `--agent`, `--yolo`, `--chat`, `--temp`, `-m/--model`, `--thinking`, `-C/--cd`, `-c/--continue`, `--resume`, `--workers`, `--no-shell`, `--json`, `--connect`. Use `vxc --help` for the full command reference.

## Terminal Controls

| Command or key | Action |
|---|---|
| `/mode [chat\|agent\|yolo]` | Switch between Chat (next turn), Agent (Y/N review), and YOLO (unrestricted, live mid-turn) modes |
| `/sandbox [status\|help\|default\|auto\|read-only\|strict\|net off\|allowlist\|public]` | Open sandbox picker or switch OS sandbox & unified shell/`web_fetch` network presets (live mid-turn) |
| `/temp [on\|off]` | Toggle ephemeral mode (no provider chat history; stats-only CoT on disk) |
| `/workspace` (`/ws`) | Switch active workspace (coding repos, notebooks, personal workspace) |
| `/model` / `/model refresh` | Pick model & thinking level, or refresh models from provider |
| `/provider` | Add, edit, test, select, or remove API and web providers |
| `/account [TARGET\|login\|view\|hide\|refresh\|status\|add\|rename\|remove\|clear-history]` | Switch or manage accounts and their web browser sessions (`1 Account = 1 Chrome Profile = 1 Port`) |
| `/permissions [readonly\|strict\|default\|auto\|all\|rules\|allow\|deny\|rm-allow\|rm-deny]` | Toggle tool packs (`read`, `ast`, `edit`, `shell`, `browser`, `subagent`), per-pack/tool `+/-auto:` & `+/-deny:`, and shell rules (live across main & subagents; aliases `/permission`, `/perm`) |
| `/subagent` (`/sa`) `[status\|route\|limit\|fallback\|reset]` | Open the 4-mode subagent config overlay (`explore`/`review`/`verify`/`edit`) or configure per-mode routing, `max_steps`, `idle`/`grace` timeouts, stuck limits, and retention in `settings.json` |
| `/thoughts [all\|search\|stats\|display\|retention\|prune]` | Browse, search, configure, or prune Chain-of-Thought records |
| `/browser COMMAND` | Control external web pages interactively (`/browser help` lists commands) |
| `/usage [full]` | Show token usage and provider rate/quota status (default updates status bar & toast; `full` prints to transcript) |
| `/cache [prune [DAYS] [--dry-run]]` | Inspect or clean local cache and artifact blobs (default: 7 days) |
| `/status` | Refresh daemon, workspace, and provider health |
| `/resume [ID]` | Browse or resume saved sessions in the current workspace |
| `/new`, `/clear` | Start a new session; `/clear` also clears the transcript |
| `/theme [ID]` | Pick and save a [theme](themes.md) |
| `/copy`, left mouse drag | Copy the last response or selected transcript text |
| Enter while running | Steer the active run immediately (optionally with `@[file]`) |
| Esc / Ctrl-C | Cancel active work or selection; Ctrl-C clears an idle draft, then exits on a second press |
| Tab / Shift-Tab | Complete `/command` or `@[path]` mention / toggle Chat & Agent mode |
| Alt-Enter / Shift-Enter / Ctrl-J | Insert a newline |
| Alt-T / Alt-Shift-T / Ctrl-O | Toggle latest thought / toggle global thought display / fullscreen inspector zoom (Master-Detail 2-pane Activity Tree + Detail at width ≥ 100; click a subagent row in the bottom bar to jump & expand) |
| `?` / `!` | Toggle shortcuts panel / alerts panel (when input is empty) |

## Native Attachments, Hybrid AST Diffs, and Accounts

```sh
vxc -C ./project --file ./notes.txt
vxc exec -C ./project 'Implement @[docs/spec.md] and @[design notes.txt]'
vxc exec -C ./project 'Attach multiple files with @[proto/*] or @[proto/**/*.proto]'
vxc exec -C ./project 'Review @[git:diff+], @[git:diff proto/], or @[git:staged+ docs/*.md] and suggest tests'
vxc exec -C ./project 'Review @[git:head~1+ **/*.md] with AST context'
vxc exec -C ./project 'Analyze @[thoughts:last]'
vxc image 'Draw a minimalist gear icon'
vxc artifact get gemini ARTIFACT_ID ./result.webp
vxc account list
vxc account add gemini-web --id work --label "Work"
vxc account rename work "Team"
vxc account use work
vxc account login work
vxc account view work
```

- Canonical attachment syntax is `@[path]` (identical to Antigravity CLI, so prompts copy-paste cleanly in both directions): `@[src/input.rs]`, `@[src/main.rs:120-180]`, `@[src/main.rs:120]`, `@[docs/my spec.md]`, `@[app/[id]/page.tsx]`, `@[~/notes.md]`, `@[proto/*]`, `@[proto/**/*.proto]`, `@[git:diff]`, `@[git:diff+]`, `@[git:staged]`, `@[git:staged+]`, `@[git:head]`, `@[git:head~1+]`, `@[git:diff proto/]`, `@[git:staged+ *.md]`, `@[git:staged+ **/*.md]`, `@[git:staged+ docs/*.md]`, `@[thoughts:last]`, `--file PATH`, and `-i/--image PATH` (up to `100 MiB` per file, max 30 files per conversation).
- Line-range attachments (`@[path:START-END]` or `@[path:LINE]`, 1-based inclusive; bare `@path:START-END` also promotes) attach only the selected lines with a `# path:range` header and original line numbers. An existing file whose literal name contains `:START-END` or `:LINE` takes precedence; binary files and out-of-bounds ranges report an error/warning.
- Glob pathspecs follow standard glob semantics (`--glob-pathspecs`) across all file and git mentions (`diff`, `staged`, `<commit>`, with or without `+`): `*.md` matches root only, `**/*.md` matches root and all subdirectories, `docs/*.md` matches direct children of `docs/`, and `docs/**/*.md` matches `docs/` recursively. Typing a glob in the TUI previews both the match count and matching file list.
- Escape literal `@[...]` text with `@@[example.md]`. Directly typed bare `@path` tokens (including typing `@` then pasting an existing file path) attach and promote to `@[path]`; `@` inside pasted text is ignored so pasted code/logs with `@username` or `@types/node` stay literal (explicit `@[...]` inside pasted text still attaches).
- `@[git:*+]` mentions run the **[3-Layer Hybrid Git+AST Diff pipeline](git-diff-hybrid.md)** (Layer 1 upfront symbol index, Layer 2 Tree-sitter enclosing definition expansion, Layer 3 LSP-free 1-hop external type/signature context).
- Unresolvable directly typed `@[...]` or virtual (`git:`/`thoughts:`) mentions log a warning and stay literal so your prompt still sends.

## Remote Control, Channels, and Triggers

### Remote Server & Scoped Pairing

```sh
# Host workstation:
vxc server 0.0.0.0:50051

# Create a scoped token for a remote device or workspace:
vxc pair --label "phone" --workspace ws_personal
vxc token list
vxc token revoke <PRINCIPAL_ID>

# Connect from another machine:
vxc connect https://<HOST>:50051 --token <TOKEN>
```

### Telegram & Slack Channel Adapters

Run channel adapters against a local or remote daemon (uses `VOLVOXCODE_*` environment variables and default-deny chat/user allowlists):

```sh
# Telegram
export VOLVOXCODE_TELEGRAM_BOT_TOKEN='...'
export VOLVOXCODE_TELEGRAM_ALLOWED_USERS='123456789'
vxc channel telegram

# Slack (Socket Mode)
export VOLVOXCODE_SLACK_BOT_TOKEN='xoxb-...'
export VOLVOXCODE_SLACK_APP_TOKEN='xapp-...'
export VOLVOXCODE_SLACK_ALLOWED_USERS='U01234567'
vxc channel slack
```

Tool approvals and `ask_user` prompts appear simultaneously in your TUI and bound Telegram/Slack chats — whoever responds first resolves the interaction atomically.

### Autonomous Triggers (Cron & Webhooks)

```sh
vxc trigger list
vxc trigger fire <TRIGGER_ID>
```

Cron triggers use standard 5-field UTC expressions (`min hour dom mon dow`). Webhook triggers receive `POST /webhooks/<slug>` on `vxc server` and require a `SecretStore`-backed `webhook_secret_ref` verified via `X-Hub-Signature-256` (HMAC-SHA256) or `Authorization: Bearer`.

## Local Daemon & Diagnostics

Run `vxc` in any directory to join the shared local daemon, or run `vxc daemon` to keep sessions alive between CLI invocations.

- `/status`, `vxc status`, and `vxc doctor [--live]` report daemon PID, version, uptime, connected clients, and provider health.
- `/debug info` or `/debug trace` writes structured TUI diagnostic logs; `/debug off` stops logging.
- Cache maintenance runs automatically every 6 hours (7-day default retention) and manually via `vxc cache [prune [DAYS] [--dry-run]]`.

## Chain-of-Thought (`/thoughts` & `vxc thought`)

API providers exposing reasoning streams (`Anthropic`, `Gemini`, `OpenAI-compatible`) display compact summaries in `minimal` mode and record structured reasoning with 3-way latency (`thinking_ms`, `answer_ms`, `tools_ms`). See [Data Storage, Privacy, and Retention Policy](data-policy.md) for retention and `/temp` stats-only privacy guarantees.

## Provider Gateway, Tool Integrations & MCP

```sh
# Terminal A
vxc server 127.0.0.1:50051
# Terminal B
export VOLVOXCODE_TOKEN='TOKEN_PRINTED_BY_SERVER'
vxc integrate opencode --install ./opencode.json
vxc integrate codex
vxc integrate claude
vxc integrate antigravity
vxc integrate mcp
vxc mcp
```

The HTTPS gateway exposes OpenAI Chat/Responses, Anthropic Messages, and Gemini `/v1/*` routes on the same TLS port with bearer authentication.

## Environment Variables

| Variable | Purpose |
|---|---|
| `VOLVOXCODE_HOME` | State directory and local daemon identity; default `~/.volvoxcode` |
| `VOLVOXCODE_TOKEN` | Network server/connection token; ignored by local IPC |
| `CHROME_BIN` | Chrome/Chromium executable path |
| `VOLVOXCODE_ALLOW_PRIVATE_FETCH` | `1` enables [private/local browsing](tools.md#web-and-browser-tools) |
| `VOLVOXCODE_PATCH_BUDGET_KIB` | Advisory KiB warning threshold for `@git:*+` hybrid diffs (default `512`) |
| `VOLVOXCODE_SEND_HOST_IDENTITY` | `1` opts in to sending `USER@HOST` in RPC client metadata (default: anonymous `volvoxcode (<os>)`) |
| `VOLVOXCODE_NO_NOTICE` | `1` disables optional startup tips in the interactive TUI |
| `VOLVOXCODE_TELEGRAM_BOT_TOKEN` / `VOLVOXCODE_TELEGRAM_ALLOWED_USERS` | Telegram bot token and comma-separated allowlisted user IDs |
| `VOLVOXCODE_SLACK_BOT_TOKEN` / `VOLVOXCODE_SLACK_APP_TOKEN` / `VOLVOXCODE_SLACK_ALLOWED_USERS` | Slack Socket Mode credentials and comma-separated allowlisted user IDs |

## Execution and Data Handling

- **Approval & Permissions**: Chat mode runs without workspace tools. Agent mode (`--agent`) prompts for interactive batch approval (`AllowOnce`, `AllowSession`, `AllowWorkspace`, or `Deny`) on state-changing tool calls unless explicitly auto-approved in `/permissions` or shell allow rules. `--yolo` auto-executes all enabled packs without prompting. Always run untrusted tasks inside a disposable workspace or container; a git worktree isolates repository branches, not OS processes.
- **Provider data**: Prompts, files read by tools, command output, and attachments are sent only to the provider you configure under that provider's terms and retention policies.
- **Local records**: Sessions, timeline items, thoughts, artifacts, secrets, and Chrome profiles stay under `VOLVOXCODE_HOME`. Never share profiles, cookies, `secrets.json`, or bearer tokens.

## Service Terms

Unofficial and unaffiliated with Google, OpenAI, or Anthropic. Provided as-is, with no warranty or author liability; you are responsible for provider-term compliance.
