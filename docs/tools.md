# Tools and ToolPacks

In Agent mode, `volvoxcode` assembles the active tool registry from layered `ExecutionPolicy` packs (`AgentProfile → Workspace override → Session override`). The entire tool subsystem lives in [`src/tools/`](../src/tools/mod.rs) and ships **23 built-in tools** across **8 built-in packs** plus dynamic `mcp:<server>` packs.

## Architecture Overview

| Module | Responsibility |
|---|---|
| [`src/tools/contract.rs`](../src/tools/contract.rs) | Core traits (`Tool`, `TypedTool<Args>`), `ToolMeta`, `ToolPack`, `BuiltinPack`, `Concurrency`, `SandboxApproval`, `ShellPolicyClass`, `ToolResponse`, `ToolError` |
| [`src/tools/catalog.rs`](../src/tools/catalog.rs) | **Single Source of Truth (SSOT)** for all 23 built-in `ToolSpec`s: pack membership, concurrency, `AutoInSandbox` eligibility, shell policy classification, and output caps |
| [`src/tools/schema.rs`](../src/tools/schema.rs) | Automatic `schemars` → normalized LLM JSON Schema conversion, field-level argument validation diagnostics, and compact prompt signatures |
| [`src/tools/context.rs`](../src/tools/context.rs) | Tool-agnostic `ToolContext` (workspace jail, cancellation, output streaming, read dedup cache, changed-file tracking, and per-run `RunState`) |
| [`src/tools/registry.rs`](../src/tools/registry.rs) | `ToolRegistry`, `ToolRegistryBuilder`, parallel read-only batch scheduler, panic/cancel/schema/truncation pipeline, and `on_step_complete` lifecycle hooks |
| [`src/tools/codec.rs`](../src/tools/codec.rs) | Markdown ```` ```json {"tool_calls": [...]} ```` parser & streaming prose filter |
| [`src/tools/builtin/`](../src/tools/builtin/mod.rs) | Per-pack implementations (`fs/`, `ast/`, `shell/`, `web/`, `interact.rs`, `knowledge.rs`, `schedule.rs`, `delegate.rs`, `mcp.rs`) + policy assembly (`assemble_for_policy`) |
| [`src/tools/testing.rs`](../src/tools/testing.rs) | Reusable `ToolHarness`, mock runtime ports (`MockBrowserRuntime`, `MockSubagentRunner`), and universal contract assertions (`assert_tool_contract`, `assert_registry_contracts`) |

## Adding a New Tool (3 Steps)

1. **Declare metadata once** in [`src/tools/catalog.rs`](../src/tools/catalog.rs) (`BUILTIN_SPECS`) with its `pack`, `concurrency`, `sandbox_approval`, `shell_policy`, and `max_output_chars`. Policy, approval, shell rules, and contract tests all derive from this table automatically.
2. **Implement `TypedTool`** in a small file under `src/tools/builtin/<pack>/`:
   ```rust
   #[derive(Debug, Deserialize, JsonSchema)]
   #[serde(deny_unknown_fields)]
   pub struct MyToolArgs {
       /// Parameter description (automatically exported to JSON Schema).
       pub target: String,
   }

   pub struct MyTool;

   impl TypedTool for MyTool {
       type Args = MyToolArgs;
       fn meta(&self) -> ToolMeta { catalog::MY_TOOL.into() }
       fn run(&self, args: MyToolArgs, ctx: &ToolContext) -> ToolResult {
           Ok(ToolResponse::text(format!("Handled {}", args.target)))
       }
   }
   ```
   All built-in tools derive `#[serde(deny_unknown_fields)]` (enforced by `assert_registry_contracts`) so typos in LLM tool arguments fail fast with field-level schema errors.
3. **Register & test**: register in [`src/tools/builtin/mod.rs`](../src/tools/builtin/mod.rs) and add a concise test using [`ToolHarness`](../src/tools/testing.rs):
   ```rust
   let h = ToolHarness::for_typed_tool("my_tool", MyTool);
   assert_registry_contracts(&h.registry);
   let out = h.call_ok("my_tool", json!({ "target": "demo" }));
   assert!(out.output.contains("demo"));
   ```

## Permissions & Approval Model

Tool permissions are grouped by **`ToolPack`** and enforced across three orthogonal layers defined in [`src/agent/sandbox/policy.rs`](../src/agent/sandbox/policy.rs) and [`src/agent/approval.rs`](../src/agent/approval.rs):

1. **Capability Exposure (`capabilities.enabled_packs`)**:
   - Disabled packs are excluded during `assemble_for_policy()` and never registered in `ToolRegistry` (the model cannot see or invoke them).
   - `ToolApprovalPolicy::from_execution_policy()` also explicitly denies any built-in tool whose pack is disabled, so live mid-turn `/permissions -<pack>` updates block tools immediately even when `ToolRegistry` was assembled at turn start.
2. **Call Approval (`approval.mode`, `approval.auto_approve_packs`, `shell_rules`, `ToolPermissionRule`)**:
   - `AskAll` (default in `coding`): packs listed in `auto_approve_packs` (`fs_read`, `interact`) auto-approve, plus read-only `spawn_agent` (`mode="explore"` or `mode="review"`) and `resume_agent` targeting read-only saved workers when `delegate` is enabled and `fs_read` is auto-approved; all other calls prompt for batch `Y/N` confirmation.
   - `AutoInSandbox`: tools marked `SandboxApproval::AutoInSandbox` in [`catalog.rs`](../src/tools/catalog.rs) auto-approve inside sandbox boundaries, while high-impact tools marked `SandboxApproval::RequireApproval` (`start_process`, `browser_control`, `create_trigger`, `list_triggers`, `cancel_trigger`, and external MCP tools) still prompt unless their pack is in `auto_approve_packs`.
   - `NeverAsk` (CI/headless): any call requiring approval is immediately denied.
   - `BypassAll` (`--yolo`): bypasses all approval prompts.
   - Fine-grained overrides are supported via `shell_rules` (`allow` / `ask` / `deny` command rules, with `[A] Always` prefix memory on `ShellPolicyClass::RememberableCommand` tools like `run_shell`) and `ToolPermissionRule` (`PathPrefix`, `CommandPrefix`, `UrlHost`, `FieldEquals`, `SubagentReadOnly`).
3. **Runtime Sandbox Enforcement (`sandbox`)**:
   - Even when a tool call is approved, `WorkspaceJail` and the OS sandbox (`bwrap`/Seatbelt) still enforce `SandboxMode` (`ReadOnly` / `WorkspaceWrite` / `Unrestricted`), filesystem boundaries, secret env scrubbing, and network allowlists/SSRF blocks.

### Built-in Profile Defaults

| Profile | Enabled Packs | Approval Mode | Auto-Approved Packs | Sandbox Mode |
|---|---|---|---|---|
| `coding` | `fs_read`, `fs_edit`, `shell`, `browser`, `delegate`, `interact` | `AskAll` | `fs_read`, `interact` | `WorkspaceWrite` |
| `notebook` | `knowledge`, `browser`, `interact` | `AutoInSandbox` | `knowledge`, `interact` | `ReadOnly` |
| `assistant` | `knowledge`, `browser`, `schedule`, `interact` | `AutoInSandbox` | `knowledge`, `interact`, `schedule` | `ReadOnly` |
| `chat` | _(none)_ | `NeverAsk` / no tools | _(none)_ | `ReadOnly` |

### TUI `/permissions` Quick Reference

Policies layer `AgentProfile → Workspace override → Session override` and can be adjusted interactively in the TUI ([`src/tui/features/policy.rs`](../src/tui/features/policy.rs)):

- Presets: `/permissions readonly | strict | default | all`
- Toggle packs: `/permissions +/-read +/-edit +/-shell +/-browser +/-subagent` (aliases: `ast`→`fs_read`, `write`→`fs_edit`, `web`→`browser`, `subagents`→`delegate`)
- Toggle pack auto-approval: `/permissions +auto:edit`, `/permissions -auto:shell`
- Shell rules: `/permissions allow <prefix>`, `/permissions deny <prefix>`, `/permissions rm-allow <prefix>`, `/permissions rm-deny <prefix>`, `/permissions rules`
- Live updates: changes via `/permissions` sync immediately to the active session/run (and roll back with a warning if rejected by a remote daemon).

## ToolPack Overview

| Pack | TUI Alias | Tools | Default in `coding` (`AskAll`) | `AutoInSandbox` Behavior |
|---|---|---|---|---|
| `fs_read` | `read`, `ast` | `find_files`, `grep_search`, `read_file`, `code_outline`, `find_symbol`, `find_references` | Enabled & **auto-approved** | All auto-approved |
| `fs_edit` | `edit`, `write` | `edit_file`, `write_file` | Enabled (requires `Y/N`) | All auto-approved |
| `shell` | `shell` | `run_shell`, `start_process`, `process_output`, `stop_process` | Enabled (requires `Y/N` + shell rules) | `start_process` still prompts; others auto-approved |
| `browser` | `browser`, `web` | `web_fetch`, `browser_fetch`, `browser_control` | Enabled (requires `Y/N`) | `browser_control` still prompts; `web_fetch`/`browser_fetch` auto-approved |
| `delegate` | `subagent` | `spawn_agent`, `resume_agent` | Enabled (`explore`/`review` auto-approved with `fs_read`; `verify`/`edit`/unknown fail closed to `Y/N`) | Auto-approved |
| `interact` | — | `ask_user` | Enabled & **auto-approved** | Auto-approved |
| `knowledge` | — | `search_knowledge`, `save_note`, `list_notes` | Enabled in `notebook`/`assistant` | All auto-approved |
| `schedule` | — | `create_trigger`, `list_triggers`, `cancel_trigger` | Enabled in `assistant` | All prompt unless `schedule` is in `auto_approve_packs` |
| `mcp:<server>` | — | External MCP server tools (`mcp__<server>__<tool>`) | Per-workspace `mcp_servers` | Prompts unless `mcp:<server>` is in `auto_approve_packs` |

## Workspace & AST Tools (`fs_read`, `fs_edit`)

Paths are relative to the session's workspace root (or isolated git worktree).

| Tool | Concurrency | Purpose |
|---|---|---|
| `find_files` | Parallel | Find files by glob or substring (`.gitignore`-aware, max 500) |
| `grep_search` | Parallel | Regex search (ripgrep syntax, smart case, `fixed_strings`, `glob`, `output_mode`: `content`\|`files_with_matches`\|`count`, `context`, `head_limit`) |
| `code_outline` | Parallel | Tree-sitter definitions of a file or directory with signatures and doc comments |
| `find_symbol` | Parallel | Find symbol definitions by name or `Parent/child` path (`include_body` returns numbered source) |
| `find_references` | Parallel | AST-verified references skipping comments, strings, imports, definitions, and tests by default |
| `read_file` | Parallel | Read UTF-8 text with 1-based inclusive line ranges (default 500 lines; session deduplication cache) |
| `edit_file` | Sequential | Replace exact text atomically (unique match required unless `replace_all` is set) |
| `write_file` | Sequential | Create or overwrite a text file atomically |

## Shell & Background Processes (`shell`)

| Tool | Shell Policy | Purpose |
|---|---|---|
| `run_shell` | `RememberableCommand` | Run a sandboxed command (Bash on Unix, PowerShell on Windows; default 60s, max 600s; live streaming capped at 64 KiB) |
| `start_process` | `Command` | Start a background sandboxed process and return its ID (one-time approval; not rememberable via `[A] Always`) |
| `process_output` | `None` | Read incremental stdout/stderr and status (waits up to 60s) |
| `stop_process` | `None` | Terminate the process and its children |

## Knowledge, Interaction & Scheduling (`knowledge`, `interact`, `schedule`)

| Tool | Concurrency | Purpose |
|---|---|---|
| `ask_user` | Sequential | Ask the human a structured multiple-choice or free-text question across all connected channels (TUI, remote app, Telegram, Slack) and wait for their reply |
| `search_knowledge` | Parallel | Full-text FTS5 search scoped to the current workspace's notes and authorized knowledge sources (`limit` default 8, clamped `1..=50`) |
| `save_note` | Sequential | Persist a Markdown note to SQLite, `<VOLVOXCODE_HOME>/spaces/<workspace_id>/notes/<slug>.md`, and FTS5 |
| `list_notes` | Parallel | List saved Markdown notes in the current workspace |
| `create_trigger` | Sequential | Create a recurring 5-field UTC Cron (`cron_expr`) or authenticated Webhook (`webhook_slug` + optional `webhook_secret_ref`) trigger (mutually exclusive) |
| `list_triggers` | Parallel | List triggers configured for the current workspace |
| `cancel_trigger` | Sequential | Delete a trigger belonging to the current workspace |

## Multi-Provider Subagents (`delegate`)

`spawn_agent` and `resume_agent` delegate self-contained sub-tasks to isolated child workers via the `SubagentRunner` port ([`src/tools/builtin/delegate.rs`](../src/tools/builtin/delegate.rs), [`src/core/subagent.rs`](../src/core/subagent.rs)) and stream live progress to the parent timeline.

- Arguments:
  - `spawn_agent` (`SpawnAgentArgs`, `deny_unknown_fields`): `mode` (required: `"explore"`, `"review"`, `"verify"`, or `"edit"`), `label` (required, non-empty, clipped to 60 chars), `task` (required, non-empty, self-contained instructions), and optional `scope` (`Vec<String>` of workspace-relative path prefixes; valid ONLY when `mode = "edit"`, rejecting empty strings, absolute paths, `..`, workspace root `.`/`/`, and protected VCS/agent metadata roots). Provider/account/model/thinking/step parameters are intentionally NOT exposed to the LLM.
  - `resume_agent` (`ResumeAgentArgs`, `deny_unknown_fields`): `agent_id` (existing `sub_...` ID returned in the first line of a prior `spawn_agent`/`resume_agent` response) and `task` (follow-up instructions). Inherits the original worker's `mode`, `scope`, and model route immutably, re-attenuating the parent's latest `ExecutionPolicy`.
- Concurrency (`Concurrency::{Parallel, Scoped, Sequential}`) & policy attenuation (`ExecutionPolicy::attenuate_for_subagent`):
  - Every subagent drops `delegate` (`spawn_agent` + `resume_agent`), `interact` (`ask_user`), and `schedule` (depth = 1 fixed; user interaction and triggers remain exclusive to the main agent) and inherits the parent's `volvoxcode_home` / `session_tmp_dir` sandbox boundaries.
  - `explore` & `review`: execute in parallel, drop `fs_edit` and `shell`, exclude mutating `browser_control` and `save_note` (keeping read-only `web_fetch`/`browser_fetch`/`search_knowledge`/`list_notes`), lock `sandbox.mode` to `ReadOnly`, clear `extra_write_paths`, set `shell_mode = NetworkMode::Off` (no host proxy), disable escalation, and downgrade `BypassAll` to `AutoInSandbox`. Default `max_steps = 24` (`explore`) / `20` (`review`).
  - `verify`: executes sequentially, drops `fs_edit`, excludes `browser_control` and `save_note`, keeps the parent's sandbox mode, `shell` pack, and host network proxy so test/build/lint suites can write build artifacts. Detects shell-mutated files via pre/post workspace snapshot, invalidating parent `read_file` cache and attaching a `[WARNING: verify subagent modified workspace files via shell: ...]` header if any occurred. Default `max_steps = 20`.
  - `edit`: executes in parallel across pairwise-disjoint `scope` prefixes (`Concurrency::Scoped`), or sequentially when `scope` is omitted or overlaps. Enforces `write_scope` in `WorkspaceJail::authorize_path` (hard-denying writes outside the declared prefixes), merges direct file edits with shell-mutation snapshot diffs into `files_changed` to invalidate parent `read_file` cache. Default `max_steps = 40`.
- Idle Watchdog, Stuck Detector & Unified Grace Synthesis:
  - Fixed wall-clock kills are replaced by an `ActivityWatchdog` (default `idle_timeout_secs = 600`, `0` = unlimited) that resets only on genuine progress (`ModelChunk`, `ThoughtDelta`, `ThoughtRedacted`, `StreamAlive` SSE keep-alives, `StepStarted`, `ToolOutputChunk`, `ToolFinished`), ignores local `PrefillHeartbeat` ticks, and pauses while waiting for user approval or executing local tools. The subagent's `idle_timeout_secs` is propagated to `TurnRequest.timeout_secs` and `TurnRequest.first_byte_timeout_secs` so long-reasoning models are not cut off prematurely.
  - Logical loops are caught by `stuck_repeat_limit` (default `4` identical tool-call batches) and `stuck_error_limit` (default `5` consecutive all-failing tool steps).
  - On `max_steps`, `stuck`, or `idle_timeout`, `CodingAgent` runs one `ToolChoice::None` Grace Synthesis turn (`grace_timeout_secs = 90`, `0` = disabled) to compress findings with exact `file:line` references; if synthesis fails, `summarize_partial_steps` extracts up to 6 KiB of recent successful tool observations. Only explicit parent/user cancellation (`cancelled`) aborts immediately without synthesis.
  - Every response begins with `[subagent_id: sub_... | mode: ... | status: ... | steps: N/M]` and, on `max_steps`/`stuck`/`idle_timeout`, appends a `resume_agent` continuation hint. Saved worker state is retained per parent session (`SubagentRegistry`, LRU 16 workers, default `retention_secs = 1800`, cleaned up on `DeleteSession`).
- Unified Subagent Config (`<VOLVOXCODE_HOME>/settings.json` -> `"subagent"`, TUI `/subagent` or `/sa`):
  - Users can bind each mode (`explore`, `review`, `verify`, `edit`) to a dedicated account, model, and thinking level (or leave omitted/`inherit` to follow the parent session) and override `max_steps`, `idle_timeout_secs`, `grace_timeout_secs`, `stuck_repeat_limit`, `stuck_error_limit`, and global `defaults.retention_secs`.
  - Pure 2-tier resolution: `subagent.modes[mode]` > `subagent.defaults` > built-in defaults (and parent session for model routing).
  - Switching accounts never leaks the parent session's `model` or `thinking` to the target account; omitted fields fall back to the target account's saved `model_selection` or provider default.
  - `fallback_to_parent` (default `true`) retries once with the parent model if the routed backend fails to initialize or fails before the first tool call, surfacing `fallback→parent` in live `SubagentStatus`.
- Approval (`ToolArgMatcher::SubagentReadOnly`): whenever `delegate` is enabled and `fs_read` is auto-approved, `explore` and `review` `spawn_agent` calls and `resume_agent` calls targeting saved `explore`/`review` workers auto-approve under `AskAll` and `NeverAsk`. Invalid/unknown `mode` or unknown `agent_id` fail closed, and `verify`/`edit` calls require approval (with `scope` shown in the preview).
- Unified 2-level Inspector & `parent_call_id` binding: child `ToolStarted`/`ToolOutputDelta`/`ToolFinished`/`ThoughtDelta`/`ThoughtRedacted`/`ToolApprovalPrompt` events carry `parent_call_id` (and canonical `{parent_call_id}/s{step}_c{idx}` call IDs) to render directly under their parent `spawn_agent`/`resume_agent` tree in Inline/Side/Zoom (`Ctrl+O` Master-Detail) views. On completion (or failure/cancellation), the child trace is persisted on `ToolExecutionItem.subagent` (`SubagentTrace`, 24 KiB/child, 256 KiB/trace cap) for `/resume` and lazy `GetTimelineItem` hydration.
- Worker instructions & context isolation: child subagents inherit `<VOLVOXCODE_HOME>/AGENTS.md` and workspace `AGENTS.md`, optional `<VOLVOXCODE_HOME>/prompts/subagent.md` as a shared base, plus mode-specific instructions (`EXPLORE_` / `REVIEW_` / `VERIFY_` / `EDIT_SUBAGENT_INSTRUCTIONS`). Only the worker's concise final response is returned to the parent as the `spawn_agent`/`resume_agent` tool output.

## Web and Browser Tools (`browser`)

| Tool | Concurrency | Purpose |
|---|---|---|
| `web_fetch` | Parallel | Fetch public HTTP/HTTPS content (`format`: `"text"`\|`"raw"`, `max_chars` `200..=16000`; enforces `ExecutionPolicy` and SSRF checks) |
| `browser_fetch` | Sequential | Read a JS-rendered page in an isolated Chrome context (`wait_ms` `0..=10000`, `max_chars` `200..=16000`) |
| `browser_control` | Sequential | Stateful page navigation, DOM snapshots, element interaction, and coordinate-based visual screenshots |

Browser contexts use separate cookies from signed-in provider sessions. Set `VOLVOXCODE_ALLOW_PRIVATE_FETCH=1` on the host before daemon startup to permit private/local URLs.

### Terminal Browser Shell & Visual Control

Run `vxc browser` (or `/browser COMMAND` in TUI) for direct commands (`open`, `snapshot`, `click`, `fill`, `screenshot`, `click-point`, `wheel`, `type`, `press`, `tabs`, `close`, `reset`). `browser_control` enforces an initial `{"action":"help"}` handshake per run (tracked cleanly via `ToolContext::run_state()` + `Tool::on_step_complete`) and validates screenshot IDs against DOM/viewport changes before executing coordinate actions.

## External MCP Servers (`mcp:<server>`)

Configure stdio MCP servers per workspace (`Workspace.mcp_servers`) with `args`, `env_refs` (secret keys resolved strictly from `SecretStore` — never from arbitrary host environment variables), `enabled`, and `sandboxed`. Connected tools are exposed as `mcp__<server>__<tool>` and reuse the daemon's Tokio runtime handle. Implementation: [`src/tools/builtin/mcp.rs`](../src/tools/builtin/mcp.rs).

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
