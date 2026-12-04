# Tools and ToolPacks

In Agent mode, `volvoxcode` assembles the active tool registry from layered `ToolPolicy` packs (`AgentProfile → Workspace override → Session override`). Full tool implementations live in [`src/agent/tools.rs`](../src/agent/tools.rs) and [`src/core/tools.rs`](../src/core/tools.rs).

## ToolPack Overview

| Pack | Tools | Default in `coding` |
|---|---|---|
| `fs_read` | `find_files`, `grep_search`, `read_file`, `code_outline`, `find_symbol`, `find_references` | Enabled & auto-approved |
| `fs_edit` | `edit_file`, `write_file` | Enabled (requires approval in `--agent`) |
| `shell` | `run_shell`, `start_process`, `process_output`, `stop_process` | Enabled (requires approval + shell rules) |
| `browser` | `web_fetch`, `browser_fetch`, `browser_control` | Enabled |
| `knowledge` | `search_knowledge`, `save_note`, `list_notes` | Enabled in `notebook`/`assistant` & CLI sessions |
| `delegate` | `spawn_agent` | Enabled |
| `interact` | `ask_user` | Enabled & auto-approved |
| `schedule` | `create_trigger`, `list_triggers`, `cancel_trigger` | Enabled in `assistant` |
| `mcp:<server>` | External MCP server tools (`mcp__<server>__<tool>`) | Per-workspace `mcp_servers` |

## Workspace & AST Tools (`fs_read`, `fs_edit`)

Paths are relative to the session's workspace root (or isolated git worktree).

| Tool | Purpose |
|---|---|
| `find_files` | Find files by glob or filename |
| `grep_search` | Regex search (ripgrep syntax, smart case, `fixed_strings`, `glob`, `output_mode`, `context`, `head_limit`) |
| `code_outline` | Tree-sitter definitions of a file or directory with signatures and doc comments |
| `find_symbol` | Find symbol definitions by name or `Parent/child` path (`include_body` returns numbered source) |
| `find_references` | AST-verified references skipping comments, strings, imports, and definitions |
| `read_file` | Read UTF-8 text with 1-based inclusive line ranges (up to 2,000 lines) |
| `edit_file` | Replace exact text (unique match required unless `replace_all` is set) |
| `write_file` | Create or overwrite a text file |

## Shell & Background Processes (`shell`)

| Tool | Purpose |
|---|---|
| `run_shell` | Run a command (Bash on Unix, PowerShell on Windows; default 60s, max 600s) |
| `start_process` | Start a background process and return its ID |
| `process_output` | Read incremental stdout/stderr and status (waits up to 60s) |
| `stop_process` | Terminate the process and its children |

Shell calls respect configured allow/deny `shell_rules` and support rememberable command-prefix approval in interactive Agent mode.

## Knowledge, Interaction & Scheduling (`knowledge`, `interact`, `schedule`)

| Tool | Purpose |
|---|---|
| `ask_user` | Ask the human a structured multiple-choice or free-text question across all connected channels (TUI, remote app, Telegram, Slack) and wait for their reply |
| `search_knowledge` | Full-text FTS5 search scoped to the current workspace's notes and authorized knowledge sources |
| `save_note` | Persist a Markdown note to SQLite, `<VOLVOXCODE_HOME>/spaces/<workspace_id>/notes/<slug>.md`, and FTS5 |
| `list_notes` | List saved Markdown notes in the current workspace |
| `create_trigger` | Create a recurring 5-field UTC Cron or authenticated Webhook trigger in the current workspace |
| `list_triggers` | List triggers configured for the current workspace |
| `cancel_trigger` | Delete a trigger belonging to the current workspace |

## Multi-Provider Subagents (`delegate`)

`spawn_agent` delegates a focused sub-task to an isolated ephemeral child session and streams live progress to the parent timeline.

- Arguments: `task` (required), `label`, `read_only` (default `true`), `max_steps` (default `6`, max `20`), plus optional `account_id`, `model`, and `thinking` overrides to invoke a different LLM provider/model for the sub-task.
- Read-only subagents are auto-approved for `fs_read` and `knowledge`; write-enabled subagents (`read_only: false`) inherit the parent's `ToolPolicy` and `InteractionGate` approvals (and never receive `delegate`, preventing unbounded recursion).

## Web and Browser Tools (`browser`)

| Tool | Purpose |
|---|---|
| `web_fetch` | Fetch public HTTP/HTTPS content (text or `format: "raw"`) |
| `browser_fetch` | Read a JS-rendered page in an isolated Chrome context |
| `browser_control` | Stateful page navigation, DOM snapshots, element interaction, and coordinate-based visual screenshots |

Browser contexts use separate cookies from signed-in provider sessions. Set `VOLVOXCODE_ALLOW_PRIVATE_FETCH=1` on the host before daemon startup to permit private/local URLs.

### Terminal Browser Shell & Visual Control

Run `vxc browser` (or `/browser COMMAND` in TUI) for direct commands (`open`, `snapshot`, `click`, `fill`, `screenshot`, `click-point`, `wheel`, `type`, `press`, `tabs`, `close`, `reset`). `browser_control` enforces an initial `{"action":"help"}` handshake per run and validates screenshot IDs against DOM/viewport changes before executing coordinate actions.

## External MCP Servers (`mcp:<server>`)

Configure stdio MCP servers per workspace (`Workspace.mcp_servers`) with optional `args`, `enabled_tools`, and `env_refs` (secret keys resolved strictly from `SecretStore` — never from arbitrary host environment variables). Connected tools are exposed as `mcp__<server>__<tool>`. Implementation: [`src/mcp_client.rs`](../src/mcp_client.rs).

## Tools Exposed by `vxc mcp`

Run `vxc mcp` to expose your configured providers over stdio MCP ([`src/mcp_sdk.rs`](../src/mcp_sdk.rs)). Generated or uploaded artifacts are exposed via the `volvox://artifacts/{account}/{id}` resource template.

| Tool | Purpose |
|---|---|
| `ask` | Ask the configured provider without workspace tools |
| `generate_image` | Generate or edit images |
| `list_models` | Read the cached model catalog |
| `get_provider_session` | Inspect mode, state, and continuability of a provider session |
| `close_provider_session` | Close an owned provider session tab |
| `recover_media` | Recover media artifacts from a provider session |
| `query_knowledge` | Query indexed local knowledge excerpts with citations |
