# Data Storage, Privacy, and Retention Policy

This document defines what `volvoxcode` persists locally, how ephemeral (`/temp`) sessions restrict persistence, and how Chain-of-Thought (`ThoughtBlock`: plaintext + `redacted_thinking`) payloads and analytics metadata are retained or pruned.

---

## 1. Local-First Privacy Principles

- **Local ownership**: Workspaces, sessions, timelines, thoughts, usage metrics, secrets, and Chrome profiles stay on the host under `<VOLVOXCODE_HOME>` (Unix permissions `0o700` for state directories, `0o600` for config, secrets, and log files). Prompts and tool outputs are sent only to the provider you configure.
- **Anonymous client metadata by default**: RPC clients identify themselves as `volvoxcode (<os>)` without leaking OS usernames or hostnames unless you explicitly set `VOLVOXCODE_SEND_HOST_IDENTITY=1`.
- **Thin-client UI state separation**: TUI-local UI preferences (`theme`, `inspector`, `history`, `recent_mentions`) are persisted atomically in `<VOLVOXCODE_HOME>/tui.json` rather than opening the daemon's `state.sqlite3`.
- **Separation of raw thought blocks vs. metrics**: Raw reasoning content (`PlainThought` and encrypted `RedactedThought`) follows bounded retention windows, while compact quantitative metrics (token counts, 3-way latency splits, redacted counts/bytes, error/retry flags) are kept permanently for efficiency analysis.

---

## 2. Persistence Matrix: Normal Mode vs. `/temp` (Ephemeral) Mode

| Data Category | Normal (`WebProvider`) | Normal (`ApiProvider`) | `/temp` (`WebProvider`) | `/temp` (`ApiProvider`) |
|---|---|---|---|---|
| **Upstream provider history** | Saved in web account | Provider API policy applies | Provider temporary/anonymous chat (no server history) | Stateless / ephemeral (no `provider_session_id` saved) |
| **Local session (`sessions` / `timeline_items`)** | Saved locally | Saved locally | Saved with `isolation = ephemeral` | Saved with `isolation = ephemeral` (no raw thought blocks) |
| **Plaintext CoT (`PlainThought`)** | N/A (1-line DOM status) | **Saved** (`thoughts.blocks_json`, `search_text`, `TimelineItem::Thought`), subject to `thoughts.retention_days` | N/A | **Not persisted** (`status = temp_stats_only`; RAM-only while streaming) |
| **Encrypted `redacted_thinking` (`RedactedThought`)** | N/A | **Saved** verbatim, subject to `thoughts.retention_days` | N/A | **Not persisted** (`blocks_json = NULL` on disk) |
| **Task / context preview in `thoughts`** | N/A | Saved (`task_preview`, `context_summary`) | N/A | **Not persisted** (`""` on disk) |
| **Quantitative metrics** (`reasoning_tokens`, `thinking_ms`, `answer_ms`, `tools_ms`, counts/bytes, flags) | N/A | **Persisted permanently** | N/A | **Persisted permanently** (`temp_chat = 1`, `status = temp_stats_only`) |
| **TUI `/debug` log** | Summary (`level >= 1`) | Summary (`level == 1`) / Full CoT (`level == 2`) | Summary only | **Summary metrics only** (never writes raw CoT text even at `/debug 2`) |

---

## 3. Thought Lifecycle & `ThoughtStatus`

| `ThoughtStatus` | Meaning | Raw `blocks_json` / `search_text` | Quantitative Metrics |
|---|---|---|---|
| **`available`** | Plain and/or redacted `ThoughtBlock`s stored in emission order | Present | Present |
| **`hidden_by_provider`** | Provider reported `reasoning_tokens > 0` without exposing text or redacted blocks | `NULL` | Present |
| **`pruned`** | Raw blocks cleared after `thoughts.retention_days` elapsed | `NULL` | Present |
| **`temp_stats_only`** | Run executed in an ephemeral (`/temp`) session | `NULL` (never written) | Present |

- **Search isolation**: `/thoughts search` queries `thoughts.search_text` (plaintext thoughts only — never base64 `RedactedThought` payloads or `/temp` runs).
- **Workspace RBAC**: `ListThoughts`, `GetThought`, and `GetThoughtStats` enforce the caller's authorized `workspace_ids`.

---

## 4. Retention & Pruning Policy

### Configuration (`<VOLVOXCODE_HOME>/settings.json`)

```json
{
  "settings": {
    "thoughts": {
      "display": "minimal",
      "retention_days": 7,
      "live_preview_lines": 5
    }
  }
}
```

- **Default raw retention**: **7 days** (`1..=3650`, or `0` for `unlimited`).
- Change via `/thoughts retention <N|unlimited>` in TUI or `vxc thought config --retention-days <N|unlimited>`.

### What Gets Pruned vs. Preserved

| Artifact / Table | Default Window | Controlled By | When Expired |
|---|---|---|---|
| `thoughts.blocks_json` & `thoughts.search_text` | **7 days** | `thoughts.retention_days` | Set to `NULL`, `status = 'pruned'` |
| `timeline_items` (`kind = 'thought'`) raw blocks | **7 days** | `thoughts.retention_days` | Cleared, `status = Pruned` |
| `timeline_items` (`kind = 'tool_execution'`) heavy payloads | **7 days** | `/cache prune [DAYS]` | Output & oversized args compacted; summary keys kept |
| `thoughts` quantitative metadata & `run_stats` | **Permanent** | Session deletion only | Retained for `/thoughts stats` & `/usage` |
| `events`, expired `cache`, unreferenced `blobs` | **7 days** | `/cache prune [DAYS]` | Deleted while protecting active runs & referenced artifacts |

- **Session deletion (`SessionService.DeleteSession`)**: Deletes the session, its `runs` and `timeline_items`, removes any git worktree, frees its `SessionEventBus` buffer, and cascades deletion of all `thoughts` rows for that session.
- **Workspace deletion (`WorkspaceService.DeleteWorkspace`)**: Requires admin scope, rejects deletion while any session is active, cleans up all session worktrees and event-bus buffers, removes the workspace's FTS5 knowledge index, and deletes `spaces/<workspace_id>/`.

---

## 5. Display vs. Storage Independence

Setting `thoughts.display = "off"` hides thought blocks in the TUI transcript without disabling storage. Use **`/temp`** (`Session.temporary = true`) whenever raw reasoning must never touch disk.
