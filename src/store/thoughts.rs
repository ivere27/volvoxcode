//! Structured CoT (`thoughts`) storage, search, analytics, and retention pruning.
use super::Store;
use crate::domain::*;
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{BTreeMap, HashSet};

pub(super) const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS thoughts (
    id                 TEXT PRIMARY KEY,
    conversation_id    TEXT NOT NULL,
    agent_id           TEXT NOT NULL,
    step               INTEGER NOT NULL,
    workspace          TEXT NOT NULL,
    provider           TEXT NOT NULL DEFAULT '',
    account_id         TEXT NOT NULL DEFAULT '',
    model              TEXT NOT NULL DEFAULT '',
    thinking_level     TEXT NOT NULL DEFAULT '',
    chat_only          INTEGER NOT NULL DEFAULT 0,
    temp_chat          INTEGER NOT NULL DEFAULT 0,
    status             TEXT NOT NULL,
    task_preview       TEXT NOT NULL DEFAULT '',
    context_summary    TEXT NOT NULL DEFAULT '',
    tools_called_json  TEXT NOT NULL DEFAULT '[]',
    tool_count         INTEGER NOT NULL DEFAULT 0,
    had_tool_error     INTEGER NOT NULL DEFAULT 0,
    had_retry          INTEGER NOT NULL DEFAULT 0,
    plain_chars        INTEGER NOT NULL DEFAULT 0,
    redacted_count     INTEGER NOT NULL DEFAULT 0,
    redacted_bytes     INTEGER NOT NULL DEFAULT 0,
    reasoning_tokens   INTEGER NOT NULL DEFAULT 0,
    output_tokens      INTEGER NOT NULL DEFAULT 0,
    thinking_ms        INTEGER NOT NULL DEFAULT 0,
    answer_ms          INTEGER NOT NULL DEFAULT 0,
    tools_ms           INTEGER NOT NULL DEFAULT 0,
    blocks_json        TEXT,
    search_text        TEXT,
    created_at         INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS thoughts_conv_step
    ON thoughts (conversation_id, created_at ASC, step ASC);
CREATE INDEX IF NOT EXISTS thoughts_ws_created
    ON thoughts (workspace, created_at DESC);
CREATE INDEX IF NOT EXISTS thoughts_model_created
    ON thoughts (model, thinking_level, created_at DESC);
CREATE INDEX IF NOT EXISTS thoughts_prunable
    ON thoughts (status, created_at ASC)
    WHERE status = 'available';
";

fn clip_preview(text: &str, max_chars: usize) -> String {
    let single: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (i, ch) in single.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn build_context_summary(prev_tools: &[String], cur_tools: &[String], is_final: bool) -> String {
    let fmt_list = |items: &[String]| -> String {
        if items.len() <= 2 {
            items.join(", ")
        } else {
            format!("{}, {} (+{})", items[0], items[1], items.len() - 2)
        }
    };
    match (prev_tools.is_empty(), cur_tools.is_empty()) {
        (true, true) => {
            if is_final {
                "final answer".into()
            } else {
                String::new()
            }
        }
        (true, false) => format!("→ {}", fmt_list(cur_tools)),
        (false, true) => {
            if is_final {
                format!("after {} → final answer", fmt_list(prev_tools))
            } else {
                format!("after {}", fmt_list(prev_tools))
            }
        }
        (false, false) => format!("after {} → {}", fmt_list(prev_tools), fmt_list(cur_tools)),
    }
}

fn extract_snippet(haystack: &str, needle_lower: &str) -> String {
    if haystack.is_empty() || needle_lower.is_empty() {
        return String::new();
    }
    let lower = haystack.to_ascii_lowercase();
    let Some(byte_pos) = lower.find(needle_lower) else {
        // Fallback for non-ASCII case folding
        let folded = haystack.to_lowercase();
        let needle_folded = needle_lower.to_lowercase();
        let Some(pos) = folded.find(&needle_folded) else {
            return String::new();
        };
        let chars: Vec<char> = folded.chars().collect();
        let char_pos = folded[..pos].chars().count();
        let start = char_pos.saturating_sub(36);
        let end = (char_pos + needle_folded.chars().count() + 64).min(chars.len());
        let mut s: String = chars[start..end].iter().collect();
        s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        if start > 0 {
            s.insert(0, '…');
        }
        if end < chars.len() {
            s.push('…');
        }
        return s;
    };
    let char_pos = haystack[..byte_pos.min(haystack.len())].chars().count();
    let chars: Vec<char> = haystack.chars().collect();
    let start = char_pos.saturating_sub(36);
    let end = (char_pos + needle_lower.chars().count() + 64).min(chars.len());
    let mut s: String = chars[start..end].iter().collect();
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        s.insert(0, '…');
    }
    if end < chars.len() {
        s.push('…');
    }
    s
}

pub(super) struct PruneStats {
    pub eligible_steps: u64,
    pub pruned_steps: u64,
    pub reclaimed_bytes: u64,
}

/// Prunes raw `ThoughtBlock` payloads older than `cutoff_ms` in both `thoughts` and `timeline_items`.
/// Active runs are never pruned, and quantitative metrics are always preserved.
pub(super) fn prune_thoughts_in_tx(
    tx: &Transaction<'_>,
    cutoff_ms: i64,
    dry_run: bool,
) -> Result<PruneStats> {
    let mut stmt = tx
        .prepare(
            "SELECT t.id, t.agent_id,
                    coalesce(length(t.blocks_json), 0) + coalesce(length(t.search_text), 0)
             FROM thoughts t
             WHERE t.status = 'available'
               AND t.created_at < ?1
               AND NOT EXISTS(
                   SELECT 1 FROM runs r
                   WHERE r.id = t.agent_id
                     AND r.state IN ('queued', 'running')
               )",
        )
        .map_err(ServiceError::storage)?;
    let rows: Vec<(String, String, u64)> = stmt
        .query_map([cutoff_ms], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as u64,
            ))
        })
        .map_err(ServiceError::storage)?
        .collect::<std::result::Result<_, _>>()
        .map_err(ServiceError::storage)?;
    drop(stmt);

    let eligible_steps = rows.len() as u64;
    let reclaimed_bytes: u64 = rows.iter().map(|(_, _, b)| *b).sum();
    if dry_run || rows.is_empty() {
        return Ok(PruneStats {
            eligible_steps,
            pruned_steps: 0,
            reclaimed_bytes,
        });
    }

    let mut affected_runs: HashSet<String> = HashSet::new();
    for (id, run_id, _) in &rows {
        tx.execute(
            "UPDATE thoughts
             SET status = 'pruned', blocks_json = NULL, search_text = NULL
             WHERE id = ?1",
            [id],
        )
        .map_err(ServiceError::storage)?;
        affected_runs.insert(run_id.clone());
    }

    for run_id in affected_runs {
        let mut ti_stmt = tx
            .prepare(
                "SELECT session_id, seq, payload_json FROM timeline_items
                 WHERE kind = 'thought' AND run_id = ?1",
            )
            .map_err(ServiceError::storage)?;
        let items: Vec<(String, i64, String)> = ti_stmt
            .query_map([&run_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(ServiceError::storage)?
            .collect::<std::result::Result<_, _>>()
            .map_err(ServiceError::storage)?;
        drop(ti_stmt);
        for (sid, seq, raw) in items {
            let Ok(mut item) = serde_json::from_str::<crate::rpc::pb::TimelineItem>(&raw) else {
                continue;
            };
            if let Some(crate::rpc::pb::timeline_item::Body::Thought(ref mut ti)) = item.body {
                if let Some(ref mut st) = ti.thought {
                    if !st.blocks.is_empty()
                        || st.status != crate::rpc::pb::ThoughtStatus::Pruned as i32
                    {
                        st.blocks.clear();
                        st.status = crate::rpc::pb::ThoughtStatus::Pruned as i32;
                        let serialized =
                            serde_json::to_string(&item).map_err(ServiceError::storage)?;
                        tx.execute(
                            "UPDATE timeline_items SET payload_json=?3 WHERE session_id=?1 AND seq=?2",
                            params![sid, seq, serialized],
                        )
                        .map_err(ServiceError::storage)?;
                    }
                }
            }
        }
    }

    Ok(PruneStats {
        eligible_steps,
        pruned_steps: eligible_steps,
        reclaimed_bytes,
    })
}

fn row_to_summary(
    row: &rusqlite::Row<'_>,
    query_lower: Option<&str>,
) -> rusqlite::Result<ThoughtSummaryRecord> {
    let tools_json: String = row.get(14)?;
    let tools_called: Vec<String> = serde_json::from_str(&tools_json).unwrap_or_default();
    let status_str: String = row.get(11)?;
    let reasoning_tokens: i64 = row.get(20)?;
    let output_tokens: i64 = row.get(21)?;
    let search_text: Option<String> = row.get(25)?;
    let snippet = match (query_lower, search_text.as_deref()) {
        (Some(q), Some(text)) if !q.is_empty() => extract_snippet(text, q),
        _ => String::new(),
    };
    Ok(ThoughtSummaryRecord {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        agent_id: row.get(2)?,
        step: row.get::<_, i64>(3)?.max(0) as u32,
        workspace: row.get(4)?,
        provider: row.get(5)?,
        account_id: row.get(6)?,
        model: row.get(7)?,
        thinking_level: row.get(8)?,
        chat_only: row.get::<_, i64>(9)? != 0,
        temp_chat: row.get::<_, i64>(10)? != 0,
        status: ThoughtStatus::parse(&status_str),
        task_preview: row.get(12)?,
        context_summary: row.get(13)?,
        tools_called,
        had_tool_error: row.get::<_, i64>(15)? != 0,
        had_retry: row.get::<_, i64>(16)? != 0,
        plain_chars: row.get::<_, i64>(17)?.max(0) as u64,
        redacted_count: row.get::<_, i64>(18)?.max(0) as u32,
        redacted_bytes: row.get::<_, i64>(19)?.max(0) as u64,
        reasoning_tokens: (reasoning_tokens > 0).then_some(reasoning_tokens as u64),
        output_tokens: (output_tokens > 0).then_some(output_tokens as u64),
        timing: StepTiming {
            thinking_ms: row.get::<_, i64>(22)?.max(0) as u64,
            answer_ms: row.get::<_, i64>(23)?.max(0) as u64,
            tools_ms: row.get::<_, i64>(24)?.max(0) as u64,
        },
        snippet,
        created_at: row.get(26)?,
    })
}

const SUMMARY_SELECT: &str = "
    SELECT id, conversation_id, agent_id, step, workspace, provider, account_id,
           model, thinking_level, chat_only, temp_chat, status, task_preview,
           context_summary, tools_called_json, had_tool_error, had_retry,
           plain_chars, redacted_count, redacted_bytes, reasoning_tokens,
           output_tokens, thinking_ms, answer_ms, tools_ms, search_text, created_at
    FROM thoughts
";

/// Metadata for recording thoughts from a completed VolvoxCore `Run`.
pub struct RunThoughtContext<'a> {
    pub workspace_id: &'a str,
    pub session_id: &'a str,
    pub run_id: &'a str,
    pub provider: &'a str,
    pub account_id: &'a str,
    pub model: &'a str,
    pub thinking_level: &'a str,
    pub chat_only: bool,
    pub temp_chat: bool,
    pub task: &'a str,
    pub created_at_ms: i64,
}

impl Store {
    pub fn thoughts_config(&self) -> ThoughtsConfig {
        self.get::<ThoughtsConfig>("ui", "settings", "thoughts")
            .unwrap_or_default()
            .normalized()
    }

    pub fn set_thoughts_config(&self, config: &ThoughtsConfig) -> Result<()> {
        let normalized = config.normalized();
        self.put("ui", "settings", "thoughts", &normalized)
    }

    /// Persists step-level thoughts from a completed Core `Run` into the `thoughts` table.
    /// Respects `/temp` (`temp_chat == true`) by recording stats-only (`TempStatsOnly`, no raw text).
    pub fn record_run_thoughts(
        &self,
        ctx: &RunThoughtContext<'_>,
        steps: &[crate::agent::AgentStepRecord],
    ) -> Result<()> {
        if steps.is_empty() {
            return Ok(());
        }
        let is_temp = ctx.temp_chat;
        let account_id = if ctx.account_id.trim().is_empty() {
            DEFAULT_ACCOUNT_ID
        } else {
            ctx.account_id
        };
        let task_preview = if is_temp {
            String::new()
        } else {
            clip_preview(ctx.task, 160)
        };
        let created_at = if ctx.created_at_ms > 0 {
            ctx.created_at_ms
        } else {
            now_ms()
        };

        let mut conn = self.conn.lock().map_err(ServiceError::storage)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;

        let mut prev_tools: Vec<String> = Vec::new();
        let total_steps = steps.len();
        for (idx, step) in steps.iter().enumerate() {
            let cur_tools: Vec<String> = step.tool_calls.iter().map(|tc| tc.tool.clone()).collect();
            let Some(thought) = step.thought.as_ref() else {
                prev_tools = cur_tools;
                continue;
            };
            let id = format!("{}:s{}", ctx.run_id, step.step);
            let is_final = idx + 1 == total_steps && cur_tools.is_empty();
            let context_summary = if is_temp {
                String::new()
            } else {
                build_context_summary(&prev_tools, &cur_tools, is_final)
            };
            let tools_called_json =
                serde_json::to_string(&cur_tools).unwrap_or_else(|_| "[]".into());
            let had_tool_error = step.observations.iter().any(|o| !o.ok);
            let had_retry = step
                .notes
                .iter()
                .any(|n| n.contains("malformed") || n.contains("repeat") || n.contains("retry"));
            let effective_status = if is_temp {
                ThoughtStatus::TempStatsOnly
            } else {
                thought.status
            };
            let (blocks_json, search_text) = if effective_status == ThoughtStatus::Available
                && !thought.blocks.is_empty()
            {
                let bj = serde_json::to_string(&thought.blocks).map_err(ServiceError::storage)?;
                let plain = thought.plain_text_joined();
                (Some(bj), (!plain.is_empty()).then_some(plain))
            } else {
                (None, None)
            };
            let reasoning_tokens = thought
                .tokens
                .or_else(|| step.usage.as_ref().and_then(|u| u.reasoning_tokens))
                .unwrap_or(0) as i64;
            let output_tokens = step.usage.as_ref().map_or(0, |u| u.output_tokens) as i64;

            tx.execute(
                "INSERT INTO thoughts (
                    id, conversation_id, agent_id, step, workspace, provider, account_id,
                    model, thinking_level, chat_only, temp_chat, status, task_preview,
                    context_summary, tools_called_json, tool_count, had_tool_error, had_retry,
                    plain_chars, redacted_count, redacted_bytes, reasoning_tokens, output_tokens,
                    thinking_ms, answer_ms, tools_ms, blocks_json, search_text, created_at
                ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                    ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18,
                    ?19, ?20, ?21, ?22, ?23,
                    ?24, ?25, ?26, ?27, ?28, ?29
                )
                ON CONFLICT(id) DO UPDATE SET
                    status=excluded.status,
                    blocks_json=excluded.blocks_json,
                    search_text=excluded.search_text,
                    plain_chars=excluded.plain_chars,
                    redacted_count=excluded.redacted_count,
                    redacted_bytes=excluded.redacted_bytes,
                    reasoning_tokens=excluded.reasoning_tokens,
                    output_tokens=excluded.output_tokens,
                    thinking_ms=excluded.thinking_ms,
                    answer_ms=excluded.answer_ms,
                    tools_ms=excluded.tools_ms",
                params![
                    id,
                    ctx.session_id,
                    ctx.run_id,
                    step.step as i64,
                    ctx.workspace_id,
                    ctx.provider,
                    account_id,
                    ctx.model,
                    ctx.thinking_level,
                    i64::from(ctx.chat_only),
                    i64::from(is_temp),
                    effective_status.as_str(),
                    task_preview,
                    context_summary,
                    tools_called_json,
                    cur_tools.len() as i64,
                    i64::from(had_tool_error),
                    i64::from(had_retry),
                    thought.plain_chars as i64,
                    i64::from(thought.redacted_count),
                    thought.redacted_bytes as i64,
                    reasoning_tokens,
                    output_tokens,
                    step.timing.thinking_ms as i64,
                    step.timing.answer_ms as i64,
                    step.timing.tools_ms as i64,
                    blocks_json,
                    search_text,
                    created_at,
                ],
            )
            .map_err(ServiceError::storage)?;
            prev_tools = cur_tools;
        }
        tx.commit().map_err(ServiceError::storage)?;
        Ok(())
    }

    pub fn record_agent_thoughts(&self, record: &AgentRecord, provider: &str) -> Result<()> {
        let Some(result) = record.result.as_ref() else {
            return Ok(());
        };
        let ws = record.request.workspace.to_string_lossy().into_owned();
        self.record_run_thoughts(
            &RunThoughtContext {
                workspace_id: &ws,
                session_id: &record.conversation_id,
                run_id: &record.id,
                provider,
                account_id: &record.request.account_id,
                model: record.request.model.as_deref().unwrap_or(""),
                thinking_level: record.request.thinking.as_deref().unwrap_or(""),
                chat_only: record.request.chat_only,
                temp_chat: record.request.is_temporary(),
                task: &record.request.task,
                created_at_ms: record.updated_at,
            },
            &result.steps,
        )
    }

    pub fn list_thoughts(
        &self,
        filter: &ListThoughtsFilter,
    ) -> Result<(Vec<ThoughtSummaryRecord>, u64)> {
        self.list_thoughts_scoped(filter, None)
    }

    pub fn list_thoughts_scoped(
        &self,
        filter: &ListThoughtsFilter,
        allowed_workspaces: Option<&HashSet<String>>,
    ) -> Result<(Vec<ThoughtSummaryRecord>, u64)> {
        let conn = self.conn.lock().map_err(ServiceError::storage)?;
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();

        if let Some(allowed) = allowed_workspaces {
            if allowed.is_empty() {
                return Ok((Vec::new(), 0));
            }
            let mut placeholders = Vec::with_capacity(allowed.len());
            for ws in allowed {
                placeholders.push(format!("?{}", values.len() + 1));
                values.push(ws.clone().into());
            }
            clauses.push(format!("workspace IN ({})", placeholders.join(",")));
        }
        if let Some(conv) = filter.conversation_id.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(format!("conversation_id = ?{}", values.len() + 1));
            values.push(conv.to_owned().into());
        }
        if let Some(ws) = filter.workspace.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(format!("workspace = ?{}", values.len() + 1));
            values.push(ws.to_owned().into());
        }
        if let Some(model) = filter.model.as_deref().filter(|s| !s.is_empty()) {
            clauses.push(format!("model = ?{}", values.len() + 1));
            values.push(model.to_owned().into());
        }
        if let Some(days) = filter.days.filter(|&d| d > 0) {
            let cutoff = now_ms() - i64::from(days) * 86_400_000;
            clauses.push(format!("created_at >= ?{}", values.len() + 1));
            values.push(cutoff.into());
        }
        let query_lower = filter
            .query
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_lowercase());
        if let Some(ref q) = query_lower {
            let escaped = q
                .replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_");
            let pattern = format!("%{escaped}%");
            clauses.push(format!(
                "(lower(coalesce(search_text, '')) LIKE ?{0} ESCAPE '\\' OR lower(task_preview) LIKE ?{0} ESCAPE '\\')",
                values.len() + 1
            ));
            values.push(pattern.into());
        }
        if filter.only_outliers {
            clauses.push("(had_tool_error = 1 OR had_retry = 1 OR reasoning_tokens >= 2000 OR thinking_ms >= 10000)".into());
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let count_sql = format!("SELECT count(*) FROM thoughts{where_sql}");
        let total: u64 = conn
            .query_row(&count_sql, rusqlite::params_from_iter(values.iter()), |r| {
                r.get::<_, i64>(0)
            })
            .map_err(ServiceError::storage)?
            .max(0) as u64;

        let order_sql = if filter.conversation_id.is_some() {
            " ORDER BY created_at ASC, step ASC"
        } else {
            " ORDER BY created_at DESC, step DESC"
        };
        let limit = if filter.limit == 0 {
            100
        } else {
            filter.limit.min(500)
        };
        let offset = filter.offset;
        let sql = format!(
            "{SUMMARY_SELECT}{where_sql}{order_sql} LIMIT ?{} OFFSET ?{}",
            values.len() + 1,
            values.len() + 2
        );
        let mut page_values = values;
        page_values.push(i64::from(limit).into());
        page_values.push(i64::from(offset).into());

        let mut stmt = conn.prepare(&sql).map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(page_values.iter()), |r| {
                row_to_summary(r, query_lower.as_deref())
            })
            .map_err(ServiceError::storage)?;
        let items: Vec<ThoughtSummaryRecord> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(ServiceError::storage)?;
        Ok((items, total))
    }

    pub fn get_thought(&self, id: &str) -> Result<ThoughtDetailRecord> {
        let conn = self.conn.lock().map_err(ServiceError::storage)?;
        let sql = "SELECT id, conversation_id, agent_id, step, workspace, provider, account_id,
                    model, thinking_level, chat_only, temp_chat, status, task_preview,
                    context_summary, tools_called_json, had_tool_error, had_retry,
                    plain_chars, redacted_count, redacted_bytes, reasoning_tokens,
                    output_tokens, thinking_ms, answer_ms, tools_ms, search_text, created_at,
                    blocks_json
             FROM thoughts WHERE id = ?1";
        let row = conn
            .query_row(sql, [id], |r| {
                let summary = row_to_summary(r, None)?;
                let blocks_json: Option<String> = r.get(27)?;
                Ok((summary, blocks_json))
            })
            .optional()
            .map_err(ServiceError::storage)?;
        let Some((summary, blocks_json)) = row else {
            return Err(ServiceError::new(
                ErrorCode::NotFound,
                "thoughts",
                format!("thought '{id}' not found"),
            ));
        };
        let blocks: Vec<ThoughtBlock> = if summary.status == ThoughtStatus::Available {
            blocks_json
                .as_deref()
                .and_then(|raw| serde_json::from_str(raw).ok())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(ThoughtDetailRecord { summary, blocks })
    }

    pub fn thought_stats(
        &self,
        workspace: Option<&str>,
        days: Option<u32>,
    ) -> Result<ThoughtStatsRecord> {
        self.thought_stats_scoped(workspace, days, None)
    }

    pub fn thought_stats_scoped(
        &self,
        workspace: Option<&str>,
        days: Option<u32>,
        allowed_workspaces: Option<&HashSet<String>>,
    ) -> Result<ThoughtStatsRecord> {
        let retention_days = self.thoughts_config().retention_days;
        let conn = self.conn.lock().map_err(ServiceError::storage)?;
        let mut clauses: Vec<String> = Vec::new();
        let mut values: Vec<rusqlite::types::Value> = Vec::new();
        if let Some(allowed) = allowed_workspaces {
            if allowed.is_empty() {
                return Ok(ThoughtStatsRecord {
                    retention_days,
                    ..Default::default()
                });
            }
            let mut placeholders = Vec::with_capacity(allowed.len());
            for ws in allowed {
                placeholders.push(format!("?{}", values.len() + 1));
                values.push(ws.clone().into());
            }
            clauses.push(format!("workspace IN ({})", placeholders.join(",")));
        }
        if let Some(ws) = workspace.filter(|s| !s.is_empty()) {
            clauses.push(format!("workspace = ?{}", values.len() + 1));
            values.push(ws.to_owned().into());
        }
        if let Some(d) = days.filter(|&d| d > 0) {
            let cutoff = now_ms() - i64::from(d) * 86_400_000;
            clauses.push(format!("created_at >= ?{}", values.len() + 1));
            values.push(cutoff.into());
        }
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };
        let sql = format!("{SUMMARY_SELECT}{where_sql}");
        let mut stmt = conn.prepare(&sql).map_err(ServiceError::storage)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(values.iter()), |r| {
                row_to_summary(r, None)
            })
            .map_err(ServiceError::storage)?;
        let mut all: Vec<ThoughtSummaryRecord> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(ServiceError::storage)?;

        let mut stats = ThoughtStatsRecord {
            retention_days,
            ..Default::default()
        };
        let mut turn_ids: HashSet<String> = HashSet::new();
        let mut temp_turn_ids: HashSet<String> = HashSet::new();
        let mut by_model: BTreeMap<(String, String), ModelThoughtStatsRecord> = BTreeMap::new();

        for item in &all {
            turn_ids.insert(item.agent_id.clone());
            if item.temp_chat {
                temp_turn_ids.insert(item.agent_id.clone());
            }
            stats.steps += 1;
            let rt = item.reasoning_tokens.unwrap_or(0);
            let ot = item.output_tokens.unwrap_or(0);
            stats.reasoning_tokens = stats.reasoning_tokens.saturating_add(rt);
            stats.output_tokens = stats.output_tokens.saturating_add(ot);
            stats.thinking_ms = stats.thinking_ms.saturating_add(item.timing.thinking_ms);
            stats.answer_ms = stats.answer_ms.saturating_add(item.timing.answer_ms);
            stats.tools_ms = stats.tools_ms.saturating_add(item.timing.tools_ms);
            if item.redacted_count > 0 {
                stats.redacted_steps += 1;
                stats.redacted_blocks += u64::from(item.redacted_count);
                stats.redacted_bytes = stats.redacted_bytes.saturating_add(item.redacted_bytes);
            }
            let friction = item.had_tool_error || item.had_retry;
            if friction {
                stats.friction_steps += 1;
                stats.friction_reasoning_tokens =
                    stats.friction_reasoning_tokens.saturating_add(rt);
            }
            let model_key = if item.model.is_empty() {
                "(unknown)".to_owned()
            } else {
                item.model.clone()
            };
            let level_key = if item.thinking_level.is_empty() {
                "auto".to_owned()
            } else {
                item.thinking_level.clone()
            };
            let entry = by_model
                .entry((model_key.clone(), level_key.clone()))
                .or_insert_with(|| ModelThoughtStatsRecord {
                    model: model_key,
                    thinking_level: level_key,
                    ..Default::default()
                });
            entry.steps += 1;
            entry.reasoning_tokens = entry.reasoning_tokens.saturating_add(rt);
            entry.output_tokens = entry.output_tokens.saturating_add(ot);
            entry.thinking_ms = entry.thinking_ms.saturating_add(item.timing.thinking_ms);
            entry.answer_ms = entry.answer_ms.saturating_add(item.timing.answer_ms);
            entry.tools_ms = entry.tools_ms.saturating_add(item.timing.tools_ms);
            if item.redacted_count > 0 {
                entry.redacted_steps += 1;
            }
            if friction {
                entry.friction_steps += 1;
            }
        }
        stats.turns = turn_ids.len() as u64;
        stats.temp_turns = temp_turn_ids.len() as u64;
        let mut model_list: Vec<ModelThoughtStatsRecord> = by_model.into_values().collect();
        model_list.sort_by(|a, b| {
            b.reasoning_tokens
                .cmp(&a.reasoning_tokens)
                .then_with(|| b.steps.cmp(&a.steps))
        });
        stats.by_model = model_list;

        all.sort_by(|a, b| {
            let a_score = a
                .reasoning_tokens
                .unwrap_or(a.plain_chars / 4)
                .saturating_add(if a.had_tool_error || a.had_retry {
                    500
                } else {
                    0
                });
            let b_score = b
                .reasoning_tokens
                .unwrap_or(b.plain_chars / 4)
                .saturating_add(if b.had_tool_error || b.had_retry {
                    500
                } else {
                    0
                });
            b_score
                .cmp(&a_score)
                .then_with(|| b.timing.thinking_ms.cmp(&a.timing.thinking_ms))
        });
        all.truncate(10);
        stats.top_outliers = all;
        Ok(stats)
    }

    pub fn prune_thoughts(
        &self,
        days: Option<u32>,
        dry_run: bool,
    ) -> Result<PruneThoughtsResultRecord> {
        self.prune_thoughts_at(days, dry_run, now_ms())
    }

    pub(crate) fn prune_thoughts_at(
        &self,
        days: Option<u32>,
        dry_run: bool,
        now: i64,
    ) -> Result<PruneThoughtsResultRecord> {
        let configured = self.thoughts_config().retention_days;
        let effective_days = match days {
            Some(d) if d > 0 => d.min(MAX_THOUGHTS_RETENTION_DAYS),
            Some(_) => 0,
            None => configured,
        };
        if effective_days == 0 {
            return Ok(PruneThoughtsResultRecord {
                effective_days: 0,
                eligible_steps: 0,
                pruned_steps: 0,
                reclaimed_bytes: 0,
                dry_run,
            });
        }
        let cutoff = now - i64::from(effective_days) * 86_400_000;
        let mut conn = self.conn.lock().map_err(ServiceError::storage)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        let stats = prune_thoughts_in_tx(&tx, cutoff, dry_run)?;
        if !dry_run {
            tx.commit().map_err(ServiceError::storage)?;
        }
        Ok(PruneThoughtsResultRecord {
            effective_days,
            eligible_steps: stats.eligible_steps,
            pruned_steps: stats.pruned_steps,
            reclaimed_bytes: stats.reclaimed_bytes,
            dry_run,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{AgentRunResult, AgentStatus, AgentStepRecord};
    use crate::domain::AgentRequest;

    fn make_agent(
        id: &str,
        conv: &str,
        workspace: &str,
        temp: bool,
        created_at: i64,
        steps: Vec<AgentStepRecord>,
    ) -> AgentRecord {
        AgentRecord {
            id: id.into(),
            conversation_id: conv.into(),
            state: "completed".into(),
            request: AgentRequest {
                environment: None,
                task: "Investigate token accounting".into(),
                workspace: workspace.into(),
                account_id: "default".into(),
                model: Some("claude-sonnet-4-6".into()),
                thinking: Some("high".into()),
                session_mode: if temp {
                    SessionMode::Temporary
                } else {
                    SessionMode::Chat
                },
                no_shell: false,
                max_steps: 4,
                knowledge: None,
                mcp_config: None,
                artifacts: vec![],
                conversation_id: Some(conv.into()),
                chat_only: false,
                policy_override: None,
                session_retention: SessionRetention::Unspecified,
            },
            result: Some(AgentRunResult {
                status: AgentStatus::Completed,
                final_response: "Done".into(),
                files_changed: vec![],
                elapsed_ms: 1500,
                inspector_pruned: false,
                steps,
                ..Default::default()
            }),
            error: None,
            created_at,
            updated_at: created_at,
        }
    }

    #[test]
    fn record_search_stats_redacted_exclusion_and_temp_stats_only() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();

        // 1. Normal turn with Plain + Redacted blocks and 3-way timing
        let step1 = AgentStepRecord {
            step: 1,
            model_response: "ok".into(),
            tool_calls: vec![],
            observations: vec![],
            notes: vec![],
            thought: StepThought::from_blocks_and_tokens(
                vec![
                    ThoughtBlock::Plain {
                        text: "Check SQLite WAL lock contention".into(),
                        signature: Some("sig_abc".into()),
                    },
                    ThoughtBlock::Redacted {
                        data: "SECRET_BASE64_OPAQUE_MARKER_999".into(),
                    },
                ],
                Some(420),
            ),
            timing: StepTiming {
                thinking_ms: 1200,
                answer_ms: 300,
                tools_ms: 50,
            },
            usage: Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 120,
                cached_tokens: None,
                reasoning_tokens: Some(420),
            }),
            finish_reason: None,
        };
        let rec1 = make_agent("ag-1", "conv-1", "/ws/a", false, now, vec![step1]);
        store.record_agent_thoughts(&rec1, "anthropic").unwrap();

        // 2. /temp turn on ApiProvider -> stats only, zero raw CoT or task preview
        let step2 = AgentStepRecord {
            step: 1,
            model_response: "temp ok".into(),
            tool_calls: vec![],
            observations: vec![],
            notes: vec![],
            thought: StepThought::from_blocks_and_tokens(
                vec![ThoughtBlock::Plain {
                    text: "PRIVATE_TEMP_THOUGHT_NEVER_PERSIST".into(),
                    signature: None,
                }],
                Some(300),
            )
            .map(StepThought::into_temp_stats_only),
            timing: StepTiming {
                thinking_ms: 800,
                answer_ms: 200,
                tools_ms: 0,
            },
            usage: Some(TokenUsage {
                input_tokens: 50,
                output_tokens: 80,
                cached_tokens: None,
                reasoning_tokens: Some(300),
            }),
            finish_reason: None,
        };
        let rec2 = make_agent("ag-2", "conv-2", "/ws/a", true, now + 10, vec![step2]);
        store.record_agent_thoughts(&rec2, "anthropic").unwrap();

        // Plaintext search matches Plain block
        let (hits, total) = store
            .list_thoughts(&ListThoughtsFilter {
                query: Some("contention".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(total, 1);
        assert_eq!(hits[0].conversation_id, "conv-1");
        assert_eq!(hits[0].redacted_count, 1);
        assert_eq!(hits[0].status, ThoughtStatus::Available);

        // Plaintext search MUST NOT match opaque base64 Redacted payload or /temp raw CoT
        let (red_hits, _) = store
            .list_thoughts(&ListThoughtsFilter {
                query: Some("SECRET_BASE64_OPAQUE_MARKER_999".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(red_hits.is_empty());

        let (temp_hits, _) = store
            .list_thoughts(&ListThoughtsFilter {
                query: Some("PRIVATE_TEMP_THOUGHT".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(temp_hits.is_empty());

        // /temp record has TempStatsOnly status, empty blocks, empty task_preview
        let (conv2_list, _) = store
            .list_thoughts(&ListThoughtsFilter {
                conversation_id: Some("conv-2".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(conv2_list.len(), 1);
        assert_eq!(conv2_list[0].status, ThoughtStatus::TempStatsOnly);
        assert!(conv2_list[0].temp_chat);
        assert!(conv2_list[0].task_preview.is_empty());
        let conv2_detail = store.get_thought(&conv2_list[0].id).unwrap();
        assert!(conv2_detail.blocks.is_empty());

        // Quantitative stats include BOTH normal and /temp turns
        let stats = store.thought_stats(Some("/ws/a"), Some(30)).unwrap();
        assert_eq!(stats.steps, 2);
        assert_eq!(stats.turns, 2);
        assert_eq!(stats.temp_turns, 1);
        assert_eq!(stats.reasoning_tokens, 720);
        assert_eq!(stats.output_tokens, 200);
        assert_eq!(stats.thinking_ms, 2000);
        assert_eq!(stats.answer_ms, 500);
        assert_eq!(stats.tools_ms, 50);
    }

    #[test]
    fn retention_prune_respects_config_unlimited_and_conversation_cascade() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let ten_days_ago = now - 10 * 86_400_000;

        let step = AgentStepRecord {
            step: 1,
            model_response: "ok".into(),
            tool_calls: vec![],
            observations: vec![],
            notes: vec![],
            thought: StepThought::from_blocks_and_tokens(
                vec![ThoughtBlock::Plain {
                    text: "Old thought text to prune".into(),
                    signature: None,
                }],
                Some(500),
            ),
            timing: StepTiming {
                thinking_ms: 900,
                answer_ms: 100,
                tools_ms: 0,
            },
            usage: None,
            finish_reason: None,
        };
        let old_rec = make_agent(
            "ag-old",
            "conv-old",
            "/ws/b",
            false,
            ten_days_ago,
            vec![step],
        );
        store.put("local", "agent", &old_rec.id, &old_rec).unwrap();
        store.record_agent_thoughts(&old_rec, "anthropic").unwrap();

        // 1. Extending retention to 30d protects the 10-day-old thought from default prune
        store
            .set_thoughts_config(&ThoughtsConfig {
                retention_days: 30,
                ..ThoughtsConfig::default()
            })
            .unwrap();
        let res30 = store.prune_thoughts_at(None, false, now).unwrap();
        assert_eq!(res30.pruned_steps, 0);

        // 2. Setting retention to 0 (unlimited) disables automatic prune
        store
            .set_thoughts_config(&ThoughtsConfig {
                retention_days: 0,
                ..ThoughtsConfig::default()
            })
            .unwrap();
        let res_unlim = store.prune_thoughts_at(None, false, now).unwrap();
        assert_eq!(res_unlim.effective_days, 0);
        assert_eq!(res_unlim.pruned_steps, 0);

        // 3. Explicit prune with dry_run previews without mutating; real prune nulls raw CoT & preserves stats
        let dry = store.prune_thoughts_at(Some(7), true, now).unwrap();
        assert_eq!(dry.eligible_steps, 1);
        assert_eq!(dry.pruned_steps, 0);
        assert!(dry.reclaimed_bytes > 0);

        let real = store.prune_thoughts_at(Some(7), false, now).unwrap();
        assert_eq!(real.pruned_steps, 1);
        let (items, _) = store
            .list_thoughts(&ListThoughtsFilter {
                conversation_id: Some("conv-old".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, ThoughtStatus::Pruned);
        assert_eq!(items[0].reasoning_tokens, Some(500));
        let detail = store.get_thought(&items[0].id).unwrap();
        assert!(detail.blocks.is_empty());

        // 4. Deleting session cascades thoughts deletion
        {
            let conn = store.lock_conn();
            conn.execute(
                "INSERT INTO sessions (id, workspace_id, title, status, isolation, profile_id, last_seq, created_at_ms, updated_at_ms)
                 VALUES ('conv-old', 'ws_personal', 'Old', 'idle', 'shared_dir', 'coding', 0, ?1, ?1)",
                params![ten_days_ago],
            )
            .unwrap();
        }
        store.delete_session("conv-old").unwrap();
        let (after_del, _) = store
            .list_thoughts(&ListThoughtsFilter {
                conversation_id: Some("conv-old".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert!(after_del.is_empty());
    }
}
