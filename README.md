# volvoxcode (`vxc`)

A local-first terminal coding agent, remote-controllable agent daemon, API gateway, and MCP server — built to work seamlessly across standard LLM APIs and your existing AI web subscriptions.

Connect OpenAI, Anthropic, Gemini, or any OpenAI-compatible API endpoint, or drive your existing Gemini, Claude, and ChatGPT web sessions through managed Chrome profiles — all controlled from your terminal TUI, remote paired clients, or Telegram/Slack channels.

> Experimental, unofficial software for web-session providers. See [execution and data handling](docs/usage.md#execution-and-data-handling).

![vxc reviewing a 3-layer hybrid Git+AST diff with Tree-sitter symbol tools and live Inspector in the terminal](docs/images/volvoxcode-terminal.png)

## Highlights

- **Coding Agent & Interactive TUI** — Switch seamlessly between Chat mode, Agent mode (batch Y/N tool review with per-session/workspace permissions and shell rules), and YOLO mode. Inspect live Chain-of-Thought (`/thoughts`), live tool output, and streaming diffs in a responsive terminal UI.
- **Remote Control & Multi-Channel Sync** — Run `vxc server` to expose a TLS-pinned gRPC control plane with scoped bearer tokens (`vxc pair` / `vxc token`), attach from another machine (`vxc connect`), or control sessions from Telegram and Slack with first-responder-wins approvals and live multi-client sync.
- **API + Web Sessions in One Runtime** — Use OpenAI, Anthropic, Gemini, or custom APIs as your primary backend, and fall back to or pool your existing web subscriptions (`1 Account = 1 Chrome Profile = 1 Port`) whenever needed.
- **Code-Aware Navigation & Git Worktrees** — Explore codebases with Tree-sitter AST tools (`code_outline`, `find_symbol`, `find_references`), 3-layer hybrid Git+AST diffs (`@git:diff+`), parallel multi-provider subagents (`spawn_agent`), and isolated git worktree sessions (`GetSessionDiff` / `MergeWorktree`).
- **Extensible Agent Core** — Built on orthogonal `Workspace → Session → Run / Timeline` primitives with composable `AgentProfile`s, `ToolPack`s, workspace `instructions` / `AGENTS.md`, `prompts/`, workspace-scoped MCP servers, Obsidian-compatible Markdown notes (`spaces/<id>/notes/`), and autonomous Cron/Webhook triggers.
- **Local Gateway & MCP Server** — Expose configured providers over an authenticated HTTPS `/v1/*` API (OpenAI, Anthropic, Gemini formats) or `vxc mcp` over stdio.

## Install

Use a published [release](https://github.com/ivere27/volvoxcode/releases), or [build from source](docs/building.md#build-from-source).

Linux / macOS:

```sh
curl -fsSL https://ivere27.github.io/volvoxcode/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://ivere27.github.io/volvoxcode/install.ps1 | iex
```

Run `vxc update` for later stable releases, or `vxc update --nightly` for the rolling pre-release. Downloads are verified against GitHub's asset digest. See [runtime requirements](docs/building.md#runtime-requirements).

## Quick Start

Run in your project directory:

```sh
vxc          # Chat mode (default, direct conversation)
vxc --agent  # Agent mode (coding tools with interactive Y/N approval)
vxc --yolo   # Agent mode with all permissions auto-approved
```

On first run, use `/provider` to add an API provider (or `/account login` to sign in to a web provider in Chrome), then type your prompt. Press `Shift+Tab` or use `/mode` to switch modes anytime, and `/workspace` to switch between coding, notebook, and personal workspaces.

### Remote Control in 2 Commands

```sh
# On your workstation (starts TLS gRPC + HTTPS /v1 gateway):
vxc server 0.0.0.0:50051

# Issue a scoped remote device token (or pair via Telegram/Slack):
vxc pair --label "laptop"

# From another machine:
vxc connect https://<HOST>:50051 --token <TOKEN>
```

## Documentation

- [Usage & configuration](docs/usage.md) · [Tools & ToolPacks](docs/tools.md) · [Sandboxing & Execution Policy](docs/sandboxing.md)
- [Architecture](docs/architecture.md) · [Runtime, RPC & Remote Control](docs/rpc.md)
- [Data Storage, Privacy & Retention](docs/data-policy.md)
- [Providers](providers/README.md) · [Themes](docs/themes.md)
- [Building](docs/building.md) · [Testing](docs/testing.md) · [Releasing](docs/releasing.md)

In-process daemon services are bridged with [Synurang](https://github.com/ivere27/synurang) (Protobuf/gRPC over FFI).

## License

[Apache-2.0](LICENSE).
