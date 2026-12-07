# Architecture

`volvoxcode` uses a unified daemon-centric control plane (`VolvoxCore`) designed around **coding agent + TUI + remote control** with clean extension points for future skills and plugins. All clients — local TUI, CLI, remote paired clients, Telegram/Slack adapters, and MCP/HTTP gateways — talk to the same daemon over typed `volvox.v1` gRPC services.

```mermaid
flowchart LR
    TUI["Local TUI / CLI / MCP"] -->|"gRPC over local IPC"| Core["VolvoxCore Daemon"]
    Remote["Remote CLI / Mobile App"] -->|"TLS gRPC + Scoped Token"| Core
    Bots["Telegram / Slack Adapters"] -->|"TLS gRPC + Channel Token"| Core
    Webhooks["Cron / Webhooks"] --> Core

    Core --> Orch["SessionOrchestrator & CodingAgent"]
    Core --> Gate["InteractionGate (Atomic CAS)"]
    Core --> Bus["SessionEventBus & GlobalEventBus"]
    Core --> Store["Normalized SQLite + Artifact Blobs + Notes"]

    Orch --> Tools["ToolPacks (FS / AST / Shell / Browser / Knowledge / Delegate / MCP)"]
    Orch --> Providers["ProviderRegistry (API + Web)"]
    Providers --> Api["OpenAI / Anthropic / Gemini / Custom API"]
    Providers --> Pool["Per-Account Chrome TabPool (CDP)"]
```

## Core Domain Model

`VolvoxCore` (`src/core/`) separates durable state from live streaming:

- **Workspace** (`coding`, `notebook`, `personal`, `custom`): Holds optional `root_path`, `default_profile_id`, `default_model`, `policy_override` (`ExecutionPolicy`), `instructions`, workspace-scoped `mcp_servers`, and Obsidian-compatible Markdown notes under `<VOLVOXCODE_HOME>/spaces/<workspace_id>/notes/`.
- **Session**: Belongs to one workspace, carries a durable monotonically increasing `timeline_items` sequence (`seq = 1, 2, ...`), optional `provider_session_id`, a filesystem isolation mode (`SHARED_DIR` or `GIT_WORKTREE`), and an orthogonal `temporary` (`/temp`) privacy flag that keeps multi-turn continuity across turns.
- **Run**: One execution pass inside a session (serialized per session by `SessionOrchestrator` with atomic `SendInput` idempotency, live `STEER`, and FIFO `QUEUE`).
- **Interaction**: Human-in-the-loop pause (`ToolApproval`, `UserQuestion`, or `AuthChallenge`) coordinated across all connected channels via SQLite compare-and-swap (`InteractionGate`) — first responder wins, concurrent responders receive `Conflict`.
- **EventBus**: Dual pipeline combining explicit cursor-based SQLite timeline backfill (`start_from = after_seq | live_only`, optional `run_id` filter) with an in-memory 2 MiB ephemeral ringbuffer for token/thought/stage/tool-output deltas, plus a workspace-scoped `GlobalEventBus` (`SubscribeGlobal`) for real-time cross-session sync.

## Extensibility Foundation (Profiles, Packs, Skills & MCP)

Future skills and plugins slot cleanly into four existing seams without changing the daemon transport:

1. **`AgentProfile`** (`coding`, `notebook`, `assistant`, `chat`, or custom via `UpsertProfile`): Bundles system instructions and a default `ToolPolicy`.
2. **`ToolPack`** (`fs_read`, `fs_edit`, `shell`, `browser`, `knowledge`, `delegate`, `interact`, `schedule`, plus `mcp:<server>`): Granular capability and auto-approval grouping layered `Profile → Workspace → Session`.
3. **Instructions & Prompts**: Hierarchical prompt loading (`prompts/`, workspace `AGENTS.md`, `profile.system_instructions`, and `workspace.instructions`).
4. **External Integrations**: Workspace-scoped stdio MCP servers (`mcp_servers` with `SecretStore`-backed `env_refs`) and hot-reloadable provider manifests/DOM scripts under `providers/`.

## Code Map

| Area | Entry points |
|---|---|
| VolvoxCore control plane | [core/mod.rs](../src/core/mod.rs), [core/orchestrator.rs](../src/core/orchestrator.rs), [core/store.rs](../src/core/store.rs), [core/event_bus.rs](../src/core/event_bus.rs), [core/interaction_gate.rs](../src/core/interaction_gate.rs), [core/auth.rs](../src/core/auth.rs) |
| Tool subsystem & built-in packs | [tools/mod.rs](../src/tools/mod.rs), [tools/contract.rs](../src/tools/contract.rs), [tools/catalog.rs](../src/tools/catalog.rs), [tools/builtin/](../src/tools/builtin/), [tools/testing.rs](../src/tools/testing.rs), [tools.md](tools.md) |
| Core subagent, worktrees & triggers | [core/subagent.rs](../src/core/subagent.rs), [core/worktree.rs](../src/core/worktree.rs), [core/triggers.rs](../src/core/triggers.rs), [core/service_backend.rs](../src/core/service_backend.rs) |
| Coding agent engine & sandbox | [agent/engine.rs](../src/agent/engine.rs), [agent/approval.rs](../src/agent/approval.rs), [agent/sandbox/](../src/agent/sandbox/), [sandboxing.md](sandboxing.md) |
| CLI & thin-client TUI | [cli.rs](../src/cli.rs), [tui/](../src/tui/), [tui/preferences.rs](../src/tui/preferences.rs) |
| External channel adapters | [channels/telegram.rs](../src/channels/telegram.rs), [channels/slack.rs](../src/channels/slack.rs), [channels/coalescer.rs](../src/channels/coalescer.rs) |
| `volvox.v1` Protobuf, gRPC, HTTP & MCP | [proto/volvox/v1/](../proto/volvox/v1/), [rpc/](../src/rpc/), [http.rs](../src/http.rs), [mcp_sdk.rs](../src/mcp_sdk.rs), [tools/builtin/mcp.rs](../src/tools/builtin/mcp.rs) |
| Providers, APIs & Chrome CDP | [provider/](../src/provider/), [service.rs](../src/service.rs), [tab_pool.rs](../src/tab_pool.rs), [browser_control/](../src/browser_control/), [providers/](../providers/) |
| Storage, thoughts, secrets & knowledge | [store.rs](../src/store.rs), [store/thoughts.rs](../src/store/thoughts.rs), [store/cache.rs](../src/store/cache.rs), [secrets.rs](../src/secrets.rs), [knowledge.rs](../src/knowledge.rs) |
| 3-Layer Hybrid Git+AST Diff (`@git:diff+`) | [tree_sitter_diff.rs](../src/tree_sitter_diff.rs), [tree_sitter_diff/](../src/tree_sitter_diff/), [git-diff-hybrid.md](git-diff-hybrid.md) |

## Browser Sessions

Each Web `Account` owns one isolated Chrome `--user-data-dir` (`<VOLVOXCODE_HOME>/profiles/<account_id>/`) and one dedicated CDP port (auto-allocated starting at `9222`, launched lazily on first use). Every web provider (`gemini-web`, `claude-web`, `chatgpt-web`, or custom) upholds the **1 Account = 1 Profile = 1 Port = 1 Login** invariant:

- **Per-account concurrency gate (`BrowserManager`)**: Concurrent turns/usage/cleanup hold a shared read lock (with a per-account `input_lock` around DOM interactions), while lifecycle operations (`OpenLogin`, `SetAccountView`, `AttachBrowser`, `DetachBrowser`, `DeleteAccount`) acquire that account's exclusive write lock without blocking other accounts.
- **Single-login identity guard (`verify_single_identity`)**: The first signed-in identity binds `account.identity`. Signing into a different account fails closed with `auth_required` instead of silently mixing profiles.
- **Managed vs. external Chrome**: Managed instances close on daemon shutdown or account deletion; externally attached Chrome instances (`vxc account attach <id> <port>`) are never closed or deleted.

## State and Crash Recovery

- All workspaces, sessions, runs, timeline items, interactions, triggers, channel bindings, principals, and thoughts persist in SQLite (`state.sqlite3`); artifact blobs are content-addressed by SHA-256.
- Thin-client TUI UI preferences (`theme`, `inspector`, `history`, `recent_mentions`) live separately in `<VOLVOXCODE_HOME>/tui.json` so TUI clients never contend on the daemon's database.
- On daemon restart, `recover_core_state()` transitions orphaned `running`/`queued` runs to `interrupted`, cancels stale pending interactions, and resets session runtime states cleanly.
