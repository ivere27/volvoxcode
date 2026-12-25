//! Normalized SQLite schema & repositories for Volvox Core.
use crate::{
    core::model::{
        builtin_profiles, channel_kind_str, default_profile_for_kind, interaction_state_str,
        parse_channel_kind, parse_interaction_state, parse_principal_kind, parse_routing_policy,
        parse_session_isolation, parse_session_status, parse_workspace_kind, principal_kind_str,
        routing_policy_str, run_state_from_str, session_isolation_str, session_status_str,
        workspace_kind_str, PERSONAL_WORKSPACE_ID,
    },
    domain::{digest, id, now_ms, Result, ServiceError},
    rpc::pb,
    store::Store,
};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};

pub const CORE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS workspaces (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  root_path TEXT UNIQUE,
  default_profile_id TEXT NOT NULL,
  default_model_json TEXT,
  tool_policy_json TEXT,
  mcp_servers_json TEXT NOT NULL DEFAULT '[]',
  instructions TEXT NOT NULL DEFAULT '',
  archived INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS agent_profiles (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  system_instructions TEXT NOT NULL DEFAULT '',
  tool_policy_json TEXT NOT NULL,
  default_max_steps INTEGER NOT NULL DEFAULT 0,
  builtin INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  title TEXT NOT NULL DEFAULT '',
  status TEXT NOT NULL DEFAULT 'idle',
  isolation TEXT NOT NULL DEFAULT 'shared_dir',
  temporary INTEGER NOT NULL DEFAULT 0,
  profile_id TEXT NOT NULL,
  model_json TEXT,
  tool_policy_json TEXT,
  active_run_id TEXT,
  provider_session_id TEXT,
  prompt_digest TEXT,
  worktree_path TEXT,
  worktree_branch TEXT,
  last_seq INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_sessions_ws_updated ON sessions(workspace_id, updated_at_ms DESC);

CREATE TABLE IF NOT EXISTS runs (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  state TEXT NOT NULL,
  trigger_kind TEXT NOT NULL,
  origin_json TEXT NOT NULL,
  model_used TEXT,
  usage_json TEXT,
  error_json TEXT,
  finish_reason TEXT,
  elapsed_ms INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_runs_session ON runs(session_id, created_at_ms DESC);

CREATE TABLE IF NOT EXISTS timeline_items (
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  seq INTEGER NOT NULL,
  id TEXT NOT NULL UNIQUE,
  run_id TEXT REFERENCES runs(id) ON DELETE SET NULL,
  kind TEXT NOT NULL,
  payload_json TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY (session_id, seq)
);

CREATE TABLE IF NOT EXISTS interactions (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
  kind TEXT NOT NULL,
  state TEXT NOT NULL,
  prompt_json TEXT NOT NULL,
  resolution_json TEXT,
  created_at_ms INTEGER NOT NULL,
  expires_at_ms INTEGER,
  resolved_at_ms INTEGER
);
CREATE INDEX IF NOT EXISTS idx_interactions_pending ON interactions(state, workspace_id, session_id);

CREATE TABLE IF NOT EXISTS channels (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  display_name TEXT NOT NULL,
  capabilities_json TEXT NOT NULL,
  last_seen_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS channel_bindings (
  id TEXT PRIMARY KEY,
  channel_id TEXT NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
  external_chat_id TEXT NOT NULL,
  external_thread_id TEXT NOT NULL DEFAULT '',
  routing_policy TEXT NOT NULL,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
  allowed_actor_ids_json TEXT NOT NULL DEFAULT '[]',
  allow_approvals INTEGER NOT NULL DEFAULT 0,
  last_delivered_seq INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL,
  UNIQUE(channel_id, external_chat_id, external_thread_id)
);

CREATE TABLE IF NOT EXISTS channel_delivery_cursors (
  binding_id TEXT NOT NULL REFERENCES channel_bindings(id) ON DELETE CASCADE,
  session_id TEXT NOT NULL,
  delivered_seq INTEGER NOT NULL DEFAULT 0,
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (binding_id, session_id)
);

CREATE TABLE IF NOT EXISTS triggers (
  id TEXT PRIMARY KEY,
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  target_session_id TEXT REFERENCES sessions(id) ON DELETE SET NULL,
  name TEXT NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1,
  schedule_kind TEXT NOT NULL,
  schedule_spec TEXT NOT NULL,
  prompt_template TEXT NOT NULL,
  webhook_secret_ref TEXT,
  notify_bindings_json TEXT NOT NULL DEFAULT '[]',
  last_fired_at_ms INTEGER,
  next_fire_at_ms INTEGER
);

CREATE TABLE IF NOT EXISTS principals (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  label TEXT NOT NULL,
  token_sha256 TEXT NOT NULL UNIQUE,
  scopes_json TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0,
  created_at_ms INTEGER NOT NULL,
  last_used_ms INTEGER
);

CREATE TABLE IF NOT EXISTS idempotency_keys (
  session_id TEXT NOT NULL,
  key TEXT NOT NULL,
  request_sha256 TEXT NOT NULL,
  item_id TEXT NOT NULL,
  seq INTEGER NOT NULL,
  run_id TEXT,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY (session_id, key)
);

CREATE TABLE IF NOT EXISTS notes (
  workspace_id TEXT NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
  slug TEXT NOT NULL,
  title TEXT NOT NULL,
  content TEXT NOT NULL,
  tags_json TEXT NOT NULL DEFAULT '[]',
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (workspace_id, slug)
);
";

#[derive(Debug, Clone)]
pub struct StoredIdempotency {
    pub request_sha256: String,
    pub item_id: String,
    pub seq: i64,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunRecord {
    pub id: String,
    pub session_id: String,
    pub state: String,
    pub trigger_kind: String,
    pub origin: pb::InputOrigin,
    pub model_used: Option<String>,
    pub usage: Option<pb::TokenUsage>,
    pub error: Option<pb::ErrorDetail>,
    pub finish_reason: Option<String>,
    pub elapsed_ms: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RunFinish<'a> {
    pub model_used: Option<&'a str>,
    pub usage: Option<&'a pb::TokenUsage>,
    pub error: Option<&'a pb::ErrorDetail>,
    pub finish_reason: Option<&'a str>,
    pub elapsed_ms: u64,
}

fn timeline_item_kind(item: &pb::TimelineItem) -> &'static str {
    match item.body.as_ref() {
        Some(pb::timeline_item::Body::UserMessage(_)) => "user_message",
        Some(pb::timeline_item::Body::AssistantMessage(_)) => "assistant_message",
        Some(pb::timeline_item::Body::Thought(_)) => "thought",
        Some(pb::timeline_item::Body::ToolExecution(_)) => "tool_execution",
        Some(pb::timeline_item::Body::Interaction(_)) => "interaction",
        Some(pb::timeline_item::Body::SystemNotice(_)) => "system_notice",
        None => "system_notice",
    }
}

fn interaction_kind(ix: &pb::Interaction) -> &'static str {
    match ix.prompt.as_ref() {
        Some(pb::interaction::Prompt::ToolApproval(_)) => "tool_approval",
        Some(pb::interaction::Prompt::UserQuestion(_)) => "user_question",
        Some(pb::interaction::Prompt::AuthChallenge(_)) => "auth_challenge",
        None => "tool_approval",
    }
}

fn sanitize_slug(raw: &str) -> Result<String> {
    let slug: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() || slug.len() > 128 {
        return Err(ServiceError::invalid(
            "note slug must be 1..128 alphanumeric/dash characters",
        ));
    }
    Ok(slug)
}

fn format_markdown_note(note: &pb::NoteRecord) -> String {
    let tags = if note.tags.is_empty() {
        "[]".to_string()
    } else {
        format!(
            "[{}]",
            note.tags
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\\\"")))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    format!(
        "---\ntitle: \"{}\"\ntags: {tags}\nupdated_at_ms: {}\n---\n\n{}\n",
        note.title.replace('"', "\\\""),
        note.updated_at_ms,
        note.content.trim_end()
    )
}

impl Store {
    /// Seeds built-in AgentProfiles and default Personal Workspace if absent.
    pub fn seed_builtin_core_data(&self) -> Result<()> {
        let now = now_ms();
        let conn = self.lock_conn();
        for profile in builtin_profiles() {
            let policy_json =
                serde_json::to_string(&profile.default_policy).map_err(ServiceError::storage)?;
            conn.execute(
                "INSERT OR IGNORE INTO agent_profiles
                 (id, name, description, system_instructions, tool_policy_json, default_max_steps, builtin, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)",
                params![
                    profile.id,
                    profile.name,
                    profile.description,
                    profile.system_instructions,
                    policy_json,
                    profile.default_max_steps,
                    now
                ],
            )
            .map_err(ServiceError::storage)?;
        }
        // One-shot migration (guarded by SQLite `PRAGMA user_version`) so existing built-in
        // profiles still at their legacy finite defaults move to unlimited (0), without
        // overwriting any user-customized values (even if the user later sets 40 or 24 again).
        let user_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .map_err(ServiceError::storage)?;
        if user_version < 1 {
            for (id, legacy_steps) in [("coding", 40u32), ("notebook", 24u32), ("assistant", 24u32)]
            {
                conn.execute(
                    "UPDATE agent_profiles
                     SET default_max_steps = 0, updated_at_ms = ?1
                     WHERE id = ?2 AND builtin = 1 AND default_max_steps = ?3",
                    params![now, id, legacy_steps],
                )
                .map_err(ServiceError::storage)?;
            }
            conn.execute_batch("PRAGMA user_version = 1;")
                .map_err(ServiceError::storage)?;
        }
        conn.execute(
            "INSERT OR IGNORE INTO workspaces
             (id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms)
             VALUES (?1, 'Personal', 'personal', 'Default personal assistant workspace', NULL, 'assistant', NULL, NULL, '[]', '', 0, ?2, ?2)",
            params![PERSONAL_WORKSPACE_ID, now],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    /// Crash recovery on daemon startup.
    pub fn recover_core_state(&self) -> Result<(usize, usize)> {
        let now = now_ms();
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        let interrupted_runs = tx
            .execute(
                "UPDATE runs SET state = 'interrupted', updated_at_ms = ?1 WHERE state IN ('running', 'queued')",
                params![now],
            )
            .map_err(ServiceError::storage)?;
        let cancelled_interactions = tx
            .execute(
                "UPDATE interactions SET state = 'cancelled', resolved_at_ms = ?1 WHERE state = 'pending'",
                params![now],
            )
            .map_err(ServiceError::storage)?;
        tx.execute(
            "UPDATE sessions SET status = 'idle', active_run_id = NULL, updated_at_ms = ?1
             WHERE status IN ('running', 'waiting_interaction')",
            params![now],
        )
        .map_err(ServiceError::storage)?;
        tx.commit().map_err(ServiceError::storage)?;
        Ok((interrupted_runs, cancelled_interactions))
    }

    /// Directory for a workspace's obsidian-compatible markdown notes.
    pub fn workspace_notes_dir(&self, workspace_id: &str) -> PathBuf {
        self.root().join("spaces").join(workspace_id).join("notes")
    }

    // =========================================================================
    // AgentProfiles
    // =========================================================================

    pub fn list_profiles(&self) -> Result<Vec<pb::AgentProfile>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, name, description, system_instructions, tool_policy_json, default_max_steps, builtin
                 FROM agent_profiles ORDER BY builtin DESC, id ASC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map([], |row| {
                let policy_json: String = row.get(4)?;
                let default_policy: Option<pb::ExecutionPolicy> =
                    serde_json::from_str(&policy_json).unwrap_or(None);
                Ok(pb::AgentProfile {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    system_instructions: row.get(3)?,
                    default_policy,
                    default_max_steps: row.get::<_, u32>(5)?,
                    builtin: row.get::<_, i64>(6)? != 0,
                })
            })
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    pub fn get_profile(&self, profile_id: &str) -> Result<pb::AgentProfile> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, name, description, system_instructions, tool_policy_json, default_max_steps, builtin
             FROM agent_profiles WHERE id = ?1",
            params![profile_id],
            |row| {
                let policy_json: String = row.get(4)?;
                let default_policy: Option<pb::ExecutionPolicy> =
                    serde_json::from_str(&policy_json).unwrap_or(None);
                Ok(pb::AgentProfile {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    description: row.get(2)?,
                    system_instructions: row.get(3)?,
                    default_policy,
                    default_max_steps: row.get::<_, u32>(5)?,
                    builtin: row.get::<_, i64>(6)? != 0,
                })
            },
        )
        .optional()
        .map_err(ServiceError::storage)?
        .ok_or_else(|| ServiceError::not_found(format!("unknown agent profile: {profile_id}")))
    }

    pub fn upsert_profile(&self, mut profile: pb::AgentProfile) -> Result<pb::AgentProfile> {
        if profile.id.trim().is_empty() {
            profile.id = id("prof");
        }
        if profile.name.trim().is_empty() {
            profile.name = profile.id.clone();
        }
        let policy_json =
            serde_json::to_string(&profile.default_policy).map_err(ServiceError::storage)?;
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO agent_profiles
             (id, name, description, system_instructions, tool_policy_json, default_max_steps, builtin, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET
               name = excluded.name,
               description = excluded.description,
               system_instructions = excluded.system_instructions,
               tool_policy_json = excluded.tool_policy_json,
               default_max_steps = excluded.default_max_steps,
               updated_at_ms = excluded.updated_at_ms",
            params![
                profile.id,
                profile.name,
                profile.description,
                profile.system_instructions,
                policy_json,
                profile.default_max_steps,
                if profile.builtin { 1 } else { 0 },
                now
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(profile)
    }

    pub fn delete_profile(&self, profile_id: &str) -> Result<()> {
        let profile = self.get_profile(profile_id)?;
        if profile.builtin {
            return Err(ServiceError::invalid("cannot delete a built-in profile"));
        }
        let conn = self.lock_conn();
        conn.execute(
            "DELETE FROM agent_profiles WHERE id = ?1",
            params![profile_id],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    // =========================================================================
    // Workspaces
    // =========================================================================

    fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<pb::Workspace> {
        let kind_str: String = row.get(2)?;
        let model_json: Option<String> = row.get(6)?;
        let policy_json: Option<String> = row.get(7)?;
        let mcp_json: String = row.get(8)?;
        Ok(pb::Workspace {
            id: row.get(0)?,
            name: row.get(1)?,
            kind: parse_workspace_kind(&kind_str),
            description: row.get(3)?,
            root_path: row.get(4)?,
            default_profile_id: row.get(5)?,
            default_model: model_json.and_then(|s| serde_json::from_str(&s).ok()),
            policy_override: policy_json.and_then(|s| serde_json::from_str(&s).ok()),
            mcp_servers: serde_json::from_str(&mcp_json).unwrap_or_default(),
            instructions: row.get(9)?,
            archived: row.get::<_, i64>(10)? != 0,
            created_at_ms: row.get(11)?,
            updated_at_ms: row.get(12)?,
        })
    }

    pub fn create_workspace(&self, req: pb::CreateWorkspaceRequest) -> Result<pb::Workspace> {
        let name = req.name.trim().to_string();
        if name.is_empty() {
            return Err(ServiceError::invalid("workspace name must not be empty"));
        }
        let kind = if req.kind == pb::WorkspaceKind::Unspecified as i32 {
            if req.root_path.is_some() {
                pb::WorkspaceKind::Coding as i32
            } else {
                pb::WorkspaceKind::Notebook as i32
            }
        } else {
            req.kind
        };
        let default_profile_id = if req.default_profile_id.trim().is_empty() {
            default_profile_for_kind(
                pb::WorkspaceKind::try_from(kind).unwrap_or(pb::WorkspaceKind::Custom),
            )
            .to_string()
        } else {
            req.default_profile_id.clone()
        };
        let ws = pb::Workspace {
            id: id("ws"),
            name,
            kind,
            description: req.description,
            root_path: req.root_path.filter(|s| !s.trim().is_empty()),
            default_profile_id,
            default_model: req.default_model,
            policy_override: req.policy_override,
            mcp_servers: Vec::new(),
            instructions: req.instructions,
            archived: false,
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
        };
        let model_json = ws
            .default_model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let policy_json = ws
            .policy_override
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO workspaces
             (id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '[]', ?9, 0, ?10, ?11)",
            params![
                ws.id,
                ws.name,
                workspace_kind_str(ws.kind),
                ws.description,
                ws.root_path,
                ws.default_profile_id,
                model_json,
                policy_json,
                ws.instructions,
                ws.created_at_ms,
                ws.updated_at_ms
            ],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                ServiceError::conflict("a workspace already exists for this root_path")
            } else {
                ServiceError::storage(e)
            }
        })?;
        Ok(ws)
    }

    pub fn get_workspace(&self, workspace_id: &str) -> Result<pb::Workspace> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms
             FROM workspaces WHERE id = ?1",
            params![workspace_id],
            Self::row_to_workspace,
        )
        .optional()
        .map_err(ServiceError::storage)?
        .ok_or_else(|| ServiceError::not_found(format!("workspace not found: {workspace_id}")))
    }

    pub fn resolve_local_workspace(
        &self,
        root_path: &str,
        create_if_missing: bool,
    ) -> Result<pb::Workspace> {
        let canonical = crate::domain::canonicalize_clean(Path::new(root_path))
            .unwrap_or_else(|_| {
                crate::domain::strip_windows_verbatim_prefix(PathBuf::from(root_path))
            })
            .to_string_lossy()
            .into_owned();
        {
            let conn = self.lock_conn();
            if let Some(ws) = conn
                .query_row(
                    "SELECT id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms
                     FROM workspaces WHERE root_path = ?1",
                    params![canonical],
                    Self::row_to_workspace,
                )
                .optional()
                .map_err(ServiceError::storage)?
            {
                return Ok(ws);
            }
        }
        if !create_if_missing {
            return Err(ServiceError::not_found(format!(
                "no workspace registered for path: {canonical}"
            )));
        }
        let name = Path::new(&canonical)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("workspace")
            .to_string();
        self.create_workspace(pb::CreateWorkspaceRequest {
            name,
            kind: pb::WorkspaceKind::Coding as i32,
            description: format!("Local coding workspace at {canonical}"),
            root_path: Some(canonical),
            default_profile_id: "coding".into(),
            default_model: None,
            policy_override: None,
            instructions: String::new(),
        })
    }

    pub fn list_workspaces(&self, include_archived: bool) -> Result<Vec<pb::Workspace>> {
        let conn = self.lock_conn();
        let sql = if include_archived {
            "SELECT id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms
             FROM workspaces ORDER BY updated_at_ms DESC"
        } else {
            "SELECT id, name, kind, description, root_path, default_profile_id, default_model_json, tool_policy_json, mcp_servers_json, instructions, archived, created_at_ms, updated_at_ms
             FROM workspaces WHERE archived = 0 ORDER BY updated_at_ms DESC"
        };
        let mut stmt = conn.prepare(sql).map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map([], Self::row_to_workspace)
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    pub fn update_workspace(&self, req: pb::UpdateWorkspaceRequest) -> Result<pb::Workspace> {
        let mut ws = self.get_workspace(&req.id)?;
        if let Some(name) = req.name {
            ws.name = name;
        }
        if let Some(desc) = req.description {
            ws.description = desc;
        }
        if let Some(prof) = req.default_profile_id {
            ws.default_profile_id = prof;
        }
        if req.clear_default_model {
            ws.default_model = None;
        } else if req.default_model.is_some() {
            ws.default_model = req.default_model;
        }
        if req.clear_policy_override {
            ws.policy_override = None;
        } else if req.policy_override.is_some() {
            ws.policy_override = req.policy_override;
        }
        if req.replace_mcp_servers {
            ws.mcp_servers = req.mcp_servers;
        }
        if let Some(instructions) = req.instructions {
            ws.instructions = instructions;
        }
        if let Some(archived) = req.archived {
            ws.archived = archived;
        }
        ws.updated_at_ms = now_ms();
        let model_json = ws
            .default_model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let policy_json = ws
            .policy_override
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let mcp_json = serde_json::to_string(&ws.mcp_servers).map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE workspaces
             SET name=?2, description=?3, default_profile_id=?4, default_model_json=?5,
                 tool_policy_json=?6, mcp_servers_json=?7, instructions=?8, archived=?9, updated_at_ms=?10
             WHERE id=?1",
            params![
                ws.id,
                ws.name,
                ws.description,
                ws.default_profile_id,
                model_json,
                policy_json,
                mcp_json,
                ws.instructions,
                if ws.archived { 1 } else { 0 },
                ws.updated_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(ws)
    }

    pub fn delete_workspace(&self, workspace_id: &str) -> Result<()> {
        if workspace_id == PERSONAL_WORKSPACE_ID {
            return Err(ServiceError::invalid(
                "cannot delete the default personal workspace",
            ));
        }
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM thoughts WHERE conversation_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![workspace_id],
        )
        .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM idempotency_keys WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![workspace_id],
        )
        .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM channel_delivery_cursors WHERE session_id IN (SELECT id FROM sessions WHERE workspace_id = ?1)",
            params![workspace_id],
        )
        .map_err(ServiceError::storage)?;
        let affected = tx
            .execute(
                "DELETE FROM workspaces WHERE id = ?1",
                params![workspace_id],
            )
            .map_err(ServiceError::storage)?;
        if affected == 0 {
            return Err(ServiceError::not_found(format!(
                "workspace not found: {workspace_id}"
            )));
        }
        tx.commit().map_err(ServiceError::storage)?;
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
        Ok(())
    }

    // =========================================================================
    // Sessions
    // =========================================================================

    fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<pb::Session> {
        let status_str: String = row.get(3)?;
        let iso_str: String = row.get(4)?;
        let model_json: Option<String> = row.get(6)?;
        let policy_json: Option<String> = row.get(7)?;
        Ok(pb::Session {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            title: row.get(2)?,
            status: parse_session_status(&status_str),
            isolation: parse_session_isolation(&iso_str),
            profile_id: row.get(5)?,
            model: model_json.and_then(|s| serde_json::from_str(&s).ok()),
            policy_override: policy_json.and_then(|s| serde_json::from_str(&s).ok()),
            active_run_id: row.get(8)?,
            worktree_path: row.get(9)?,
            worktree_branch: row.get(10)?,
            last_seq: row.get(11)?,
            pending_interactions: row.get::<_, u32>(12).unwrap_or(0),
            created_at_ms: row.get(13)?,
            updated_at_ms: row.get(14)?,
            temporary: row.get::<_, i64>(15)? != 0,
        })
    }

    pub fn create_session(
        &self,
        req: pb::CreateSessionRequest,
        worktree_path: Option<String>,
        worktree_branch: Option<String>,
    ) -> Result<pb::Session> {
        let ws = self.get_workspace(&req.workspace_id)?;
        let profile_id = req
            .profile_id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| ws.default_profile_id.clone());
        let isolation = if req.isolation == pb::SessionIsolation::Unspecified as i32 {
            pb::SessionIsolation::SharedDir as i32
        } else {
            req.isolation
        };
        let now = now_ms();
        let session = pb::Session {
            id: id("ses"),
            workspace_id: ws.id,
            title: req.title.unwrap_or_default(),
            status: pb::SessionStatus::Idle as i32,
            isolation,
            profile_id,
            model: req.model.or(ws.default_model),
            policy_override: req.policy_override,
            active_run_id: None,
            worktree_path,
            worktree_branch,
            last_seq: 0,
            pending_interactions: 0,
            created_at_ms: now,
            updated_at_ms: now,
            temporary: req.temporary,
        };
        let model_json = session
            .model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let policy_json = session
            .policy_override
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO sessions
             (id, workspace_id, title, status, isolation, temporary, profile_id, model_json, tool_policy_json, active_run_id, provider_session_id, worktree_path, worktree_branch, last_seq, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, 'idle', ?4, ?5, ?6, ?7, ?8, NULL, NULL, ?9, ?10, 0, ?11, ?12)",
            params![
                session.id,
                session.workspace_id,
                session.title,
                session_isolation_str(session.isolation),
                i64::from(session.temporary),
                session.profile_id,
                model_json,
                policy_json,
                session.worktree_path,
                session.worktree_branch,
                session.created_at_ms,
                session.updated_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(session)
    }

    pub fn get_session(&self, session_id: &str) -> Result<pb::Session> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT s.id, s.workspace_id, s.title, s.status, s.isolation, s.profile_id,
                    s.model_json, s.tool_policy_json, s.active_run_id, s.worktree_path,
                    s.worktree_branch, s.last_seq,
                    (SELECT COUNT(*) FROM interactions i WHERE i.session_id = s.id AND i.state = 'pending'),
                    s.created_at_ms, s.updated_at_ms, s.temporary
             FROM sessions s WHERE s.id = ?1",
            params![session_id],
            Self::row_to_session,
        )
        .optional()
        .map_err(ServiceError::storage)?
        .ok_or_else(|| ServiceError::not_found(format!("session not found: {session_id}")))
    }

    pub fn get_session_provider_session_id(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT provider_session_id FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(ServiceError::storage)
        .map(|opt| opt.flatten())
    }

    pub fn set_session_provider_session_id(
        &self,
        session_id: &str,
        provider_session_id: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions
             SET provider_session_id = ?2,
                 prompt_digest = CASE WHEN provider_session_id IS ?2 THEN prompt_digest ELSE NULL END,
                 updated_at_ms = ?3
             WHERE id = ?1",
            params![session_id, provider_session_id, now_ms()],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn get_session_prompt_digest(&self, session_id: &str) -> Result<Option<String>> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT prompt_digest FROM sessions WHERE id = ?1",
            params![session_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(ServiceError::storage)
        .map(|opt| opt.flatten())
    }

    pub fn set_session_prompt_digest(
        &self,
        session_id: &str,
        prompt_digest: Option<&str>,
    ) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions SET prompt_digest = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![session_id, prompt_digest, now_ms()],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn list_sessions(&self, req: &pb::ListSessionsRequest) -> Result<Vec<pb::Session>> {
        let limit = if req.limit == 0 {
            50
        } else {
            req.limit.min(500)
        } as i64;
        let conn = self.lock_conn();
        let mut sql = String::from(
            "SELECT s.id, s.workspace_id, s.title, s.status, s.isolation, s.profile_id,
                    s.model_json, s.tool_policy_json, s.active_run_id, s.worktree_path,
                    s.worktree_branch, s.last_seq,
                    (SELECT COUNT(*) FROM interactions i WHERE i.session_id = s.id AND i.state = 'pending'),
                    s.created_at_ms, s.updated_at_ms, s.temporary
             FROM sessions s WHERE 1=1",
        );
        if !req.include_archived {
            sql.push_str(" AND s.status != 'archived'");
        }
        if req.workspace_id.is_some() {
            sql.push_str(" AND s.workspace_id = ?1");
        }
        sql.push_str(" ORDER BY s.updated_at_ms DESC LIMIT ?2");
        let rows = if let Some(ws_id) = &req.workspace_id {
            let mut stmt = conn.prepare(&sql).map_err(ServiceError::storage)?;
            let mapped = stmt
                .query_map(params![ws_id, limit], Self::row_to_session)
                .map_err(ServiceError::storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(ServiceError::storage)?;
            mapped
        } else {
            let sql_no_ws = sql.replace("LIMIT ?2", "LIMIT ?1");
            let mut stmt2 = conn.prepare(&sql_no_ws).map_err(ServiceError::storage)?;
            let mapped = stmt2
                .query_map(params![limit], Self::row_to_session)
                .map_err(ServiceError::storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(ServiceError::storage)?;
            mapped
        };
        Ok(rows)
    }

    pub fn update_session(&self, req: pb::UpdateSessionRequest) -> Result<pb::Session> {
        let mut session = self.get_session(&req.id)?;
        if let Some(title) = req.title {
            session.title = title;
        }
        if let Some(profile_id) = req.profile_id {
            session.profile_id = profile_id;
        }
        if req.clear_model {
            session.model = None;
        } else if req.model.is_some() {
            session.model = req.model;
        }
        if req.clear_policy_override {
            session.policy_override = None;
        } else if req.policy_override.is_some() {
            session.policy_override = req.policy_override;
        }
        if let Some(archived) = req.archived {
            session.status = if archived {
                pb::SessionStatus::Archived as i32
            } else {
                pb::SessionStatus::Idle as i32
            };
        }
        session.updated_at_ms = now_ms();
        let model_json = session
            .model
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let policy_json = session
            .policy_override
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions
             SET title=?2, status=?3, profile_id=?4, model_json=?5, tool_policy_json=?6, updated_at_ms=?7
             WHERE id=?1",
            params![
                session.id,
                session.title,
                session_status_str(session.status),
                session.profile_id,
                model_json,
                policy_json,
                session.updated_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(session)
    }

    pub fn set_session_runtime_state(
        &self,
        session_id: &str,
        status: pb::SessionStatus,
        active_run_id: Option<&str>,
    ) -> Result<pb::Session> {
        {
            let conn = self.lock_conn();
            conn.execute(
                "UPDATE sessions SET status = ?2, active_run_id = ?3, updated_at_ms = ?4 WHERE id = ?1",
                params![session_id, session_status_str(status as i32), active_run_id, now_ms()],
            )
            .map_err(ServiceError::storage)?;
        }
        self.get_session(session_id)
    }

    pub fn fork_session(
        &self,
        req: pb::ForkSessionRequest,
        worktree_path: Option<String>,
        worktree_branch: Option<String>,
    ) -> Result<pb::Session> {
        let source = self.get_session(&req.source_session_id)?;
        let up_to = req.up_to_seq.unwrap_or(source.last_seq);
        let new_session = self.create_session(
            pb::CreateSessionRequest {
                workspace_id: source.workspace_id.clone(),
                title: Some(req.title.unwrap_or_else(|| {
                    if source.title.is_empty() {
                        format!("Fork of {}", source.id)
                    } else {
                        format!("{} (fork)", source.title)
                    }
                })),
                profile_id: Some(source.profile_id.clone()),
                model: source.model.clone(),
                isolation: if req.isolation == pb::SessionIsolation::Unspecified as i32 {
                    source.isolation
                } else {
                    req.isolation
                },
                policy_override: source.policy_override.clone(),
                temporary: req.temporary.unwrap_or(source.temporary),
            },
            worktree_path,
            worktree_branch,
        )?;
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        let mut stmt = tx
            .prepare(
                "SELECT seq, kind, payload_json, created_at_ms FROM timeline_items
                 WHERE session_id = ?1 AND seq <= ?2 ORDER BY seq ASC",
            )
            .map_err(ServiceError::storage)?;
        let items: Vec<(i64, String, String, i64)> = stmt
            .query_map(params![source.id, up_to], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .map_err(ServiceError::storage)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)?;
        drop(stmt);
        let mut max_seq = 0i64;
        for (seq, kind, payload_json, created_at_ms) in items {
            let new_item_id = id("itm");
            let mut item: pb::TimelineItem =
                serde_json::from_str(&payload_json).map_err(ServiceError::storage)?;
            item.id = new_item_id.clone();
            item.session_id = new_session.id.clone();
            item.run_id = None;
            let updated_json = serde_json::to_string(&item).map_err(ServiceError::storage)?;
            tx.execute(
                "INSERT INTO timeline_items (session_id, seq, id, run_id, kind, payload_json, created_at_ms)
                 VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6)",
                params![new_session.id, seq, new_item_id, kind, updated_json, created_at_ms],
            )
            .map_err(ServiceError::storage)?;
            max_seq = seq;
        }
        tx.execute(
            "UPDATE sessions SET last_seq = ?2 WHERE id = ?1",
            params![new_session.id, max_seq],
        )
        .map_err(ServiceError::storage)?;
        tx.commit().map_err(ServiceError::storage)?;
        drop(conn);
        self.get_session(&new_session.id)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        let session = self.get_session(session_id)?;
        if session.active_run_id.is_some() {
            return Err(ServiceError::conflict(
                "cannot delete a session with an active run; cancel it first",
            ));
        }
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM thoughts WHERE conversation_id = ?1",
            params![session_id],
        )
        .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM idempotency_keys WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(ServiceError::storage)?;
        tx.execute(
            "DELETE FROM channel_delivery_cursors WHERE session_id = ?1",
            params![session_id],
        )
        .map_err(ServiceError::storage)?;
        tx.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])
            .map_err(ServiceError::storage)?;
        tx.commit().map_err(ServiceError::storage)?;
        let _ = conn.execute_batch("PRAGMA incremental_vacuum(64);");
        Ok(())
    }

    // =========================================================================
    // Timeline Items & Idempotency
    // =========================================================================

    pub fn check_idempotency(
        &self,
        session_id: &str,
        key: &str,
        request_sha256: &str,
    ) -> Result<Option<StoredIdempotency>> {
        if key.is_empty() {
            return Ok(None);
        }
        let conn = self.lock_conn();
        let found: Option<StoredIdempotency> = conn
            .query_row(
                "SELECT request_sha256, item_id, seq, run_id FROM idempotency_keys WHERE session_id = ?1 AND key = ?2",
                params![session_id, key],
                |row| {
                    Ok(StoredIdempotency {
                        request_sha256: row.get(0)?,
                        item_id: row.get(1)?,
                        seq: row.get(2)?,
                        run_id: row.get(3)?,
                    })
                },
            )
            .optional()
            .map_err(ServiceError::storage)?;
        if let Some(existing) = found {
            if existing.request_sha256 != request_sha256 {
                return Err(ServiceError::conflict(
                    "idempotency_key reused with different input payload",
                ));
            }
            return Ok(Some(existing));
        }
        Ok(None)
    }

    pub fn record_idempotency(
        &self,
        session_id: &str,
        key: &str,
        request_sha256: &str,
        item_id: &str,
        seq: i64,
        run_id: Option<&str>,
    ) -> Result<()> {
        if key.is_empty() {
            return Ok(());
        }
        let conn = self.lock_conn();
        conn.execute(
            "INSERT OR IGNORE INTO idempotency_keys (session_id, key, request_sha256, item_id, seq, run_id, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![session_id, key, request_sha256, item_id, seq, run_id, now_ms()],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    /// Atomically increments `sessions.last_seq` and inserts a durable TimelineItem.
    pub fn append_timeline_item(&self, mut item: pb::TimelineItem) -> Result<pb::TimelineItem> {
        if item.id.is_empty() {
            item.id = id("itm");
        }
        if item.created_at_ms == 0 {
            item.created_at_ms = now_ms();
        }
        let kind = timeline_item_kind(&item);
        let mut conn = self.lock_conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        let next_seq: i64 = tx
            .query_row(
                "SELECT last_seq + 1 FROM sessions WHERE id = ?1",
                params![item.session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(ServiceError::storage)?
            .ok_or_else(|| {
                ServiceError::not_found(format!("session not found: {}", item.session_id))
            })?;
        item.seq = next_seq;
        let payload_json = serde_json::to_string(&item).map_err(ServiceError::storage)?;
        tx.execute(
            "INSERT INTO timeline_items (session_id, seq, id, run_id, kind, payload_json, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                item.session_id,
                item.seq,
                item.id,
                item.run_id,
                kind,
                payload_json,
                item.created_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        tx.execute(
            "UPDATE sessions SET last_seq = ?2, updated_at_ms = ?3 WHERE id = ?1",
            params![item.session_id, item.seq, item.created_at_ms],
        )
        .map_err(ServiceError::storage)?;
        tx.commit().map_err(ServiceError::storage)?;
        Ok(item)
    }

    pub fn get_timeline(&self, req: &pb::GetTimelineRequest) -> Result<pb::TimelinePage> {
        let limit = if req.limit == 0 {
            100
        } else {
            req.limit.min(500)
        } as i64;
        let conn = self.lock_conn();
        let mut items = Vec::new();
        let fetch_limit = limit + 1;
        if let Some(after) = req.after_seq {
            let mut stmt = conn
                .prepare(
                    "SELECT payload_json FROM timeline_items
                     WHERE session_id = ?1 AND seq > ?2 ORDER BY seq ASC LIMIT ?3",
                )
                .map_err(ServiceError::storage)?;
            let rows = stmt
                .query_map(params![req.session_id, after, fetch_limit], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(ServiceError::storage)?;
            for raw in rows {
                let raw = raw.map_err(ServiceError::storage)?;
                items.push(serde_json::from_str(&raw).map_err(ServiceError::storage)?);
            }
        } else if let Some(before) = req.before_seq {
            let mut stmt = conn
                .prepare(
                    "SELECT payload_json FROM timeline_items
                     WHERE session_id = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3",
                )
                .map_err(ServiceError::storage)?;
            let rows = stmt
                .query_map(params![req.session_id, before, fetch_limit], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(ServiceError::storage)?;
            for raw in rows {
                let raw = raw.map_err(ServiceError::storage)?;
                items.push(serde_json::from_str(&raw).map_err(ServiceError::storage)?);
            }
            items.reverse();
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT payload_json FROM timeline_items
                     WHERE session_id = ?1 ORDER BY seq DESC LIMIT ?2",
                )
                .map_err(ServiceError::storage)?;
            let rows = stmt
                .query_map(params![req.session_id, fetch_limit], |r| {
                    r.get::<_, String>(0)
                })
                .map_err(ServiceError::storage)?;
            for raw in rows {
                let raw = raw.map_err(ServiceError::storage)?;
                items.push(serde_json::from_str(&raw).map_err(ServiceError::storage)?);
            }
            items.reverse();
        }
        let has_more = items.len() as i64 > limit;
        if has_more {
            if req.after_seq.is_some() {
                items.truncate(limit as usize);
            } else {
                items.drain(..(items.len() - limit as usize));
            }
        }
        Ok(pb::TimelinePage { items, has_more })
    }

    pub fn get_timeline_item(&self, session_id: &str, item_id: &str) -> Result<pb::TimelineItem> {
        let conn = self.lock_conn();
        let raw: Option<String> = conn
            .query_row(
                "SELECT payload_json FROM timeline_items
                 WHERE session_id = ?1 AND id = ?2
                 LIMIT 1",
                params![session_id, item_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(ServiceError::storage)?;
        let raw = raw.ok_or_else(|| {
            ServiceError::not_found(format!(
                "timeline item not found: session={session_id} item={item_id}"
            ))
        })?;
        serde_json::from_str(&raw).map_err(ServiceError::storage)
    }

    // =========================================================================
    // Runs
    // =========================================================================

    pub fn create_run(
        &self,
        session_id: &str,
        trigger_kind: &str,
        origin: &pb::InputOrigin,
    ) -> Result<RunRecord> {
        let now = now_ms();
        let run = RunRecord {
            id: id("run"),
            session_id: session_id.to_string(),
            state: "running".into(),
            trigger_kind: trigger_kind.to_string(),
            origin: origin.clone(),
            model_used: None,
            usage: None,
            error: None,
            finish_reason: None,
            elapsed_ms: 0,
            created_at_ms: now,
            updated_at_ms: now,
        };
        let origin_json = serde_json::to_string(&run.origin).map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO runs (id, session_id, state, trigger_kind, origin_json, created_at_ms, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                run.id,
                run.session_id,
                run.state,
                run.trigger_kind,
                origin_json,
                run.created_at_ms,
                run.updated_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(run)
    }

    pub fn finish_run(&self, run_id: &str, state: &str, finish: RunFinish<'_>) -> Result<()> {
        let usage_json = finish
            .usage
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let error_json = finish
            .error
            .map(serde_json::to_string)
            .transpose()
            .map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE runs
             SET state = ?2, model_used = ?3, usage_json = ?4, error_json = ?5, finish_reason = ?6, elapsed_ms = ?7, updated_at_ms = ?8
             WHERE id = ?1",
            params![
                run_id,
                state,
                finish.model_used,
                usage_json,
                error_json,
                finish.finish_reason,
                finish.elapsed_ms as i64,
                now_ms()
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn get_session_run_status(
        &self,
        session_id: &str,
        run_id: &str,
    ) -> Result<Option<pb::RunStatusChanged>> {
        let conn = self.lock_conn();
        let row = conn
            .query_row(
                "SELECT id, state, error_json, usage_json, elapsed_ms, finish_reason
                 FROM runs
                 WHERE id = ?1 AND session_id = ?2",
                params![run_id, session_id],
                |row| {
                    let id: String = row.get(0)?;
                    let state_str: String = row.get(1)?;
                    let error_json: Option<String> = row.get(2)?;
                    let usage_json: Option<String> = row.get(3)?;
                    let elapsed_ms: i64 = row.get(4)?;
                    let finish_reason: Option<String> = row.get(5)?;
                    Ok((
                        id,
                        state_str,
                        error_json,
                        usage_json,
                        elapsed_ms,
                        finish_reason,
                    ))
                },
            )
            .optional()
            .map_err(ServiceError::storage)?;
        let Some((id, state_str, error_json, usage_json, elapsed_ms, finish_reason)) = row else {
            return Ok(None);
        };
        let error: Option<pb::ErrorDetail> = error_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        let usage: Option<pb::TokenUsage> = usage_json
            .as_deref()
            .and_then(|s| serde_json::from_str(s).ok());
        Ok(Some(pb::RunStatusChanged {
            run_id: id,
            state: run_state_from_str(&state_str),
            error,
            usage,
            elapsed_ms: elapsed_ms.max(0) as u64,
            finish_reason,
        }))
    }

    // =========================================================================
    // Interactions (Atomic CAS)
    // =========================================================================

    fn row_to_interaction(row: &rusqlite::Row<'_>) -> rusqlite::Result<pb::Interaction> {
        let state_str: String = row.get(4)?;
        let prompt_json: String = row.get(5)?;
        let resolution_json: Option<String> = row.get(6)?;
        let prompt_wrapper: pb::Interaction =
            serde_json::from_str(&prompt_json).unwrap_or_default();
        let resolution: Option<pb::InteractionResolution> =
            resolution_json.and_then(|s| serde_json::from_str(&s).ok());
        Ok(pb::Interaction {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            session_id: row.get(2)?,
            run_id: row.get(3)?,
            state: parse_interaction_state(&state_str),
            created_at_ms: row.get(7)?,
            expires_at_ms: row.get(8)?,
            prompt: prompt_wrapper.prompt,
            resolution,
        })
    }

    pub fn create_interaction(&self, mut ix: pb::Interaction) -> Result<pb::Interaction> {
        if ix.id.is_empty() {
            ix.id = id("ix");
        }
        if ix.created_at_ms == 0 {
            ix.created_at_ms = now_ms();
        }
        ix.state = pb::InteractionState::Pending as i32;
        let kind = interaction_kind(&ix);
        let prompt_json = serde_json::to_string(&ix).map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO interactions
             (id, workspace_id, session_id, run_id, kind, state, prompt_json, resolution_json, created_at_ms, expires_at_ms, resolved_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, NULL, ?7, ?8, NULL)",
            params![
                ix.id,
                ix.workspace_id,
                ix.session_id,
                ix.run_id,
                kind,
                prompt_json,
                ix.created_at_ms,
                ix.expires_at_ms
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(ix)
    }

    pub fn get_interaction(&self, interaction_id: &str) -> Result<pb::Interaction> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, workspace_id, session_id, run_id, state, prompt_json, resolution_json, created_at_ms, expires_at_ms
             FROM interactions WHERE id = ?1",
            params![interaction_id],
            Self::row_to_interaction,
        )
        .optional()
        .map_err(ServiceError::storage)?
        .ok_or_else(|| ServiceError::not_found(format!("interaction not found: {interaction_id}")))
    }

    pub fn list_pending_interactions(
        &self,
        workspace_id: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Vec<pb::Interaction>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, workspace_id, session_id, run_id, state, prompt_json, resolution_json, created_at_ms, expires_at_ms
                 FROM interactions
                 WHERE state = 'pending'
                   AND (?1 IS NULL OR workspace_id = ?1)
                   AND (?2 IS NULL OR session_id = ?2)
                 ORDER BY created_at_ms ASC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(params![workspace_id, session_id], Self::row_to_interaction)
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    /// Atomic CAS: transitions a `pending` interaction to `resolved`. First responder wins!
    pub fn resolve_interaction_cas(
        &self,
        interaction_id: &str,
        resolution: pb::InteractionResolution,
    ) -> Result<pb::Interaction> {
        let res_json = serde_json::to_string(&resolution).map_err(ServiceError::storage)?;
        let resolved_at = if resolution.resolved_at_ms == 0 {
            now_ms()
        } else {
            resolution.resolved_at_ms
        };
        let affected = {
            let conn = self.lock_conn();
            conn.execute(
                "UPDATE interactions
                 SET state = 'resolved', resolution_json = ?2, resolved_at_ms = ?3
                 WHERE id = ?1 AND state = 'pending'",
                params![interaction_id, res_json, resolved_at],
            )
            .map_err(ServiceError::storage)?
        };
        if affected == 0 {
            let existing = self.get_interaction(interaction_id)?;
            return Err(ServiceError::conflict(format!(
                "interaction {} is already {}",
                interaction_id,
                interaction_state_str(existing.state)
            )));
        }
        self.get_interaction(interaction_id)
    }

    pub fn cancel_interaction(&self, interaction_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE interactions SET state = 'cancelled', resolved_at_ms = ?2 WHERE id = ?1 AND state = 'pending'",
            params![interaction_id, now_ms()],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    // =========================================================================
    // Channels & ChannelBindings
    // =========================================================================

    pub fn register_channel(&self, req: pb::RegisterChannelRequest) -> Result<pb::Channel> {
        if req.id.trim().is_empty() {
            return Err(ServiceError::invalid("channel id must not be empty"));
        }
        let now = now_ms();
        let caps = req.capabilities.unwrap_or_default();
        let caps_json = serde_json::to_string(&caps).map_err(ServiceError::storage)?;
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO channels (id, kind, display_name, capabilities_json, last_seen_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(id) DO UPDATE SET
               kind = excluded.kind,
               display_name = excluded.display_name,
               capabilities_json = excluded.capabilities_json,
               last_seen_ms = excluded.last_seen_ms",
            params![
                req.id,
                channel_kind_str(req.kind),
                req.display_name,
                caps_json,
                now
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(pb::Channel {
            id: req.id,
            kind: req.kind,
            display_name: req.display_name,
            capabilities: Some(caps),
            online: true,
            last_seen_ms: now,
        })
    }

    pub fn heartbeat_channel(&self, channel_id: &str) -> Result<pb::Channel> {
        let now = now_ms();
        let conn = self.lock_conn();
        let affected = conn
            .execute(
                "UPDATE channels SET last_seen_ms = ?2 WHERE id = ?1",
                params![channel_id, now],
            )
            .map_err(ServiceError::storage)?;
        if affected == 0 {
            return Err(ServiceError::not_found(format!(
                "channel not found: {channel_id}"
            )));
        }
        conn.query_row(
            "SELECT id, kind, display_name, capabilities_json, last_seen_ms FROM channels WHERE id = ?1",
            params![channel_id],
            |row| {
                let kind_str: String = row.get(1)?;
                let caps_json: String = row.get(3)?;
                let last_seen_ms: i64 = row.get(4)?;
                Ok(pb::Channel {
                    id: row.get(0)?,
                    kind: parse_channel_kind(&kind_str),
                    display_name: row.get(2)?,
                    capabilities: serde_json::from_str(&caps_json).ok(),
                    online: true,
                    last_seen_ms,
                })
            },
        )
        .map_err(ServiceError::storage)
    }

    pub fn unregister_channel(&self, channel_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute("DELETE FROM channels WHERE id = ?1", params![channel_id])
            .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn list_channels(&self) -> Result<Vec<pb::Channel>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare("SELECT id, kind, display_name, capabilities_json, last_seen_ms FROM channels ORDER BY id ASC")
            .map_err(ServiceError::storage)?;
        let now = now_ms();
        let rows = stmt
            .query_map([], |row| {
                let kind_str: String = row.get(1)?;
                let caps_json: String = row.get(3)?;
                let last_seen_ms: i64 = row.get(4)?;
                Ok(pb::Channel {
                    id: row.get(0)?,
                    kind: parse_channel_kind(&kind_str),
                    display_name: row.get(2)?,
                    capabilities: serde_json::from_str(&caps_json).ok(),
                    online: now.saturating_sub(last_seen_ms) < 120_000,
                    last_seen_ms,
                })
            })
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    fn row_to_binding(row: &rusqlite::Row<'_>) -> rusqlite::Result<pb::ChannelBinding> {
        let ext_thread: String = row.get(3)?;
        let policy_str: String = row.get(4)?;
        let actors_json: String = row.get(7)?;
        Ok(pb::ChannelBinding {
            id: row.get(0)?,
            channel_id: row.get(1)?,
            external_chat_id: row.get(2)?,
            external_thread_id: if ext_thread.is_empty() {
                None
            } else {
                Some(ext_thread)
            },
            routing_policy: parse_routing_policy(&policy_str),
            workspace_id: row.get(5)?,
            session_id: row.get(6)?,
            allowed_actor_ids: serde_json::from_str(&actors_json).unwrap_or_default(),
            allow_approvals: row.get::<_, i64>(8)? != 0,
            last_delivered_seq: row.get(9)?,
            updated_at_ms: row.get(10)?,
            session_delivered_seqs: std::collections::HashMap::new(),
        })
    }

    fn load_binding_cursors(
        conn: &rusqlite::Connection,
        binding_id: &str,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let mut stmt = conn
            .prepare(
                "SELECT session_id, delivered_seq FROM channel_delivery_cursors WHERE binding_id = ?1",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(params![binding_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .map_err(ServiceError::storage)?;
        let mut map = std::collections::HashMap::new();
        for row in rows {
            let (sid, seq) = row.map_err(ServiceError::storage)?;
            map.insert(sid, seq);
        }
        Ok(map)
    }

    pub fn upsert_binding(&self, req: pb::UpsertBindingRequest) -> Result<pb::ChannelBinding> {
        let binding_id = req
            .id
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| id("bnd"));
        let ext_thread = req.external_thread_id.clone().unwrap_or_default();
        let actors_json =
            serde_json::to_string(&req.allowed_actor_ids).map_err(ServiceError::storage)?;
        let now = now_ms();
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO channel_bindings
             (id, channel_id, external_chat_id, external_thread_id, routing_policy, workspace_id, session_id, allowed_actor_ids_json, allow_approvals, last_delivered_seq, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, ?10)
             ON CONFLICT(channel_id, external_chat_id, external_thread_id) DO UPDATE SET
               routing_policy = excluded.routing_policy,
               workspace_id = excluded.workspace_id,
               session_id = excluded.session_id,
               allowed_actor_ids_json = excluded.allowed_actor_ids_json,
               allow_approvals = excluded.allow_approvals,
               updated_at_ms = excluded.updated_at_ms",
            params![
                binding_id,
                req.channel_id,
                req.external_chat_id,
                ext_thread,
                routing_policy_str(req.routing_policy),
                req.workspace_id,
                req.session_id,
                actors_json,
                if req.allow_approvals { 1 } else { 0 },
                now
            ],
        )
        .map_err(ServiceError::storage)?;
        let mut binding = conn
            .query_row(
                "SELECT id, channel_id, external_chat_id, external_thread_id, routing_policy, workspace_id, session_id, allowed_actor_ids_json, allow_approvals, last_delivered_seq, updated_at_ms
                 FROM channel_bindings
                 WHERE channel_id = ?1 AND external_chat_id = ?2 AND external_thread_id = ?3",
                params![req.channel_id, req.external_chat_id, ext_thread],
                Self::row_to_binding,
            )
            .map_err(ServiceError::storage)?;
        binding.session_delivered_seqs = Self::load_binding_cursors(&conn, &binding.id)?;
        Ok(binding)
    }

    pub fn list_bindings(&self, req: &pb::ListBindingsRequest) -> Result<Vec<pb::ChannelBinding>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, channel_id, external_chat_id, external_thread_id, routing_policy, workspace_id, session_id, allowed_actor_ids_json, allow_approvals, last_delivered_seq, updated_at_ms
                 FROM channel_bindings
                 WHERE (?1 IS NULL OR channel_id = ?1)
                   AND (?2 IS NULL OR workspace_id = ?2)
                   AND (?3 IS NULL OR session_id = ?3)
                 ORDER BY updated_at_ms DESC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(
                params![req.channel_id, req.workspace_id, req.session_id],
                Self::row_to_binding,
            )
            .map_err(ServiceError::storage)?;
        let mut bindings = rows
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)?;
        for b in &mut bindings {
            b.session_delivered_seqs = Self::load_binding_cursors(&conn, &b.id)?;
        }
        Ok(bindings)
    }

    pub fn get_binding(&self, binding_id: &str) -> Result<pb::ChannelBinding> {
        let conn = self.lock_conn();
        let mut binding = conn
            .query_row(
                "SELECT id, channel_id, external_chat_id, external_thread_id, routing_policy, workspace_id, session_id, allowed_actor_ids_json, allow_approvals, last_delivered_seq, updated_at_ms
                 FROM channel_bindings WHERE id = ?1",
                params![binding_id],
                Self::row_to_binding,
            )
            .optional()
            .map_err(ServiceError::storage)?
            .ok_or_else(|| ServiceError::not_found(format!("channel binding not found: {binding_id}")))?;
        binding.session_delivered_seqs = Self::load_binding_cursors(&conn, &binding.id)?;
        Ok(binding)
    }

    pub fn delete_binding(&self, binding_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "DELETE FROM channel_bindings WHERE id = ?1",
            params![binding_id],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn ack_delivery(
        &self,
        binding_id: &str,
        session_id: &str,
        delivered_seq: i64,
    ) -> Result<()> {
        let now = now_ms();
        let conn = self.lock_conn();
        if !session_id.trim().is_empty() {
            conn.execute(
                "INSERT INTO channel_delivery_cursors (binding_id, session_id, delivered_seq, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(binding_id, session_id) DO UPDATE SET
                   delivered_seq = MAX(delivered_seq, excluded.delivered_seq),
                   updated_at_ms = excluded.updated_at_ms",
                params![binding_id, session_id, delivered_seq, now],
            )
            .map_err(ServiceError::storage)?;
        }
        conn.execute(
            "UPDATE channel_bindings
             SET last_delivered_seq = MAX(last_delivered_seq, ?2), updated_at_ms = ?3
             WHERE id = ?1",
            params![binding_id, delivered_seq, now],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn get_delivery_cursor(&self, binding_id: &str, session_id: &str) -> Result<i64> {
        let conn = self.lock_conn();
        let seq: Option<i64> = conn
            .query_row(
                "SELECT delivered_seq FROM channel_delivery_cursors WHERE binding_id = ?1 AND session_id = ?2",
                params![binding_id, session_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(ServiceError::storage)?;
        Ok(seq.unwrap_or(0))
    }

    pub fn clear_session_worktree(&self, session_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE sessions SET worktree_path = NULL, worktree_branch = NULL, updated_at_ms = ?2 WHERE id = ?1",
            params![session_id, now_ms()],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    // =========================================================================
    // Triggers
    // =========================================================================

    fn row_to_trigger(row: &rusqlite::Row<'_>) -> rusqlite::Result<pb::Trigger> {
        let kind: String = row.get(5)?;
        let spec: String = row.get(6)?;
        let notify_json: String = row.get(9)?;
        let schedule = match kind.as_str() {
            "cron" => Some(pb::trigger::Schedule::CronExpr(spec)),
            "webhook" => Some(pb::trigger::Schedule::WebhookSlug(spec)),
            "file_watch" => Some(pb::trigger::Schedule::FileWatchGlob(spec)),
            _ => None,
        };
        Ok(pb::Trigger {
            id: row.get(0)?,
            workspace_id: row.get(1)?,
            target_session_id: row.get(2)?,
            name: row.get(3)?,
            enabled: row.get::<_, i64>(4)? != 0,
            prompt_template: row.get(7)?,
            webhook_secret_ref: row.get(8)?,
            schedule,
            notify_binding_ids: serde_json::from_str(&notify_json).unwrap_or_default(),
            last_fired_at_ms: row.get(10)?,
            next_fire_at_ms: row.get(11)?,
        })
    }

    pub fn upsert_trigger(&self, req: pb::UpsertTriggerRequest) -> Result<pb::Trigger> {
        let trigger_id = req
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id("trg"));
        let (schedule_kind, schedule_spec, next_fire_at_ms) = match req.schedule.as_ref() {
            Some(pb::upsert_trigger_request::Schedule::CronExpr(expr)) => {
                crate::core::triggers::validate_cron_expr(expr)?;
                let next = if req.enabled {
                    crate::core::triggers::next_cron_fire_ms(expr, now_ms())
                } else {
                    None
                };
                ("cron", expr.as_str(), next)
            }
            Some(pb::upsert_trigger_request::Schedule::WebhookSlug(slug)) => {
                if slug.trim().is_empty() {
                    return Err(ServiceError::invalid("webhook_slug must not be empty"));
                }
                ("webhook", slug.trim(), None)
            }
            Some(pb::upsert_trigger_request::Schedule::FileWatchGlob(_)) => {
                return Err(ServiceError::new(
                    crate::domain::ErrorCode::UnsupportedCapability,
                    "trigger",
                    "file_watch_glob triggers are not supported; use cron_expr or webhook_slug",
                ))
            }
            None => {
                return Err(ServiceError::invalid(
                    "trigger must specify cron_expr or webhook_slug",
                ))
            }
        };
        let notify_json =
            serde_json::to_string(&req.notify_binding_ids).map_err(ServiceError::storage)?;
        {
            let conn = self.lock_conn();
            conn.execute(
                "INSERT INTO triggers
                 (id, workspace_id, target_session_id, name, enabled, schedule_kind, schedule_spec, prompt_template, webhook_secret_ref, notify_bindings_json, last_fired_at_ms, next_fire_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL, ?11)
                 ON CONFLICT(id) DO UPDATE SET
                   workspace_id = excluded.workspace_id,
                   target_session_id = excluded.target_session_id,
                   name = excluded.name,
                   enabled = excluded.enabled,
                   schedule_kind = excluded.schedule_kind,
                   schedule_spec = excluded.schedule_spec,
                   prompt_template = excluded.prompt_template,
                   webhook_secret_ref = excluded.webhook_secret_ref,
                   notify_bindings_json = excluded.notify_bindings_json,
                   next_fire_at_ms = excluded.next_fire_at_ms",
                params![
                    trigger_id,
                    req.workspace_id,
                    req.target_session_id,
                    req.name,
                    if req.enabled { 1 } else { 0 },
                    schedule_kind,
                    schedule_spec,
                    req.prompt_template,
                    req.webhook_secret_ref,
                    notify_json,
                    next_fire_at_ms,
                ],
            )
            .map_err(ServiceError::storage)?;
        }
        self.get_trigger(&trigger_id)
    }

    pub fn get_trigger(&self, trigger_id: &str) -> Result<pb::Trigger> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, workspace_id, target_session_id, name, enabled, schedule_kind, schedule_spec, prompt_template, webhook_secret_ref, notify_bindings_json, last_fired_at_ms, next_fire_at_ms
             FROM triggers WHERE id = ?1",
            params![trigger_id],
            Self::row_to_trigger,
        )
        .optional()
        .map_err(ServiceError::storage)?
        .ok_or_else(|| ServiceError::not_found(format!("trigger not found: {trigger_id}")))
    }

    pub fn find_webhook_trigger(&self, slug: &str) -> Result<Option<pb::Trigger>> {
        let conn = self.lock_conn();
        conn.query_row(
            "SELECT id, workspace_id, target_session_id, name, enabled, schedule_kind, schedule_spec, prompt_template, webhook_secret_ref, notify_bindings_json, last_fired_at_ms, next_fire_at_ms
             FROM triggers WHERE enabled = 1 AND schedule_kind = 'webhook' AND schedule_spec = ?1",
            params![slug],
            Self::row_to_trigger,
        )
        .optional()
        .map_err(ServiceError::storage)
    }

    pub fn list_triggers(&self, workspace_id: Option<&str>) -> Result<Vec<pb::Trigger>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, workspace_id, target_session_id, name, enabled, schedule_kind, schedule_spec, prompt_template, webhook_secret_ref, notify_bindings_json, last_fired_at_ms, next_fire_at_ms
                 FROM triggers WHERE (?1 IS NULL OR workspace_id = ?1) ORDER BY id ASC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(params![workspace_id], Self::row_to_trigger)
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    pub fn delete_trigger(&self, trigger_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute("DELETE FROM triggers WHERE id = ?1", params![trigger_id])
            .map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn mark_trigger_fired(
        &self,
        trigger_id: &str,
        fired_at_ms: i64,
        next_fire_at_ms: Option<i64>,
    ) -> Result<()> {
        let conn = self.lock_conn();
        conn.execute(
            "UPDATE triggers SET last_fired_at_ms = ?2, next_fire_at_ms = ?3 WHERE id = ?1",
            params![trigger_id, fired_at_ms, next_fire_at_ms],
        )
        .map_err(ServiceError::storage)?;
        Ok(())
    }

    // =========================================================================
    // Principals (Scoped Tokens)
    // =========================================================================

    pub fn create_principal(
        &self,
        req: pb::CreatePrincipalRequest,
    ) -> Result<pb::CreatePrincipalResponse> {
        let bearer_token = format!(
            "vxc_{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        );
        let token_sha256 = digest(bearer_token.as_bytes());
        let scopes = req.scopes.unwrap_or_default();
        let scopes_json = serde_json::to_string(&scopes).map_err(ServiceError::storage)?;
        let now = now_ms();
        let kind = if req.kind == pb::PrincipalKind::Unspecified as i32 {
            pb::PrincipalKind::ApiClient as i32
        } else {
            req.kind
        };
        let principal = pb::Principal {
            id: id("prn"),
            kind,
            label: req.label,
            scopes: Some(scopes),
            revoked: false,
            created_at_ms: now,
            last_used_ms: None,
        };
        let conn = self.lock_conn();
        conn.execute(
            "INSERT INTO principals (id, kind, label, token_sha256, scopes_json, revoked, created_at_ms, last_used_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, NULL)",
            params![
                principal.id,
                principal_kind_str(principal.kind),
                principal.label,
                token_sha256,
                scopes_json,
                now
            ],
        )
        .map_err(ServiceError::storage)?;
        Ok(pb::CreatePrincipalResponse {
            principal: Some(principal),
            bearer_token,
        })
    }

    pub fn verify_principal_token(&self, token: &str) -> Result<Option<pb::Principal>> {
        let hash = digest(token.as_bytes());
        let conn = self.lock_conn();
        let found: Option<pb::Principal> = conn
            .query_row(
                "SELECT id, kind, label, scopes_json, revoked, created_at_ms, last_used_ms
                 FROM principals WHERE token_sha256 = ?1",
                params![hash],
                |row| {
                    let kind_str: String = row.get(1)?;
                    let scopes_json: String = row.get(3)?;
                    Ok(pb::Principal {
                        id: row.get(0)?,
                        kind: parse_principal_kind(&kind_str),
                        label: row.get(2)?,
                        scopes: serde_json::from_str(&scopes_json).ok(),
                        revoked: row.get::<_, i64>(4)? != 0,
                        created_at_ms: row.get(5)?,
                        last_used_ms: row.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(ServiceError::storage)?;
        if let Some(p) = found {
            if p.revoked {
                return Ok(None);
            }
            let _ = conn.execute(
                "UPDATE principals SET last_used_ms = ?2 WHERE id = ?1",
                params![p.id, now_ms()],
            );
            return Ok(Some(p));
        }
        Ok(None)
    }

    pub fn list_principals(&self) -> Result<Vec<pb::Principal>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT id, kind, label, scopes_json, revoked, created_at_ms, last_used_ms
                 FROM principals ORDER BY created_at_ms DESC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map([], |row| {
                let kind_str: String = row.get(1)?;
                let scopes_json: String = row.get(3)?;
                Ok(pb::Principal {
                    id: row.get(0)?,
                    kind: parse_principal_kind(&kind_str),
                    label: row.get(2)?,
                    scopes: serde_json::from_str(&scopes_json).ok(),
                    revoked: row.get::<_, i64>(4)? != 0,
                    created_at_ms: row.get(5)?,
                    last_used_ms: row.get(6)?,
                })
            })
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }

    pub fn revoke_principal(&self, principal_id: &str) -> Result<()> {
        let conn = self.lock_conn();
        let affected = conn
            .execute(
                "UPDATE principals SET revoked = 1 WHERE id = ?1",
                params![principal_id],
            )
            .map_err(ServiceError::storage)?;
        if affected == 0 {
            return Err(ServiceError::not_found(format!(
                "principal not found: {principal_id}"
            )));
        }
        Ok(())
    }

    // =========================================================================
    // Notes (SQLite + Obsidian-compatible Markdown files + FTS5 indexing)
    // =========================================================================

    pub fn save_note(&self, req: pb::SaveNoteRequest) -> Result<pb::NoteRecord> {
        self.get_workspace(&req.workspace_id)?;
        let slug = sanitize_slug(&req.slug)?;
        let title = if req.title.trim().is_empty() {
            slug.clone()
        } else {
            req.title.trim().to_string()
        };
        let now = now_ms();
        let note = pb::NoteRecord {
            workspace_id: req.workspace_id.clone(),
            slug: slug.clone(),
            title,
            content: req.content,
            tags: req.tags,
            updated_at_ms: now,
        };
        let tags_json = serde_json::to_string(&note.tags).map_err(ServiceError::storage)?;
        {
            let conn = self.lock_conn();
            conn.execute(
                "INSERT INTO notes (workspace_id, slug, title, content, tags_json, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(workspace_id, slug) DO UPDATE SET
                   title = excluded.title,
                   content = excluded.content,
                   tags_json = excluded.tags_json,
                   updated_at_ms = excluded.updated_at_ms",
                params![
                    note.workspace_id,
                    note.slug,
                    note.title,
                    note.content,
                    tags_json,
                    note.updated_at_ms
                ],
            )
            .map_err(ServiceError::storage)?;
        }
        // Mirror to VOLVOXCODE_HOME/spaces/<ws_id>/notes/<slug>.md (Obsidian-compatible)
        let dir = self.workspace_notes_dir(&note.workspace_id);
        std::fs::create_dir_all(&dir).map_err(ServiceError::storage)?;
        let md_path = dir.join(format!("{slug}.md"));
        let rendered = format_markdown_note(&note);
        std::fs::write(&md_path, &rendered).map_err(ServiceError::storage)?;
        // Incrementally index just this note into FTS5 under source "ws:<workspace_id>:notes".
        let source = format!("ws:{}:notes", note.workspace_id);
        let hash = digest(rendered.as_bytes());
        let _ = self.upsert_knowledge_document(&source, &format!("{slug}.md"), &hash, &rendered);
        Ok(note)
    }

    pub fn list_notes(&self, workspace_id: &str) -> Result<Vec<pb::NoteRecord>> {
        let conn = self.lock_conn();
        let mut stmt = conn
            .prepare(
                "SELECT workspace_id, slug, title, content, tags_json, updated_at_ms
                 FROM notes WHERE workspace_id = ?1 ORDER BY updated_at_ms DESC",
            )
            .map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(params![workspace_id], |row| {
                let tags_json: String = row.get(4)?;
                Ok(pb::NoteRecord {
                    workspace_id: row.get(0)?,
                    slug: row.get(1)?,
                    title: row.get(2)?,
                    content: row.get(3)?,
                    tags: serde_json::from_str(&tags_json).unwrap_or_default(),
                    updated_at_ms: row.get(5)?,
                })
            })
            .map_err(ServiceError::storage)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(ServiceError::storage)
    }
}

#[cfg(test)]
mod prompt_digest_tests {
    use super::*;

    #[test]
    fn session_prompt_digest_persists_and_clears_on_provider_session_change() {
        let dir = std::env::temp_dir().join(format!(
            "volvox_prompt_digest_test_{}_{}",
            std::process::id(),
            now_ms()
        ));
        let store = Store::open(&dir).unwrap();
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "ws".into(),
                root_path: Some(dir.display().to_string()),
                ..Default::default()
            })
            .unwrap();
        let ses = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: ws.id,
                    title: Some("t".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();

        assert_eq!(store.get_session_prompt_digest(&ses.id).unwrap(), None);

        store
            .set_session_provider_session_id(&ses.id, Some("ps1"))
            .unwrap();
        store
            .set_session_prompt_digest(&ses.id, Some("digest-a"))
            .unwrap();
        assert_eq!(
            store.get_session_prompt_digest(&ses.id).unwrap().as_deref(),
            Some("digest-a")
        );

        // Re-setting the same provider_session_id preserves prompt_digest.
        store
            .set_session_provider_session_id(&ses.id, Some("ps1"))
            .unwrap();
        assert_eq!(
            store.get_session_prompt_digest(&ses.id).unwrap().as_deref(),
            Some("digest-a")
        );

        // Switching to a different provider_session_id automatically invalidates prompt_digest.
        store
            .set_session_provider_session_id(&ses.id, Some("ps2"))
            .unwrap();
        assert_eq!(store.get_session_prompt_digest(&ses.id).unwrap(), None);

        // Clearing provider_session_id also invalidates prompt_digest.
        store
            .set_session_prompt_digest(&ses.id, Some("digest-b"))
            .unwrap();
        store
            .set_session_provider_session_id(&ses.id, None)
            .unwrap();
        assert_eq!(store.get_session_prompt_digest(&ses.id).unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_session_and_workspace_remove_idempotency_keys_and_delivery_cursors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ws = store
            .create_workspace(pb::CreateWorkspaceRequest {
                name: "cleanup-ws".into(),
                root_path: Some(dir.path().display().to_string()),
                ..Default::default()
            })
            .unwrap();
        let make_ses = |title: &str| {
            store
                .create_session(
                    pb::CreateSessionRequest {
                        workspace_id: ws.id.clone(),
                        title: Some(title.into()),
                        ..Default::default()
                    },
                    None,
                    None,
                )
                .unwrap()
        };
        let s1 = make_ses("s1");
        let s2 = make_ses("s2");

        // Register channel + binding + cursors + idempotency keys for both sessions.
        store
            .register_channel(pb::RegisterChannelRequest {
                id: "ch1".into(),
                kind: pb::ChannelKind::Telegram as i32,
                display_name: "TG".into(),
                capabilities: None,
            })
            .unwrap();
        let binding = store
            .upsert_binding(pb::UpsertBindingRequest {
                id: None,
                channel_id: "ch1".into(),
                external_chat_id: "chat-1".into(),
                external_thread_id: None,
                routing_policy: pb::RoutingPolicy::FixedSession as i32,
                workspace_id: ws.id.clone(),
                session_id: Some(s1.id.clone()),
                allowed_actor_ids: vec![],
                allow_approvals: false,
            })
            .unwrap();
        for sid in [&s1.id, &s2.id] {
            store.ack_delivery(&binding.id, sid, 5).unwrap();
            let conn = store.lock_conn();
            conn.execute(
                "INSERT INTO idempotency_keys(session_id,key,request_sha256,item_id,seq,run_id,created_at_ms)
                 VALUES(?1,'k1','sha','itm1',1,NULL,100)",
                params![sid],
            )
            .unwrap();
        }

        // Deleting s1 removes its idempotency_keys and channel_delivery_cursors while keeping s2's.
        store.delete_session(&s1.id).unwrap();
        {
            let conn = store.lock_conn();
            let s1_idem: i64 = conn
                .query_row(
                    "SELECT count(*) FROM idempotency_keys WHERE session_id = ?1",
                    params![s1.id],
                    |r| r.get(0),
                )
                .unwrap();
            let s1_cur: i64 = conn
                .query_row(
                    "SELECT count(*) FROM channel_delivery_cursors WHERE session_id = ?1",
                    params![s1.id],
                    |r| r.get(0),
                )
                .unwrap();
            let s2_idem: i64 = conn
                .query_row(
                    "SELECT count(*) FROM idempotency_keys WHERE session_id = ?1",
                    params![s2.id],
                    |r| r.get(0),
                )
                .unwrap();
            let s2_cur: i64 = conn
                .query_row(
                    "SELECT count(*) FROM channel_delivery_cursors WHERE session_id = ?1",
                    params![s2.id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(s1_idem, 0);
            assert_eq!(s1_cur, 0);
            assert_eq!(s2_idem, 1);
            assert_eq!(s2_cur, 1);
        }

        // Deleting the workspace removes s2's idempotency_keys and channel_delivery_cursors too.
        store.delete_workspace(&ws.id).unwrap();
        {
            let conn = store.lock_conn();
            let rem_idem: i64 = conn
                .query_row("SELECT count(*) FROM idempotency_keys", [], |r| r.get(0))
                .unwrap();
            let rem_cur: i64 = conn
                .query_row("SELECT count(*) FROM channel_delivery_cursors", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(rem_idem, 0);
            assert_eq!(rem_cur, 0);
        }
    }
}
