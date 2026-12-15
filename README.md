# volvoxcode (`vxc`)

**A lightweight, local-first terminal AI workspace & coding agent — use local LLMs, OpenAI/Anthropic-compatible APIs (DeepSeek, OpenRouter, Ollama, etc.), or your existing AI web subscriptions (`gemini-web`, `claude-web`, `chatgpt-web`) right from your terminal.**

Run `vxc` standalone for daily chat, AST-aware code reviews, and sandboxed coding tasks — or pair it alongside Claude Code, Codex, and Antigravity via 1-turn `@[git:diff+]` reviews, stdio MCP (`vxc mcp`), and a local HTTPS `/v1/*` gateway.

> **Note:** Web-session providers are unofficial and experimental. Standard API and local OpenAI-compatible endpoints work out of the box. See [execution and data handling](docs/usage.md#execution-and-data-handling).

![vxc reviewing a 3-layer hybrid Git+AST diff with Tree-sitter symbol tools and live Inspector in the terminal](docs/images/volvoxcode-terminal.png)

## Why `vxc`?

- **Terminal-native chat & coding without browser tabs** — Starts in zero-overhead Chat mode (`vxc`). Attach files with `@[path]` and keep web chat histories clean with `/temp` (ephemeral mode; stats-only on disk).
- **1-turn code reviews that punch above model weight (`@[git:diff+]`)** — Combines `git diff` with LSP-free Tree-sitter AST expansion (14 languages) to attach a symbol index, full enclosing functions, and 1-hop external references in one shot — great with local models, DeepSeek, or `gemini-web`.
- **Sandboxed Agent mode with a real OS safety net** — Toggle `--agent` (`Shift+Tab`) anytime for file edits, tests, and bug fixes. In-process tools run inside `WorkspaceJail`, and shell commands execute inside OS sandboxes (Linux `bwrap`+`seccomp` / `Landlock`, macOS `sandbox-exec`) with scrubbed environment variables.
- **Zero-restart browser handoff** — Web sessions follow `1 Account = 1 Chrome Profile = 1 Port`. If a login or CAPTCHA pops up, run `/account view` to step in via the built-in 2-tier Browser Hub, then `/account hide` without restarting Chrome.
- **Plays nicely with Codex, Antigravity & Claude Code** — Expose your configured providers over stdio MCP (`vxc mcp`) or an authenticated HTTPS `/v1/*` gateway (`vxc integrate codex|antigravity|opencode|claude`).

## Common Workflows

```sh
# 1. Review changes with 3-layer Git+AST context using a local model, DeepSeek, or gemini-web
vxc exec -C ./project 'Review @[git:diff+] for bugs and edge cases'

# 2. Quick terminal Q&A without cluttering web chat history or saving raw CoT to disk
vxc --temp

# 3. Run coding tasks and fix tests in sandboxed Agent mode
vxc --agent -C ./project 'Fix the failing unit tests'

# 4. Expose your local/web providers to Codex or Antigravity via MCP / gateway
vxc mcp
vxc integrate codex
vxc integrate antigravity
```

## Install

Use a published [release](https://github.com/ivere27/volvoxcode/releases), or [build from source](docs/building.md#build-from-source).

Linux / macOS:

```bash
curl -fsSL https://ivere27.github.io/volvoxcode/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://ivere27.github.io/volvoxcode/install.ps1 | iex
```

> **Windows note:** Chat mode works natively on Windows. For `--agent` shell execution, native Windows OS sandboxing is still in progress — under the default `FAIL_CLOSED` policy, WSL2 is currently recommended (see [sandboxing docs](docs/sandboxing.md)).

Run `vxc update` for stable updates, or `vxc update --nightly` for pre-releases. Downloads are verified against GitHub's asset digest.

## Quick Start

Run inside any project directory:

```bash
vxc          # Chat mode (default — direct TUI chat with @[path] & @[git:diff+])
vxc --agent  # Agent mode (Tree-sitter AST, file edit, sandboxed shell with Y/N approval)
vxc --temp   # Ephemeral session (no upstream chat history, stats-only CoT locally)
```

1. Run `/provider` to add an API or local OpenAI-compatible endpoint (e.g., DeepSeek, Ollama, vLLM), or run `/account login` to sign in to a web provider in Chrome.
2. Type your prompt, use `@[file]` or `@[git:diff+]` to attach context, and press `Shift+Tab` anytime to toggle between Chat and Agent mode.

## Deeper Workflows (Local-First Daemon)

`vxc` runs on a local-first daemon (`VolvoxCore`) with typed `volvox.v1` gRPC services, so you can opt into deeper workflows whenever you need them:

- **Remote Control (`vxc server` / `vxc connect`)** — Expose a TLS-pinned gRPC control plane with scoped bearer tokens (`vxc pair --label laptop`) and attach from another machine.
- **Telegram & Slack Sync** — Control sessions and approve tool calls atomically across TUI and chat apps (`vxc channel telegram` / `vxc channel slack`).
- **Isolated Git Worktrees & Resumable Subagents** — Run parallel multi-provider subagents (`spawn_agent` / `resume_agent`) with idle watchdog, stuck detection, grace synthesis, and isolated worktree sessions (`GetSessionDiff` / `MergeWorktree`).
- **Workspaces, Notes & Triggers** — Switch between coding, notebook, and personal workspaces (`/workspace`), store Obsidian-compatible Markdown notes (`spaces/<id>/notes/`), and automate tasks with Cron or HMAC-verified Webhooks.

See [Runtime, RPC & Remote Control](docs/rpc.md) and [Architecture](docs/architecture.md) for details.

## Feedback & Roadmap

`volvoxcode` is local-first with zero telemetry, so your feedback directly shapes what gets built next.

- **How are you using `vxc`?** Share your model setup (local LLMs, DeepSeek, web sessions, or `vxc mcp` workflows) in GitHub Discussions.
- **Hit a snag?** Open an issue with the output of `vxc doctor` (or `vxc sandbox probe` for sandbox issues).

## Documentation

- [Usage & configuration](docs/usage.md) · [3-Layer Hybrid Git+AST Diff (`@git:diff+`)](docs/git-diff-hybrid.md)
- [Tools & ToolPacks](docs/tools.md) · [Sandboxing & Execution Policy](docs/sandboxing.md)
- [Web Providers](providers/README.md) · [Browser Hub Architecture](docs/browser-architecture.md)
- [Architecture](docs/architecture.md) · [Runtime, RPC & Remote Control](docs/rpc.md)
- [Data Storage, Privacy & Retention](docs/data-policy.md) · [Themes](docs/themes.md)
- [Building](docs/building.md) · [Testing](docs/testing.md) · [Releasing](docs/releasing.md)

In-process daemon services are bridged with [Synurang](https://github.com/ivere27/synurang) (Protobuf/gRPC over FFI).

## License

[Apache-2.0](LICENSE).
