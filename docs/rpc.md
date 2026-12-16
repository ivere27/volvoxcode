# Runtime, RPC, and Remote Control

The shared `volvox.v1` contract is split across four modular Protobuf files under [`proto/volvox/v1/`](../proto/volvox/v1/):

| Schema File | Services |
|---|---|
| [`common.proto`](../proto/volvox/v1/common.proto) | Shared primitives (`Empty`, `ErrorDetail`, `TokenUsage`, `ModelSelection`, `ToolPolicy`, `ArtifactMeta`) & `ArtifactService` |
| [`agent.proto`](../proto/volvox/v1/agent.proto) | `WorkspaceService`, `SessionService`, `InteractionService`, `EventService`, `TriggerService` |
| [`channel.proto`](../proto/volvox/v1/channel.proto) | `ChannelService` |
| [`runtime.proto`](../proto/volvox/v1/runtime.proto) | `PlatformService`, `ProviderService`, `AccountService`, `BrowserService`, `ModelService`, `CompletionService` |

Local clients connect over a Unix domain socket or Windows named pipe; remote clients and channel adapters connect over TLS gRPC; in-process services bridge via Synurang FFI.

## Host Modes

| Command | Behavior |
|---|---|
| `vxc` | Opens the TUI and starts or joins the local IPC daemon |
| `vxc daemon` | Runs a persistent local IPC daemon without opening a TCP listener |
| `vxc server [IP:PORT]` | Runs the daemon with TLS gRPC control plane, HTTPS `/v1/*` provider gateway, and `/webhooks/{slug}` endpoint |
| `vxc connect` | Connects the local CLI/TUI to a remote `vxc server` with pinned TLS verification |
| `vxc integrate` | Generates or installs client configs for OpenCode, Codex, Claude Code, Antigravity, and MCP |

## Security, RBAC, and Pairing

Every network RPC and HTTP request is authenticated and authorized via `CallerIdentity`:

- **Local IPC** (Unix socket `0600` / Windows owner-only named pipe) and the **server admin token** carry full `LocalOwner` / `Admin` privileges.
- **Scoped Principals** (`vxc pair --label NAME [--workspace ID]` / `vxc token list|revoke ID`) issue `vxc_...` bearer tokens stored only as SHA-256 hashes in SQLite. Each principal enforces explicit `PrincipalScopes`:
  - `workspace_ids` / `allow_all_workspaces`: Checked on every workspace, session, timeline, note, thought, knowledge, trigger, and channel-binding RPC.
  - `allow_approvals`: Required to call `InteractionService.Respond`.
  - `allow_admin`: Required for privileged mutations (`CreateWorkspace`, `DeleteWorkspace`, `UpsertProfile`, `DeleteProfile`, `CreatePrincipal`, `RevokePrincipal`, `PruneThoughts`, and all mutating `Platform`/`Provider`/`Account`/`Browser`/`Completion` runtime RPCs).
  - **Root path isolation**: Only `LocalOwner` (local IPC) may create workspaces with an arbitrary `root_path` or call `ResolveLocalWorkspace`, preventing remote principals from mounting arbitrary host directories.
- **Webhooks (`POST /webhooks/{slug}`)**: Fail-closed. Every webhook trigger must specify a `webhook_secret_ref` resolved exclusively from `SecretStore` (`secrets.json`, `0600` permissions — never from process environment variables) and verified in constant time via either `X-Hub-Signature-256: sha256=<HMAC>` or `Authorization: Bearer <secret>`.
- **Default-anonymous client metadata**: Clients send `volvoxcode (<os>)` by default without exposing OS usernames or hostnames unless `VOLVOXCODE_SEND_HOST_IDENTITY=1` is explicitly opted into.

## Local IPC Lifecycle and State Layout

Clients sharing the same OS user and `VOLVOXCODE_HOME` share one daemon across project directories:

- An automatic daemon exits cleanly after its last IPC client disconnects.
- An explicit `vxc daemon` or `vxc server` runs until stopped.
- `PlatformService.ConnectClient` verifies schema compatibility and binds each client cleanly.
- `PlatformService.GetSubagentConfig` / `SetSubagentConfig` reads and atomically persists unified subagent routing and runtime limits (`SubagentConfig`: `fallback_to_parent`, `defaults`, `modes`) under `settings.json` -> `"subagent"`.
- `CompletionService.CreateTurn` accepts `timeout_secs` and optional `first_byte_timeout_secs` (`0` = unlimited idle/first-byte wait for long-reasoning models, respected across local API providers and remote relays).

State under `VOLVOXCODE_HOME` (default `~/.volvoxcode`, directory permissions `0700`, config/secret files `0600`):

| Path | Purpose |
|---|---|
| `state.sqlite3` | Normalized VolvoxCore state (`workspaces`, `sessions`, `runs`, `timeline_items`, `interactions`, `triggers`, `channels`, `principals`, `thoughts`, `knowledge`) |
| `tui.json` | Thin-client TUI local preferences (theme, inspector layout, input history, recent mentions) |
| `settings.json`, `accounts.json`, `providers.json` | Human-editable JSON configuration managed atomically |
| `secrets.json` | Encrypted/restricted (`0600`) store for provider API keys, MCP env refs, and webhook secrets |
| `spaces/<workspace_id>/notes/` | Obsidian-compatible Markdown notes mirrored from `SaveNote` |
| `profiles/<account_id>/` | Per-account isolated Chrome `--user-data-dir` profiles |
| `run/` | Runtime locks, IPC endpoint, `daemon.json`, and `daemon.log` |
| `server/` | Network admin token, Ed25519 Root CA (`ca-certificate.pem`), and auto-rotated leaf TLS cert |

## Network gRPC & TLS Setup

```sh
# Server host (workstation)
vxc server 0.0.0.0:50051 --workers 3

# Issue a scoped device token (or use the server admin token)
vxc pair --label "macbook" --workspace ws_personal

# Client machine
vxc connect https://192.0.2.10:50051 --token <TOKEN>
```

Compare the displayed SHA-256 and emoji fingerprints on first connection. The server maintains a 5-year Ed25519 internal Root CA (`ca-certificate.pem`) and automatically rotates its 90-day leaf certificate (`certificate.pem`) without breaking client pins. Useful flags:

- `--token` / `VOLVOXCODE_TOKEN`, `--regenerate-token`
- `--tls-san DNS_OR_IP`, `--regenerate-tls`
- Client `--tls-pin SHA256`, `--ca-file PATH`, `--server-name NAME`
- `vxc connect status` / `vxc connect local`

## Key Streaming & RPC Behaviors

- **`SessionService.SubscribeSession`**: Dual-pipeline stream with an explicit `start_from` cursor (`after_seq` for committed `TimelineItem` backfill + active-run ephemeral replay, or `live_only` / omitted for live-tail only) and optional server-side `run_id` filter so multi-turn clients never replay prior turns. Pending `Interaction`s are always replayed on attach. Subagent worker activity streams over the unified `ToolStarted`/`ToolOutputDelta`/`ToolFinished`/`ThoughtDelta`/`ThoughtRedacted`/`ToolApprovalPrompt` events with `parent_call_id` alongside lightweight `SubagentStatus` lifecycle updates, and persists inside `ToolExecutionItem.subagent` (`SubagentTrace`).
- **`EventService.SubscribeGlobal`**: Real-time cross-workspace event feed (`WorkspaceChanged`, `SessionChanged`, `InteractionRequested`, `InteractionResolved`, `SessionActivity`, `AccountAttention`) scoped to the caller's authorized workspaces. Omit `after_global_seq` for live-only tailing, or set it to replay from the in-memory ringbuffer (with `GapNotice` on eviction).
- **`InteractionService.Respond`**: Flows through `VolvoxCore`'s single policy gateway. `ToolApprovalPrompt.always_allow` (`AlwaysAllowHint`) is computed server-side; `ALLOW_SESSION`/`ALLOW_WORKSPACE` decisions accept an explicit `PolicyGrant` (or synthesize one from `always_allow`), enforce `CallerIdentity` widening/`confirm_unsandboxed` guards before CAS, persist and apply to the active `LivePolicy` before waking workers, publish `SessionUpdated`, and re-evaluate remaining pending prompts.
- **Idempotency**: `SendInput` deduplicates retries by `(session_id, idempotency_key)` and handles busy sessions atomically according to `BusyPolicy` (`STEER`, `QUEUE`, or `REJECT`).
- **Artifacts**: `PutArtifact` / `GetArtifact` stream content-addressed blobs up to `100 MiB`, with caller scope validation.

## Code Generation (`make proto`)

`make proto` runs the pinned Synurang generator over `proto/volvox/v1/*.proto` and updates [`src/rpc/generated/`](../src/rpc/generated/). [`build.rs`](../build.rs) verifies the schema hash at compile time and rejects stale generated code.
