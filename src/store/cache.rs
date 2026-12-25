//! Cache retention never removes conversation records or browser profiles.
use super::Store;
use crate::domain::*;
use fs2::FileExt;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_DAYS: u32 = 7;
pub const INTERVAL: Duration = Duration::from_secs(6 * 3600);
pub const BLOB_LIMIT: u64 = 1024 * 1024 * 1024;
const TEMP_AGE_MS: i64 = 24 * 3600 * 1000;
pub const USAGE: &str = "cache [stats|prune [DAYS] [--dry-run]] (DAYS: 1..3650, default: 7)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Options {
    pub days: u32,
    pub prune: bool,
    pub dry_run: bool,
}
impl Default for Options {
    fn default() -> Self {
        Self {
            days: DEFAULT_DAYS,
            prune: false,
            dry_run: false,
        }
    }
}
impl Options {
    pub fn parse(args: &[&str]) -> Result<Self> {
        let mut options = Self::default();
        match args {
            [] | ["stats"] => return Ok(options),
            ["prune", ..] => options.prune = true,
            _ => return Err(ServiceError::invalid(USAGE)),
        }
        let mut days = false;
        for arg in &args[1..] {
            if *arg == "--dry-run" && !options.dry_run {
                options.dry_run = true;
            } else if !days && arg.bytes().all(|ch| ch.is_ascii_digit()) {
                options.days = arg.parse().map_err(|_| ServiceError::invalid(USAGE))?;
                days = true;
            } else {
                return Err(ServiceError::invalid(USAGE));
            }
        }
        options.validate()?;
        Ok(options)
    }
    pub fn validate(self) -> Result<()> {
        if !(1..=3650).contains(&self.days) || self.dry_run && !self.prune {
            return Err(ServiceError::invalid(USAGE));
        }
        Ok(())
    }
}

struct Removal {
    path: PathBuf,
    bytes: u64,
    directory: bool,
    // Hold an abandoned temporary directory's lease until deletion starts.
    lease: Option<fs::File>,
}

pub(super) fn owned_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix)
        .is_some_and(|id| id.len() == 32 && id.bytes().all(|ch| ch.is_ascii_hexdigit()))
}

fn old(metadata: &fs::Metadata, cutoff: i64) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .is_some_and(|age| age.as_millis() < cutoff.max(0) as u128)
}

fn is_transient_windows_io_error(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        // Concurrent directory cleanup on Windows briefly leaves deleted entries in
        // DELETE_PENDING (`ERROR_ACCESS_DENIED` = 5) or contended (`ERROR_SHARING_VIOLATION` = 32,
        // `ERROR_DIR_NOT_EMPTY` = 145) before the OS finishes closing handles.
        error.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(error.raw_os_error(), Some(5 | 32 | 145))
    }
    #[cfg(not(windows))]
    {
        let _ = error;
        false
    }
}

pub(super) fn retry_transient<T>(mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    #[cfg(windows)]
    const MAX_ATTEMPTS: usize = 50;
    #[cfg(not(windows))]
    const MAX_ATTEMPTS: usize = 1;

    let mut attempt = 0;
    loop {
        match op() {
            Err(error) if is_transient_windows_io_error(&error) && attempt + 1 < MAX_ATTEMPTS => {
                attempt += 1;
                if attempt <= 3 {
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_millis(if attempt <= 8 { 1 } else { 5 }));
                }
            }
            result => return result,
        }
    }
}

pub(super) enum TempLease {
    Acquired(fs::File),
    LockedOrInvalid,
    Gone,
    Missing,
}

pub(super) fn try_open_temp_lease(lock_path: &Path) -> Result<TempLease> {
    match metadata(lock_path)? {
        Some(meta) if meta.is_file() && !meta.file_type().is_symlink() => {
            let file = match retry_transient(|| {
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(lock_path)
            }) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(TempLease::Gone);
                }
                Err(error) => return Err(ServiceError::storage(error)),
            };
            if file.try_lock_exclusive().is_err() {
                return Ok(TempLease::LockedOrInvalid);
            }
            Ok(TempLease::Acquired(file))
        }
        Some(_) => Ok(TempLease::LockedOrInvalid),
        None => Ok(TempLease::Missing),
    }
}

fn entries_raw(path: &Path) -> std::io::Result<Option<Vec<fs::DirEntry>>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {
            let dir = match fs::read_dir(path) {
                Ok(dir) => dir,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(Some(Vec::new()));
                }
                Err(error) => return Err(error),
            };
            let mut items = Vec::new();
            for entry in dir {
                match entry {
                    Ok(entry) => items.push(entry),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Ok(Some(items))
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Some(Vec::new())),
        Err(error) => Err(error),
    }
}

pub(super) fn entries(path: &Path) -> Result<Vec<fs::DirEntry>> {
    match retry_transient(|| entries_raw(path)).map_err(ServiceError::storage)? {
        Some(items) => Ok(items),
        None => Err(ServiceError::invalid(
            "cache directory must not be a symlink or a file",
        )),
    }
}

pub(super) fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match retry_transient(|| fs::symlink_metadata(path)) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ServiceError::storage(error)),
    }
}

// Refuse to traverse links, including links inside an abandoned directory.
pub(super) fn directory_size(path: &Path, newest: &mut SystemTime) -> Result<Option<u64>> {
    let mut bytes = 0;
    for entry in entries(path)? {
        let Some(meta) = metadata(&entry.path())? else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return Ok(None);
        }
        *newest = (*newest).max(meta.modified().map_err(ServiceError::storage)?);
        if meta.is_dir() {
            let Some(size) = directory_size(&entry.path(), newest)? else {
                return Ok(None);
            };
            bytes += size;
        } else if meta.is_file() {
            bytes += meta.len();
        } else {
            return Ok(None);
        }
    }
    Ok(Some(bytes))
}

fn clip_summary_str(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn compact_tool_args(args: &serde_json::Value) -> serde_json::Value {
    const SUMMARY_KEYS: &[&str] = &[
        "path",
        "command",
        "url",
        "pattern",
        "name",
        "label",
        "action",
        "id",
        "mode",
        "scope",
        "replace_all",
        "query",
        "cwd",
        "glob",
        "symbol",
        "start_line",
        "end_line",
    ];
    let Some(map) = args.as_object() else {
        return serde_json::Value::Object(serde_json::Map::new());
    };
    let mut out = serde_json::Map::new();
    for &key in SUMMARY_KEYS {
        let Some(val) = map.get(key) else {
            continue;
        };
        let compacted = match val {
            serde_json::Value::String(s) => serde_json::Value::String(clip_summary_str(s, 256)),
            serde_json::Value::Array(arr) if key == "scope" => serde_json::Value::Array(
                arr.iter()
                    .take(16)
                    .filter_map(serde_json::Value::as_str)
                    .map(|s| serde_json::Value::String(clip_summary_str(s, 128)))
                    .collect(),
            ),
            serde_json::Value::Bool(_) | serde_json::Value::Number(_) | serde_json::Value::Null => {
                val.clone()
            }
            _ => continue,
        };
        out.insert(key.to_owned(), compacted);
    }
    if let Some(serde_json::Value::String(task)) = map.get("task") {
        if task.len() <= 256 {
            out.insert("task".to_owned(), serde_json::Value::String(task.clone()));
        }
    }
    serde_json::Value::Object(out)
}

fn compact_timeline_tool_item(item: &mut crate::rpc::pb::TimelineItem) -> bool {
    let Some(crate::rpc::pb::timeline_item::Body::ToolExecution(ref mut tool)) = item.body else {
        return false;
    };
    let mut changed = false;
    if !tool.output.is_empty() {
        tool.output.clear();
        changed = true;
    }
    if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&tool.args_json) {
        let compacted = compact_tool_args(&parsed);
        let serialized = compacted.to_string();
        if serialized.len() < tool.args_json.len() {
            tool.args_json = serialized;
            changed = true;
        }
    }
    if let Some(sub) = tool.subagent.as_mut() {
        for child in &mut sub.children {
            let mut child_changed = false;
            if !child.output.is_empty() {
                child.output.clear();
                child_changed = true;
            }
            if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&child.args_json) {
                let compacted = compact_tool_args(&parsed);
                let serialized = compacted.to_string();
                if serialized.len() < child.args_json.len() {
                    child.args_json = serialized;
                    child_changed = true;
                }
            }
            if child_changed {
                child.pruned = true;
                changed = true;
            }
        }
        for thought_item in &mut sub.thoughts {
            if let Some(thought) = thought_item.thought.as_mut() {
                if !thought.blocks.is_empty() {
                    thought.blocks.clear();
                    thought.status = crate::rpc::pb::ThoughtStatus::Pruned as i32;
                    changed = true;
                }
            }
        }
    }
    if changed && !tool.pruned {
        tool.pruned = true;
    }
    changed
}

fn compact_provider_run(run: &mut Run) -> bool {
    let mut changed = false;
    if !run.request.messages.is_empty() {
        run.request.messages.clear();
        changed = true;
    }
    if !run.request.tools.is_empty() {
        run.request.tools.clear();
        changed = true;
    }
    if !run.request.artifacts.is_empty() {
        run.request.artifacts.clear();
        changed = true;
    }
    if !run.request.ephemeral_artifacts.is_empty() {
        run.request.ephemeral_artifacts.clear();
        changed = true;
    }
    if let Some(res) = run.result.as_mut() {
        if !res.text.is_empty() {
            res.text.clear();
            changed = true;
        }
        if !res.thoughts.is_empty() {
            res.thoughts.clear();
            changed = true;
        }
        if !res.tool_calls.is_empty() {
            res.tool_calls.clear();
            changed = true;
        }
        if !res.artifacts.is_empty() {
            res.artifacts.clear();
            changed = true;
        }
    }
    changed
}

impl Store {
    pub fn cache_report(&self, options: Options) -> Result<CacheStats> {
        Ok(self.cache_at(options, now_ms(), None)?.unwrap())
    }

    pub(crate) fn auto_clean_cache(&self) -> Result<()> {
        self.cache_at(
            Options {
                prune: true,
                ..Default::default()
            },
            now_ms(),
            Some(INTERVAL),
        )?;
        Ok(())
    }

    pub(super) fn clean_cache_under_pressure(&self) -> Result<()> {
        self.cache_at(
            Options {
                prune: true,
                ..Default::default()
            },
            now_ms(),
            Some(Duration::from_secs(60)),
        )?;
        Ok(())
    }

    fn cache_at(
        &self,
        options: Options,
        now: i64,
        minimum_interval: Option<Duration>,
    ) -> Result<Option<CacheStats>> {
        options.validate()?;
        let _lease = self.blob_lease()?;
        let mut conn = self.conn.lock().map_err(ServiceError::storage)?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(ServiceError::storage)?;
        let last: i64 = tx.query_row(
            "SELECT json_extract(payload,'$.last_cleanup') FROM objects WHERE scope='local' AND kind='maintenance' AND id='cache'",
            [], |row| row.get(0),
        ).optional().map_err(ServiceError::storage)?.unwrap_or(0);
        if last > 0
            && minimum_interval
                .is_some_and(|interval| now.saturating_sub(last) < interval.as_millis() as i64)
        {
            return Ok(None);
        }
        let busy: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='run' AND json_extract(payload,'$.state') IN ('queued','preparing','submitted','running'))
             OR EXISTS(SELECT 1 FROM runs WHERE state IN ('queued','running'))",
            [], |row| row.get(0),
        ).map_err(ServiceError::storage)?;
        let cutoff = now - i64::from(options.days) * 86_400_000;
        let compact_cutoff = now - TEMP_AGE_MS;
        let mut referenced_provider_sessions: HashSet<String> = HashSet::new();
        {
            let mut query = tx
                .prepare(
                    "SELECT provider_session_id FROM sessions
                     WHERE provider_session_id IS NOT NULL AND provider_session_id != ''",
                )
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(ServiceError::storage)?;
            for row in rows {
                referenced_provider_sessions.insert(row.map_err(ServiceError::storage)?);
            }
        }
        let mut active_cleanup_payloads: Vec<String> = Vec::new();
        {
            let mut query = tx
                .prepare(
                    "SELECT payload FROM objects
                     WHERE scope='local' AND kind='chat_cleanup'
                       AND json_extract(payload,'$.state') IN ('pending','running')",
                )
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(ServiceError::storage)?;
            for row in rows {
                active_cleanup_payloads.push(row.map_err(ServiceError::storage)?);
            }
        }
        let mut pruned_run_ids: HashSet<String> = HashSet::new();
        let mut compacted_runs: HashMap<String, String> = HashMap::new();
        {
            let mut query = tx
                .prepare(
                    "SELECT id, payload, coalesce(json_extract(payload,'$.updated_at'), 0)
                     FROM objects
                     WHERE scope='local' AND kind='run'
                       AND json_extract(payload,'$.state') IN ('completed','failed','cancelled','interrupted','outcome_unknown')
                       AND coalesce(json_extract(payload,'$.updated_at'), 0) > 0",
                )
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(ServiceError::storage)?;
            for row in rows {
                let (id, payload, updated_at) = row.map_err(ServiceError::storage)?;
                if active_cleanup_payloads.iter().any(|p| p.contains(&id)) {
                    continue;
                }
                if updated_at < cutoff {
                    pruned_run_ids.insert(id);
                } else if updated_at < compact_cutoff {
                    if let Ok(mut run) = serde_json::from_str::<Run>(&payload) {
                        if compact_provider_run(&mut run) {
                            let serialized =
                                serde_json::to_string(&run).map_err(ServiceError::storage)?;
                            compacted_runs.insert(id, serialized);
                        }
                    }
                }
            }
        }
        let mut pruned_session_ids: HashSet<String> = HashSet::new();
        let mut compacted_sessions: HashMap<String, String> = HashMap::new();
        {
            let mut query = tx
                .prepare(
                    "SELECT id, payload, coalesce(json_extract(payload,'$.last_used'), 0)
                     FROM objects
                     WHERE scope='local' AND kind='session'",
                )
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                })
                .map_err(ServiceError::storage)?;
            for row in rows {
                let (id, payload, raw_last_used) = row.map_err(ServiceError::storage)?;
                let Ok(mut session) = serde_json::from_str::<Session>(&payload) else {
                    continue;
                };
                if matches!(
                    session.state,
                    SessionState::Running | SessionState::AwaitingHuman
                ) || (busy && session.state == SessionState::Ready)
                {
                    continue;
                }
                let referenced = referenced_provider_sessions.contains(&id)
                    || active_cleanup_payloads.iter().any(|p| p.contains(&id));
                let expirable = !session.can_reopen_saved_web_chat()
                    && (matches!(
                        session.state,
                        SessionState::Closed
                            | SessionState::Deleted
                            | SessionState::Invalidated
                            | SessionState::OutcomeUnknown
                    ) || session.mode == SessionMode::Temporary
                        || session.transport == ProviderTransport::Api);
                if !referenced && raw_last_used > 0 && raw_last_used < cutoff && expirable {
                    pruned_session_ids.insert(id);
                } else if !session.history.is_empty()
                    && (!session.is_continuable()
                        || (session.state == SessionState::Closed
                            && session.transport != ProviderTransport::Api)
                        || (session.transport == ProviderTransport::Api
                            && !referenced
                            && raw_last_used > 0
                            && raw_last_used < compact_cutoff))
                {
                    session.history.clear();
                    let serialized =
                        serde_json::to_string(&session).map_err(ServiceError::storage)?;
                    compacted_sessions.insert(id, serialized);
                }
            }
        }
        let mut candidates = Vec::new();
        // Protect both saved records and in-flight tool observations. An active
        // worker can also hold a reference that has not reached its journal yet.
        if !busy {
            let mut query = tx.prepare(
                "SELECT a.scope,a.id FROM objects a WHERE a.kind='artifact' AND json_extract(a.payload,'$.created_at')<?1
                 AND NOT EXISTS(
                     SELECT 1 FROM events e
                     WHERE instr(e.data,a.id)>0
                       AND NOT (
                           e.at < ?1
                           AND e.kind NOT IN ('browser_turn','browser_session','subagent_browser_session')
                           AND NOT EXISTS(SELECT 1 FROM runs t WHERE t.id = e.run_id AND t.state IN ('queued','running'))
                           AND NOT EXISTS(SELECT 1 FROM run_stats r WHERE r.id = e.run_id AND r.state IN ('queued','preparing','submitted','running'))
                       )
                 )
                 AND NOT EXISTS(SELECT 1 FROM timeline_items ti WHERE instr(ti.payload_json,a.id)>0)"
            ).map_err(ServiceError::storage)?;
            let raw_candidates: Vec<(String, String)> = query
                .query_map([cutoff], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(ServiceError::storage)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(ServiceError::storage)?;
            let mut ref_query = tx
                .prepare(
                    "SELECT r.scope, r.kind, r.id FROM objects r
                     WHERE r.kind != 'artifact' AND instr(r.payload, ?1) > 0",
                )
                .map_err(ServiceError::storage)?;
            for (scope, art_id) in raw_candidates {
                let refs = ref_query
                    .query_map([&art_id], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                        ))
                    })
                    .map_err(ServiceError::storage)?;
                let mut still_referenced = false;
                for r in refs {
                    let (r_scope, r_kind, r_id) = r.map_err(ServiceError::storage)?;
                    if r_scope == "local" && r_kind == "run" {
                        if pruned_run_ids.contains(&r_id) {
                            continue;
                        }
                        if let Some(compacted) = compacted_runs.get(&r_id) {
                            if !compacted.contains(&art_id) {
                                continue;
                            }
                        }
                    } else if r_scope == "local" && r_kind == "session" {
                        if pruned_session_ids.contains(&r_id) {
                            continue;
                        }
                        if let Some(compacted) = compacted_sessions.get(&r_id) {
                            if !compacted.contains(&art_id) {
                                continue;
                            }
                        }
                    } else if r_kind == "remote"
                        && r_id == "turn"
                        && pruned_session_ids.contains(&r_scope)
                    {
                        continue;
                    }
                    still_referenced = true;
                    break;
                }
                if !still_referenced {
                    candidates.push((scope, art_id));
                }
            }
        }
        let candidate_ids: HashSet<_> = candidates.iter().cloned().collect();
        let mut all_hashes = HashSet::new();
        let mut retained_hashes = HashSet::new();
        {
            let mut query = tx.prepare("SELECT scope,id,json_extract(payload,'$.hash') FROM objects WHERE kind='artifact'")
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(ServiceError::storage)?;
            for row in rows {
                let (scope, id, hash) = row.map_err(ServiceError::storage)?;
                all_hashes.insert(hash.clone());
                if !candidate_ids.contains(&(scope, id)) {
                    retained_hashes.insert(hash);
                }
            }
        }
        let pruned_events: u64 = tx
            .query_row(
                "SELECT count(*) FROM events e
                 WHERE e.at < ?1
                   AND e.kind NOT IN ('browser_turn','browser_session','subagent_browser_session')
                   AND NOT EXISTS(
                       SELECT 1 FROM runs t
                       WHERE t.id = e.run_id
                         AND t.state IN ('queued','running')
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM run_stats r
                       WHERE r.id = e.run_id
                         AND r.state IN ('queued','preparing','submitted','running')
                   )",
                [cutoff],
                |row| row.get(0),
            )
            .map_err(ServiceError::storage)?;
        let mut compacted_items: Vec<(String, i64, String)> = Vec::new();
        {
            let mut query = tx
                .prepare(
                    "SELECT ti.session_id, ti.seq, ti.payload_json
                     FROM timeline_items ti
                     WHERE ti.kind = 'tool_execution'
                       AND ti.created_at_ms > 0
                       AND ti.created_at_ms < ?1
                       AND NOT EXISTS(
                           SELECT 1 FROM runs r
                           WHERE r.id = ti.run_id
                             AND r.state IN ('queued','running')
                       )",
                )
                .map_err(ServiceError::storage)?;
            let rows = query
                .query_map([cutoff], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(ServiceError::storage)?;
            for row in rows {
                let (sid, seq, payload) = row.map_err(ServiceError::storage)?;
                let Ok(mut item) = serde_json::from_str::<crate::rpc::pb::TimelineItem>(&payload)
                else {
                    continue;
                };
                if compact_timeline_tool_item(&mut item) {
                    let serialized = serde_json::to_string(&item).map_err(ServiceError::storage)?;
                    compacted_items.push((sid, seq, serialized));
                }
            }
        }
        let thoughts_cfg = self.thoughts_config();
        let thoughts_prune_stats = if thoughts_cfg.retention_days == 0 {
            super::thoughts::PruneStats {
                eligible_steps: 0,
                pruned_steps: 0,
                reclaimed_bytes: 0,
            }
        } else {
            let effective_thought_days = options.days.max(thoughts_cfg.retention_days);
            let thoughts_cutoff = now - i64::from(effective_thought_days) * 86_400_000;
            super::thoughts::prune_thoughts_in_tx(
                &tx,
                thoughts_cutoff,
                !(options.prune && !options.dry_run),
            )?
        };
        let mut stats = CacheStats {
            retention_days: options.days,
            last_cleanup: last,
            busy,
            eligible_artifacts: candidates.len() as u64,
            expired_cache: tx
                .query_row(
                    "SELECT count(*) FROM cache WHERE expires<?1",
                    [now],
                    |row| row.get(0),
                )
                .map_err(ServiceError::storage)?,
            pruned_events,
            compacted_turns: compacted_items.len() as u64,
            pruned_thoughts: if options.prune && !options.dry_run {
                thoughts_prune_stats.pruned_steps
            } else {
                thoughts_prune_stats.eligible_steps
            },
            thoughts_retention_days: thoughts_cfg.retention_days,
            pruned_provider_runs: pruned_run_ids.len() as u64,
            compacted_provider_runs: compacted_runs.len() as u64,
            pruned_provider_sessions: pruned_session_ids.len() as u64,
            compacted_provider_sessions: compacted_sessions.len() as u64,
            ..Default::default()
        };
        let mut removals = Vec::new();
        for entry in entries(&self.root.join("blobs"))? {
            let Some(meta) = metadata(&entry.path())? else {
                continue;
            };
            if !meta.is_file() || meta.file_type().is_symlink() {
                continue;
            }
            stats.blob_bytes += meta.len();
            let name = entry.file_name().to_string_lossy().into_owned();
            let hash = name.len() == 64 && name.bytes().all(|ch| ch.is_ascii_hexdigit());
            let expired = hash && all_hashes.contains(&name) && !retained_hashes.contains(&name);
            let orphan = (hash && !all_hashes.contains(&name) || owned_name(&name, "tmp_"))
                && old(&meta, now - TEMP_AGE_MS);
            if !busy && (expired || orphan) {
                stats.orphan_blobs += u64::from(orphan);
                removals.push(Removal {
                    path: entry.path(),
                    bytes: meta.len(),
                    directory: false,
                    lease: None,
                });
            }
        }
        for (category, prefix) in [("uploads", "turn_"), ("media", "download_")] {
            for entry in entries(&self.root.join(category))? {
                let Some(meta) = metadata(&entry.path())? else {
                    continue;
                };
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    continue;
                }
                let mut newest = meta.modified().map_err(ServiceError::storage)?;
                let Some(bytes) = directory_size(&entry.path(), &mut newest)? else {
                    continue;
                };
                stats.temporary_bytes += bytes;
                if !owned_name(&entry.file_name().to_string_lossy(), prefix)
                    || newest
                        .duration_since(UNIX_EPOCH)
                        .map_err(ServiceError::storage)?
                        .as_millis()
                        >= (now - TEMP_AGE_MS).max(0) as u128
                {
                    continue;
                }
                let lock = entry.path().join(".lease");
                let lease = match try_open_temp_lease(&lock)? {
                    TempLease::Acquired(file) => {
                        (options.prune && !options.dry_run).then_some(file)
                    }
                    TempLease::LockedOrInvalid | TempLease::Gone => continue,
                    TempLease::Missing if !busy => None,
                    TempLease::Missing => continue,
                };
                stats.temporary_entries += 1;
                removals.push(Removal {
                    path: entry.path(),
                    bytes,
                    directory: true,
                    lease,
                });
            }
        }
        // Staging entries under `blobs/.tmp` always hold a `.lease` before `blob_lease`
        // is dropped, so any unlocked entry is an abandoned crash leftover and can be
        // reclaimed immediately regardless of `busy` or age.
        // Consistent with `uploads/` and `media/`, `temporary_bytes` tracks total staging
        // usage (including active writers), while `temporary_entries` counts reclaimable
        // entries queued in `removals`.
        for entry in entries(&self.root.join("blobs").join(".tmp"))? {
            let Some(meta) = metadata(&entry.path())? else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let mut newest = meta.modified().map_err(ServiceError::storage)?;
            let Some(bytes) = directory_size(&entry.path(), &mut newest)? else {
                continue;
            };
            stats.temporary_bytes += bytes;
            if !owned_name(&entry.file_name().to_string_lossy(), "tmp_") {
                continue;
            }
            let lock = entry.path().join(".lease");
            let lease = match try_open_temp_lease(&lock)? {
                TempLease::Acquired(file) => (options.prune && !options.dry_run).then_some(file),
                TempLease::LockedOrInvalid => continue,
                TempLease::Gone => {
                    if metadata(&entry.path())?.is_none() {
                        stats.temporary_bytes = stats.temporary_bytes.saturating_sub(bytes);
                    }
                    continue;
                }
                TempLease::Missing => {
                    if metadata(&entry.path())?.is_none() {
                        stats.temporary_bytes = stats.temporary_bytes.saturating_sub(bytes);
                        continue;
                    }
                    None
                }
            };
            stats.temporary_entries += 1;
            removals.push(Removal {
                path: entry.path(),
                bytes,
                directory: true,
                lease,
            });
        }
        stats.reclaimable_bytes = removals.iter().map(|file| file.bytes).sum();
        if options.prune && !options.dry_run {
            tx.execute("DELETE FROM cache WHERE expires<?1", [now])
                .map_err(ServiceError::storage)?;
            if stats.pruned_events > 0 {
                tx.execute(
                    "DELETE FROM events
                     WHERE at < ?1
                       AND kind NOT IN ('browser_turn','browser_session','subagent_browser_session')
                       AND NOT EXISTS(
                           SELECT 1 FROM runs t
                           WHERE t.id = events.run_id
                             AND t.state IN ('queued','running')
                       )
                       AND NOT EXISTS(
                           SELECT 1 FROM run_stats r
                           WHERE r.id = events.run_id
                             AND r.state IN ('queued','preparing','submitted','running')
                       )",
                    [cutoff],
                )
                .map_err(ServiceError::storage)?;
            }
            for (sid, seq, payload) in &compacted_items {
                tx.execute(
                    "UPDATE timeline_items SET payload_json=?3 WHERE session_id=?1 AND seq=?2",
                    params![sid, seq, payload],
                )
                .map_err(ServiceError::storage)?;
            }
            for id in &pruned_run_ids {
                tx.execute(
                    "DELETE FROM objects WHERE scope='local' AND kind='run' AND id=?1",
                    [id],
                )
                .map_err(ServiceError::storage)?;
                tx.execute("DELETE FROM idempotency WHERE run_id=?1", [id])
                    .map_err(ServiceError::storage)?;
            }
            for (id, payload) in &compacted_runs {
                tx.execute(
                    "UPDATE objects SET payload=?2 WHERE scope='local' AND kind='run' AND id=?1",
                    params![id, payload],
                )
                .map_err(ServiceError::storage)?;
            }
            for id in &pruned_session_ids {
                tx.execute(
                    "DELETE FROM objects WHERE scope='local' AND kind='session' AND id=?1",
                    [id],
                )
                .map_err(ServiceError::storage)?;
                tx.execute(
                    "DELETE FROM objects WHERE scope=?1 AND kind='remote' AND id='turn'",
                    [id],
                )
                .map_err(ServiceError::storage)?;
            }
            for (id, payload) in &compacted_sessions {
                tx.execute(
                    "UPDATE objects SET payload=?2 WHERE scope='local' AND kind='session' AND id=?1",
                    params![id, payload],
                )
                .map_err(ServiceError::storage)?;
            }
            for (scope, id) in &candidates {
                tx.execute(
                    "DELETE FROM objects WHERE scope=?1 AND kind='artifact' AND id=?2",
                    params![scope, id],
                )
                .map_err(ServiceError::storage)?;
            }
            tx.commit().map_err(ServiceError::storage)?;
            for file in removals {
                drop(file.lease);
                let removed = if file.directory {
                    retry_transient(|| fs::remove_dir_all(&file.path))
                } else {
                    retry_transient(|| fs::remove_file(&file.path))
                };
                if let Err(error) = removed {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        continue;
                    }
                    return Err(ServiceError::storage(error));
                }
                stats.reclaimed_bytes += file.bytes;
                if file.directory {
                    stats.temporary_bytes -= file.bytes;
                } else {
                    stats.blob_bytes -= file.bytes;
                }
            }
            stats.pruned = true;
            stats.last_cleanup = now;
            conn.execute("INSERT INTO objects VALUES('local','maintenance','cache',?1) ON CONFLICT(scope,kind,id) DO UPDATE SET payload=excluded.payload",
                [serde_json::json!({"last_cleanup":now}).to_string()]).map_err(ServiceError::storage)?;
            if stats.pruned_events > 0
                || stats.compacted_turns > 0
                || stats.expired_cache > 0
                || stats.pruned_provider_runs > 0
                || stats.compacted_provider_runs > 0
                || stats.pruned_provider_sessions > 0
                || stats.compacted_provider_sessions > 0
                || !candidates.is_empty()
            {
                let _ = conn.execute_batch("PRAGMA incremental_vacuum(256); PRAGMA optimize;");
            }
        } else {
            drop(tx);
        }
        drop(conn);
        if options.prune && !options.dry_run && !busy {
            let wt_base = crate::core::worktree::worktree_base_dir(&self.root);
            stats.pruned_worktrees = crate::core::worktree::prune_worktrees(
                self,
                &wt_base,
                crate::core::worktree::DEFAULT_WORKTREE_KEEP_COUNT,
            );
        }
        Ok(Some(stats))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn artifact(store: &Store, name: &str, data: &[u8], created_at: i64) -> Artifact {
        let mut value = store
            .artifact("default", name, "image/png", data, "browser")
            .unwrap();
        value.created_at = created_at;
        store.put("default", "artifact", &value.id, &value).unwrap();
        value
    }

    #[test]
    fn cache_retention_protects_records_events_shared_blobs_and_preview() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let old = now - 8 * 86_400_000;
        let unused = artifact(&store, "unused.png", b"unused", old);
        let recent = artifact(&store, "recent.png", b"recent", now - 6 * 86_400_000);
        let saved = artifact(&store, "saved.png", b"saved", old);
        let alias = artifact(&store, "alias.png", b"saved", old);
        store
            .put(
                "local",
                "agent",
                "saved",
                &json!({"state":"completed","request":{"artifacts":[saved.id]}}),
            )
            .unwrap();
        let from_event = artifact(&store, "event.png", b"event", old);
        store
            .event("saved", "tool_result", json!({"artifacts":[from_event.id]}))
            .unwrap();
        for kind in ["run", "session"] {
            let image = artifact(&store, kind, kind.as_bytes(), old);
            store
                .put(
                    "local",
                    kind,
                    kind,
                    &json!({"provider":"gemini-web","account_id":"default","mode":"chat","state":"closed","artifacts":[image.id],"request":{"account_id":"default","mode":"chat","messages":[]}}),
                )
                .unwrap();
        }
        // A broken referenced blob is kept for recovery, even after retention expires.
        let (_, saved_path) = store.artifact_path("default", &saved.id).unwrap();
        fs::write(&saved_path, b"corrupt").unwrap();
        store
            .cache_put("default", "expired", &json!(true), 0)
            .unwrap();
        let now = now_ms();
        let before = store.total_changes();
        let preview = store
            .cache_at(
                Options {
                    prune: true,
                    dry_run: true,
                    ..Default::default()
                },
                now + 1,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(preview.eligible_artifacts, 2);
        assert_eq!(preview.reclaimable_bytes, 6);
        assert!(!preview.pruned);
        assert_eq!(preview.last_cleanup, 0);
        assert_eq!(store.total_changes(), before);
        assert_eq!(
            store.artifact_bytes("default", &unused.id).unwrap().1,
            b"unused"
        );
        let cleaned = store
            .cache_at(
                Options {
                    prune: true,
                    ..Default::default()
                },
                now + 1,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cleaned.reclaimed_bytes, preview.reclaimable_bytes);
        assert_eq!(cleaned.expired_cache, 1);
        assert!(cleaned.pruned);
        assert!(store.artifact_path("default", &unused.id).is_err());
        assert!(store.artifact_path("default", &alias.id).is_err());
        assert_eq!(
            store.artifact_bytes("default", &recent.id).unwrap().1,
            b"recent"
        );
        assert!(store.artifact_path("default", &saved.id).is_ok());
        assert_eq!(fs::read(saved_path).unwrap(), b"corrupt");
        assert!(store.artifact_bytes("default", &from_event.id).is_ok());
        for kind in ["agent", "run", "session"] {
            assert_eq!(
                store
                    .list::<serde_json::Value>("local", kind)
                    .unwrap()
                    .len(),
                1
            );
        }
        assert_eq!(store.events("saved", 0).unwrap().len(), 1);
    }

    #[test]
    fn cache_cleanup_respects_temp_leases_active_work_grace_and_owned_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms() + 2 * TEMP_AGE_MS;
        let active_path = dir.path().join("uploads").join(id("turn"));
        let guard = crate::service::TempDirGuard::new(active_path.clone()).unwrap();
        fs::write(active_path.join("input.png"), b"active pixels").unwrap();
        let abandoned = dir.path().join("media").join(id("download"));
        fs::create_dir_all(&abandoned).unwrap();
        fs::write(abandoned.join(".lease"), b"").unwrap();
        fs::write(abandoned.join("output.png"), b"abandoned").unwrap();
        let legacy = dir.path().join("uploads").join(id("turn"));
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("input"), b"legacy").unwrap();
        let fresh = dir.path().join("media").join(id("download"));
        fs::create_dir_all(&fresh).unwrap();
        let fresh_file = fs::File::create(fresh.join("new.png")).unwrap();
        fresh_file
            .set_times(
                fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_millis(now as u64)),
            )
            .unwrap();
        let orphan = dir.path().join("blobs").join(digest(b"orphan"));
        fs::write(&orphan, b"orphan").unwrap();
        let partial = dir.path().join("blobs").join(id("tmp"));
        fs::write(&partial, b"partial").unwrap();
        let profile = dir.path().join("profile");
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("Cookies"), b"keep").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&profile, dir.path().join("uploads").join(id("turn"))).unwrap();
        let ses = store
            .create_session(
                crate::rpc::pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Busy".into()),
                    profile_id: Some("coding".into()),
                    model: None,
                    isolation: crate::rpc::pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
                None,
                None,
            )
            .unwrap();
        let active_run = store
            .create_run(
                &ses.id,
                "user_input",
                &crate::rpc::pb::InputOrigin::default(),
            )
            .unwrap();
        let options = Options {
            prune: true,
            ..Default::default()
        };
        let busy = store.cache_at(options, now, None).unwrap().unwrap();
        assert!(busy.busy);
        assert!(!abandoned.exists());
        assert!(active_path.exists() && legacy.exists() && orphan.exists() && partial.exists());
        store
            .finish_run(
                &active_run.id,
                "completed",
                crate::core::store::RunFinish {
                    elapsed_ms: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        let idle = store.cache_at(options, now, None).unwrap().unwrap();
        assert!(!idle.busy);
        assert_eq!(idle.orphan_blobs, 2);
        assert!(!legacy.exists() && !orphan.exists() && !partial.exists());
        assert!(active_path.exists() && fresh.exists());
        assert_eq!(fs::read(profile.join("Cookies")).unwrap(), b"keep");
        drop(guard);
        assert!(!active_path.exists());
    }

    #[test]
    fn cache_reclaims_abandoned_blob_staging_under_busy_while_protecting_live_uploads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let ses = store
            .create_session(
                crate::rpc::pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Busy2".into()),
                    profile_id: Some("coding".into()),
                    model: None,
                    isolation: crate::rpc::pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
                None,
                None,
            )
            .unwrap();
        let _active_run = store
            .create_run(
                &ses.id,
                "user_input",
                &crate::rpc::pb::InputOrigin::default(),
            )
            .unwrap();

        let mut live = store
            .artifact_writer(
                "default",
                "live.bin",
                "application/octet-stream",
                Some(10),
                None,
                "input",
            )
            .unwrap();
        live.write_chunk(b"12345").unwrap();

        let crashed = dir.path().join("blobs").join(".tmp").join(id("tmp"));
        fs::create_dir_all(&crashed).unwrap();
        fs::write(crashed.join(".lease"), b"").unwrap();
        fs::write(crashed.join("data"), b"crashed upload bytes").unwrap();

        let stats = store
            .cache_at(
                Options {
                    prune: true,
                    ..Default::default()
                },
                now_ms(),
                None,
            )
            .unwrap()
            .unwrap();
        assert!(stats.busy);
        assert!(!crashed.exists());
        assert_eq!(stats.temporary_entries, 1);
        assert_eq!(stats.reclaimed_bytes, b"crashed upload bytes".len() as u64);

        live.write_chunk(b"67890").unwrap();
        let art = live.finish().unwrap();
        assert_eq!(
            store.artifact_bytes("default", &art.id).unwrap().1,
            b"1234567890"
        );
    }

    #[test]
    fn cache_automatic_interval_and_pressure_reclaim_only_eligible_files() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let options = Options {
            prune: true,
            ..Default::default()
        };
        assert!(store
            .cache_at(options, now, Some(INTERVAL))
            .unwrap()
            .is_some());
        let image = artifact(&store, "old", b"old", now - 8 * 86_400_000);
        assert!(store
            .cache_at(
                options,
                now + INTERVAL.as_millis() as i64 - 1,
                Some(INTERVAL)
            )
            .unwrap()
            .is_none());
        assert!(store.artifact_path("default", &image.id).is_ok());
        assert!(store
            .cache_at(options, now + INTERVAL.as_millis() as i64, Some(INTERVAL))
            .unwrap()
            .is_some());
        assert!(store.artifact_path("default", &image.id).is_err());

        let pressure_dir = tempfile::tempdir().unwrap();
        let pressure = Store::open(pressure_dir.path()).unwrap();
        let path = pressure_dir
            .path()
            .join("blobs")
            .join(digest(b"abandoned large blob"));
        let file = fs::File::create(&path).unwrap();
        file.set_len(BLOB_LIMIT).unwrap(); // Sparse fixture; does not allocate a GiB.
        file.set_times(
            fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(48 * 3600)),
        )
        .unwrap();
        drop(file);
        let input = pressure
            .artifact("default", "new", "text/plain", b"new", "input")
            .unwrap();
        assert!(!path.exists());
        assert_eq!(
            pressure.artifact_bytes("default", &input.id).unwrap().1,
            b"new"
        );
        let retained_dir = tempfile::tempdir().unwrap();
        let retained = Store::open(retained_dir.path()).unwrap();
        let image = artifact(&retained, "retained", b"pixels", now - 8 * 86_400_000);
        let (_, path) = retained.artifact_path("default", &image.id).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(BLOB_LIMIT).unwrap();
        drop(file);
        retained
            .put(
                "local",
                "agent",
                "saved",
                &json!({"state":"completed","artifacts":[image.id]}),
            )
            .unwrap();
        let error = retained
            .artifact("default", "new", "text/plain", b"new", "input")
            .unwrap_err();
        assert!(error.message.contains("3 more bytes required"));
        assert_eq!(fs::metadata(path).unwrap().len(), BLOB_LIMIT);
        assert!(retained.artifact_path("default", &image.id).is_ok());
    }

    #[test]
    fn cache_command_defaults_to_seven_days_and_rejects_ambiguous_input() {
        assert_eq!(Options::parse(&[]).unwrap(), Options::default());
        assert_eq!(Options::parse(&["prune"]).unwrap().days, 7);
        assert!(
            Options::parse(&["prune", "--dry-run", "7"])
                .unwrap()
                .dry_run
        );
        for args in [
            vec!["prune", "0"],
            vec!["prune", "-1"],
            vec!["prune", "3651"],
            vec!["prune", "7", "14"],
            vec!["stats", "--dry-run"],
            vec!["prune", "--dry-run", "--dry-run"],
        ] {
            assert!(Options::parse(&args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn cache_waits_for_input_registration_across_store_connections() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let image = artifact(&store, "input.png", b"input", now_ms() - 8 * 86_400_000);
        let pin = store.blob_lease().unwrap();
        let cleaner = Store::open(dir.path()).unwrap();
        let (started, ready) = std::sync::mpsc::channel();
        let (finished, done) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            started.send(()).unwrap();
            finished
                .send(cleaner.cache_report(Options {
                    prune: true,
                    ..Default::default()
                }))
                .unwrap();
        });
        ready.recv().unwrap();
        assert!(matches!(
            done.recv_timeout(Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        store
            .put(
                "local",
                "agent",
                "saved",
                &json!({"state":"completed","artifacts":[image.id]}),
            )
            .unwrap();
        drop(pin);
        assert_eq!(
            done.recv_timeout(Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .eligible_artifacts,
            0
        );
        thread.join().unwrap();
        assert_eq!(
            store.artifact_bytes("default", &image.id).unwrap().1,
            b"input"
        );
    }

    #[test]
    fn cache_entries_handles_missing_dir_and_concurrent_staging_drops() {
        struct JoinOnDrop {
            stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }
        impl Drop for JoinOnDrop {
            fn drop(&mut self) {
                self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert!(entries(&dir.path().join("does-not-exist"))
            .unwrap()
            .is_empty());

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_dropper = stop.clone();
        let dropper_store = store.clone();
        let mut dropper = JoinOnDrop {
            stop: stop.clone(),
            handle: Some(std::thread::spawn(move || {
                for _ in 0..40 {
                    if stop_dropper.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    let mut writer = dropper_store
                        .artifact_writer(
                            "default",
                            "ephemeral.bin",
                            "application/octet-stream",
                            Some(32),
                            None,
                            "input",
                        )
                        .unwrap();
                    writer.write_chunk(&[7; 16]).unwrap();
                    drop(writer);
                }
            })),
        };
        for _ in 0..40 {
            let stats = store.cache_report(Options::default()).unwrap();
            assert!(!stats.pruned);
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        dropper.handle.take().unwrap().join().unwrap();
    }

    #[test]
    fn cache_retention_prunes_old_non_ownership_events_compacts_aged_steps_and_preserves_recent() {
        use crate::rpc::pb;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let old_ts = now - 10 * 86_400_000;
        let recent_ts = now - 2 * 86_400_000;

        let make_tool_item =
            |session_id: &str, run_id: &str, created_at_ms: i64| pb::TimelineItem {
                id: String::new(),
                session_id: session_id.into(),
                seq: 0,
                run_id: Some(run_id.into()),
                created_at_ms,
                body: Some(pb::timeline_item::Body::ToolExecution(
                    pb::ToolExecutionItem {
                        step: 1,
                        call_id: "s1_c0".into(),
                        tool_name: "edit_file".into(),
                        args_json: json!({
                            "path": "src/main.rs",
                            "replace_all": true,
                            "old_text": "old_body".repeat(200),
                            "new_text": "new_body".repeat(200),
                        })
                        .to_string(),
                        ok: true,
                        output: "test output ".repeat(30),
                        artifacts: vec![],
                        elapsed_ms: 350,
                        pruned: false,
                        cancelled: false,
                        call_index: 0,
                        subagent: None,
                        summary: None,
                    },
                )),
            };
        let origin = pb::InputOrigin {
            channel_id: "cli:local".into(),
            actor_id: "owner".into(),
            actor_name: "Owner".into(),
            external_message_id: None,
        };

        let ses_old = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Old".into()),
                    profile_id: Some("coding".into()),
                    model: None,
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
                None,
                None,
            )
            .unwrap();
        let ses_active = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Active".into()),
                    profile_id: Some("coding".into()),
                    model: None,
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
                None,
                None,
            )
            .unwrap();
        let ses_recent = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Recent".into()),
                    profile_id: Some("coding".into()),
                    model: None,
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: None,
                    temporary: false,
                },
                None,
                None,
            )
            .unwrap();

        // 1. Old completed run (10 days old) + non-ownership & ownership events.
        let run_old = store
            .create_run(&ses_old.id, "user_input", &origin)
            .unwrap()
            .id;
        store
            .finish_run(
                &run_old,
                "completed",
                crate::core::store::RunFinish {
                    elapsed_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        let old_item = store
            .append_timeline_item(make_tool_item(&ses_old.id, &run_old, old_ts))
            .unwrap();

        // 2. Old still-running run (10 days old) — events and items must NOT be pruned.
        let run_active = store
            .create_run(&ses_active.id, "user_input", &origin)
            .unwrap()
            .id;
        let _active_item = store
            .append_timeline_item(make_tool_item(&ses_active.id, &run_active, old_ts))
            .unwrap();

        // 3. Recent completed run (2 days old) — must remain 100% lossless.
        let run_recent = store
            .create_run(&ses_recent.id, "user_input", &origin)
            .unwrap()
            .id;
        store
            .finish_run(
                &run_recent,
                "completed",
                crate::core::store::RunFinish {
                    elapsed_ms: 100,
                    ..Default::default()
                },
            )
            .unwrap();
        let recent_item = store
            .append_timeline_item(make_tool_item(&ses_recent.id, &run_recent, recent_ts))
            .unwrap();

        // Insert events and backdate old ones explicitly.
        for kind in [
            "tool_started",
            "tool_finished",
            "step_started",
            "browser_turn",
            "browser_session",
            "subagent_browser_session",
        ] {
            store.event(&run_old, kind, json!({"k": kind})).unwrap();
        }
        store
            .event(&run_active, "tool_started", json!({"tool": "read_file"}))
            .unwrap();
        store
            .event(&run_recent, "tool_started", json!({"tool": "read_file"}))
            .unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE events SET at = ?1 WHERE run_id IN (?2, ?3)",
                params![old_ts, run_old, run_active],
            )
            .unwrap();
            conn.execute(
                "UPDATE events SET at = ?1 WHERE run_id = ?2",
                params![recent_ts, run_recent],
            )
            .unwrap();
        }

        // Dry run reports exact counts without mutating DB.
        let dry = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: true,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(dry.pruned_events, 3);
        assert_eq!(dry.compacted_turns, 1);
        assert!(!dry.pruned);
        assert_eq!(store.events(&run_old, 0).unwrap().len(), 6);

        // Real prune deletes expired non-ownership events, keeps ownership + active + recent,
        // and compacts old tool timeline items once.
        let pruned = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(pruned.pruned_events, 3);
        assert_eq!(pruned.compacted_turns, 1);

        let old_events: Vec<String> = store
            .events(&run_old, 0)
            .unwrap()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        assert_eq!(
            old_events,
            vec![
                "browser_turn",
                "browser_session",
                "subagent_browser_session"
            ]
        );
        assert_eq!(store.events(&run_active, 0).unwrap().len(), 1);
        assert_eq!(store.events(&run_recent, 0).unwrap().len(), 1);

        // Old timeline item compacted: heavy args & output preview stripped, summary keys kept.
        let old_page = store
            .get_timeline(&pb::GetTimelineRequest {
                session_id: ses_old.id.clone(),
                before_seq: None,
                after_seq: None,
                limit: 10,
            })
            .unwrap();
        let compacted = old_page
            .items
            .iter()
            .find(|i| i.seq == old_item.seq)
            .unwrap();
        if let Some(pb::timeline_item::Body::ToolExecution(t)) = &compacted.body {
            assert!(t.pruned, "compacted tool item must set pruned=true");
            assert!(t.output.is_empty());
            let args: serde_json::Value = serde_json::from_str(&t.args_json).unwrap();
            assert_eq!(args["path"], "src/main.rs");
            assert_eq!(args["replace_all"], true);
            assert!(args.get("old_text").is_none());
            assert!(args.get("new_text").is_none());
        } else {
            panic!("expected ToolExecution body");
        }

        // Recent item (< 7d) is 100% lossless.
        let recent_page = store
            .get_timeline(&pb::GetTimelineRequest {
                session_id: ses_recent.id.clone(),
                before_seq: None,
                after_seq: None,
                limit: 10,
            })
            .unwrap();
        let kept = recent_page
            .items
            .iter()
            .find(|i| i.seq == recent_item.seq)
            .unwrap();
        if let Some(pb::timeline_item::Body::ToolExecution(t)) = &kept.body {
            assert!(!t.pruned, "recent tool item must stay pruned=false");
            assert!(t.output.starts_with("test output"));
            let args: serde_json::Value = serde_json::from_str(&t.args_json).unwrap();
            assert!(args["old_text"].as_str().unwrap().starts_with("old_body"));
        } else {
            panic!("expected ToolExecution body");
        }

        // Second prune is idempotent (0 events, 0 compacted turns).
        let second = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(second.pruned_events, 0);
        assert_eq!(second.compacted_turns, 0);

        // Verify EXPLAIN QUERY PLAN uses events_at and PK lookups on runs / run_stats (no table scans).
        let conn = store.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT count(*) FROM events e
                 WHERE e.at < ?1
                   AND e.kind NOT IN ('browser_turn','browser_session','subagent_browser_session')
                   AND NOT EXISTS(
                       SELECT 1 FROM runs t
                       WHERE t.id = e.run_id
                         AND t.state IN ('queued','running')
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM run_stats r
                       WHERE r.id = e.run_id
                         AND r.state IN ('queued','preparing','submitted','running')
                   )",
            )
            .unwrap();
        let plan_lines: Vec<String> = stmt
            .query_map([now], |row| row.get::<_, String>(3))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        let plan = plan_lines.join("\n");
        assert!(
            plan.contains("USING INDEX events_at"),
            "expected events_at index: {plan}"
        );
        assert!(
            plan.contains("sqlite_autoindex_runs_1") || plan.contains("USING PRIMARY KEY"),
            "expected runs PK lookup: {plan}"
        );
        assert!(
            plan.contains("sqlite_autoindex_run_stats_1") || plan.contains("USING PRIMARY KEY"),
            "expected run_stats PK lookup: {plan}"
        );
        assert!(
            !plan.contains("SCAN "),
            "retention query must not full-scan any table: {plan}"
        );
    }

    #[test]
    fn compact_tool_args_preserves_scope_and_drops_legacy_read_only() {
        let compacted = compact_tool_args(&serde_json::json!({
            "label": "Frontend",
            "mode": "edit",
            "scope": ["frontend/", "shared/"],
            "read_only": true,
            "task": "x".repeat(400)
        }));
        assert_eq!(compacted["mode"], serde_json::json!("edit"));
        assert_eq!(
            compacted["scope"],
            serde_json::json!(["frontend/", "shared/"])
        );
        assert!(compacted.get("read_only").is_none());
        assert!(compacted.get("task").is_none());
    }

    #[test]
    fn compact_timeline_tool_item_prunes_subagent_heavy_payloads_preserving_skeleton() {
        use crate::rpc::pb;
        let mut item = pb::TimelineItem {
            id: "ti_sub".into(),
            session_id: "ses_1".into(),
            seq: 1,
            run_id: Some("run_1".into()),
            created_at_ms: 100,
            body: Some(pb::timeline_item::Body::ToolExecution(
                pb::ToolExecutionItem {
                    step: 1,
                    call_id: "s1_c0".into(),
                    tool_name: "spawn_agent".into(),
                    args_json: serde_json::json!({
                        "label": "Audit",
                        "mode": "explore",
                        "task": "t".repeat(500)
                    })
                    .to_string(),
                    ok: true,
                    output: "Detailed summary".repeat(40),
                    artifacts: vec![],
                    elapsed_ms: 2500,
                    pruned: false,
                    cancelled: false,
                    call_index: 0,
                    summary: Some("explore · 1 tool · 2.5s".into()),
                    subagent: Some(pb::SubagentTrace {
                        subagent_id: "sub_1".into(),
                        mode: "explore".into(),
                        label: "Audit".into(),
                        resolved_model: "gemini/flash".into(),
                        fallback_reason: None,
                        steps_used: 1,
                        max_steps: 8,
                        final_status: "completed".into(),
                        usage: None,
                        files_changed: vec!["src/lib.rs".into()],
                        children: vec![pb::ToolExecutionItem {
                            step: 1,
                            call_id: "s1_c0/s1_c0".into(),
                            tool_name: "read_file".into(),
                            args_json: serde_json::json!({
                                "path": "src/lib.rs",
                                "extra_big": "x".repeat(500)
                            })
                            .to_string(),
                            ok: true,
                            output: "fn main() {}\n".repeat(100),
                            artifacts: vec![],
                            elapsed_ms: 15,
                            pruned: false,
                            cancelled: false,
                            call_index: 0,
                            subagent: None,
                            summary: Some("100 lines".into()),
                        }],
                        thoughts: vec![pb::ThoughtItem {
                            step: 1,
                            thought: Some(pb::StepThought {
                                status: pb::ThoughtStatus::Available as i32,
                                blocks: vec![pb::ThoughtBlock {
                                    kind: Some(pb::thought_block::Kind::Plain(pb::PlainThought {
                                        text: "Deep reasoning text".into(),
                                        signature: None,
                                    })),
                                }],
                                plain_chars: 19,
                                redacted_count: 0,
                                redacted_bytes: 0,
                                tokens: Some(40),
                            }),
                            timing: None,
                        }],
                    }),
                },
            )),
        };

        assert!(compact_timeline_tool_item(&mut item));
        let Some(pb::timeline_item::Body::ToolExecution(tool)) = item.body else {
            panic!("expected tool execution");
        };
        assert!(tool.pruned);
        assert!(tool.output.is_empty());
        assert_eq!(tool.summary.as_deref(), Some("explore · 1 tool · 2.5s"));
        let sub = tool.subagent.expect("subagent skeleton preserved");
        assert_eq!(sub.resolved_model, "gemini/flash");
        assert_eq!(sub.files_changed, vec!["src/lib.rs"]);
        assert_eq!(sub.children.len(), 1);
        assert!(sub.children[0].pruned);
        assert!(sub.children[0].output.is_empty());
        assert_eq!(sub.children[0].tool_name, "read_file");
        assert_eq!(sub.children[0].summary.as_deref(), Some("100 lines"));
        assert!(sub.children[0].args_json.contains("src/lib.rs"));
        assert!(!sub.children[0].args_json.contains("extra_big"));
        let th = sub.thoughts[0].thought.as_ref().unwrap();
        assert!(th.blocks.is_empty());
        assert_eq!(th.status, pb::ThoughtStatus::Pruned as i32);
    }

    #[test]
    fn cache_retention_compacts_and_prunes_provider_runs_and_sessions_preserving_run_stats_and_freeing_artifacts(
    ) {
        use crate::rpc::pb;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let old_ts = now - 10 * 86_400_000;
        let mid_ts = now - 2 * 86_400_000;
        let fresh_ts = now - 3_600_000;

        let old_run_art = artifact(&store, "old_run.png", b"old-run-bytes", old_ts);
        let old_sess_art = artifact(&store, "old_sess.png", b"old-sess-bytes", old_ts);
        let kept_sess_art = artifact(&store, "kept_sess.png", b"kept-sess-bytes", old_ts);

        let make_run = |id: &str, updated_at: i64, art_id: Option<&str>| {
            let mut req = TurnRequest::text("hello world prompt");
            req.account_id = "deepseek".into();
            req.model = Some("deepseek-chat".into());
            req.tools = vec![ToolDefinition {
                kind: ToolKind::Function,
                name: "read_file".into(),
                description: "Read a file".into(),
                parameters: json!({"type": "object"}),
            }];
            if let Some(a) = art_id {
                req.artifacts.push(a.into());
            }
            Run {
                id: id.into(),
                provider: "deepseek".into(),
                state: "completed".into(),
                request: req,
                result: Some(TurnResult {
                    session_id: "sess_any".into(),
                    text: "assistant answer text".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 10,
                    model: Some("deepseek-chat".into()),
                    finish_reason: Some("stop".into()),
                    usage: Some(TokenUsage {
                        input_tokens: 100,
                        output_tokens: 40,
                        cached_tokens: Some(20),
                        reasoning_tokens: Some(10),
                    }),
                }),
                error: None,
                created_at: updated_at,
                updated_at,
            }
        };

        // 1. Old run (10d): must be deleted (plus idempotency row), freeing old_run_art while keeping run_stats.
        let old_run = make_run("run_old", old_ts, Some(&old_run_art.id));
        store.put("local", "run", &old_run.id, &old_run).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "INSERT INTO idempotency(scope,key,digest,run_id) VALUES('deepseek','k-old','d','run_old')",
                [],
            )
            .unwrap();
        }
        // 2. Mid-age run (2d): must be compacted in-place while preserving run_stats.
        let mid_run = make_run("run_mid", mid_ts, None);
        store.put("local", "run", &mid_run.id, &mid_run).unwrap();
        // 3. Fresh run (1h): must remain untouched.
        let fresh_run = make_run("run_fresh", fresh_ts, None);
        store
            .put("local", "run", &fresh_run.id, &fresh_run)
            .unwrap();

        let make_session = |id: &str,
                            provider: &str,
                            transport: ProviderTransport,
                            mode: SessionMode,
                            state: SessionState,
                            last_used: i64,
                            art_id: Option<&str>| {
            let mut blocks = vec![Block::Text {
                text: "history payload".into(),
            }];
            if let Some(a) = art_id {
                blocks.push(Block::Artifact {
                    artifact_id: a.into(),
                });
            }
            Session {
                id: id.into(),
                provider: provider.into(),
                account_id: provider.into(),
                mode,
                target_id: None,
                remote_url: (transport == ProviderTransport::Web)
                    .then(|| format!("https://example.test/{id}")),
                remote_session_id: None,
                history: vec![Message {
                    role: Role::User,
                    blocks,
                }],
                state,
                model: None,
                thinking: None,
                tool_digest: String::new(),
                remote_turns: 1,
                last_used,
                reuse_scope: None,
                transport,
            }
        };

        // 4. Old closed API session (10d) + workspace remote/turn sidecar: must be deleted, freeing old_sess_art.
        let old_api_sess = make_session(
            "sess_old_api",
            "deepseek",
            ProviderTransport::Api,
            SessionMode::Temporary,
            SessionState::Closed,
            old_ts,
            Some(&old_sess_art.id),
        );
        store
            .put("local", "session", &old_api_sess.id, &old_api_sess)
            .unwrap();
        store
            .put(
                &old_api_sess.id,
                "remote",
                "turn",
                &RemoteTurnRef {
                    server_id: "srv-1".into(),
                    idempotency_key: "k1".into(),
                    run_id: None,
                },
            )
            .unwrap();

        // 5. Old Web session referenced by Core `sessions.provider_session_id`: must be protected!
        let core_ses = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Referenced".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let kept_web_sess = make_session(
            "sess_kept_web",
            "gemini-web",
            ProviderTransport::Web,
            SessionMode::Chat,
            SessionState::Ready,
            old_ts,
            Some(&kept_sess_art.id),
        );
        store
            .put("local", "session", &kept_web_sess.id, &kept_web_sess)
            .unwrap();
        store
            .set_session_provider_session_id(&core_ses.id, Some(&kept_web_sess.id))
            .unwrap();

        // 6. Old closed Web chat session (10d) NOT in Core `sessions` (simulates Provider Host DB):
        //    history must be cleared, but row & remote_url must be preserved so /resume can still reopen it!
        let old_closed_web_sess = make_session(
            "sess_old_closed_web",
            "gemini-web",
            ProviderTransport::Web,
            SessionMode::Chat,
            SessionState::Closed,
            old_ts,
            None,
        );
        store
            .put(
                "local",
                "session",
                &old_closed_web_sess.id,
                &old_closed_web_sess,
            )
            .unwrap();

        // 7. Mid-age leaked ready API session (2d): history cleared.
        let leaked_api_sess = make_session(
            "sess_leaked_api",
            "deepseek",
            ProviderTransport::Api,
            SessionMode::Chat,
            SessionState::Ready,
            mid_ts,
            None,
        );
        store
            .put("local", "session", &leaked_api_sess.id, &leaked_api_sess)
            .unwrap();

        let usage_before = store.usage_record().unwrap();
        assert_eq!(usage_before.completed, 3);
        assert_eq!(
            usage_before.input_chars,
            3 * "hello world prompt".len() as u64
        );
        assert_eq!(
            usage_before.output_chars,
            3 * "assistant answer text".len() as u64
        );
        assert_eq!(usage_before.input_tokens, Some(300));
        assert_eq!(usage_before.output_tokens, Some(120));

        // Dry run preview matches real prune exactly without mutating DB.
        let dry = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: true,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(dry.pruned_provider_runs, 1);
        assert_eq!(dry.compacted_provider_runs, 1);
        assert_eq!(dry.pruned_provider_sessions, 1);
        assert_eq!(dry.compacted_provider_sessions, 2);
        assert_eq!(dry.eligible_artifacts, 2);
        assert_eq!(
            dry.reclaimable_bytes,
            (b"old-run-bytes".len() + b"old-sess-bytes".len()) as u64
        );
        assert!(store.get::<Run>("local", "run", "run_old").is_ok());

        // Real prune applies compaction + deletion + unblocked artifact GC.
        let cleaned = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(cleaned.pruned_provider_runs, 1);
        assert_eq!(cleaned.compacted_provider_runs, 1);
        assert_eq!(cleaned.pruned_provider_sessions, 1);
        assert_eq!(cleaned.compacted_provider_sessions, 2);
        assert_eq!(cleaned.eligible_artifacts, 2);
        assert_eq!(cleaned.reclaimed_bytes, dry.reclaimable_bytes);

        // Verify runs state.
        assert!(store.get::<Run>("local", "run", "run_old").is_err());
        {
            let conn = store.conn.lock().unwrap();
            let idem_left: i64 = conn
                .query_row(
                    "SELECT count(*) FROM idempotency WHERE run_id='run_old'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idem_left, 0);
        }
        let mid_after: Run = store.get("local", "run", "run_mid").unwrap();
        assert!(mid_after.request.messages.is_empty());
        assert!(mid_after.request.tools.is_empty());
        assert!(mid_after.result.as_ref().unwrap().text.is_empty());
        assert_eq!(
            mid_after
                .result
                .as_ref()
                .unwrap()
                .usage
                .as_ref()
                .unwrap()
                .input_tokens,
            100
        );
        let fresh_after: Run = store.get("local", "run", "run_fresh").unwrap();
        assert_eq!(fresh_after.request.messages.len(), 1);
        assert_eq!(fresh_after.request.tools.len(), 1);
        assert_eq!(
            fresh_after.result.as_ref().unwrap().text,
            "assistant answer text"
        );

        // Verify run_stats / usage aggregates are 100% preserved across both compaction and deletion.
        let usage_after = store.usage_record().unwrap();
        assert_eq!(usage_after.completed, usage_before.completed);
        assert_eq!(usage_after.input_chars, usage_before.input_chars);
        assert_eq!(usage_after.output_chars, usage_before.output_chars);
        assert_eq!(usage_after.input_tokens, usage_before.input_tokens);
        assert_eq!(usage_after.output_tokens, usage_before.output_tokens);
        assert_eq!(usage_after.cached_tokens, usage_before.cached_tokens);
        assert_eq!(usage_after.reasoning_tokens, usage_before.reasoning_tokens);

        // Verify sessions state.
        assert!(store
            .get::<Session>("local", "session", "sess_old_api")
            .is_err());
        assert!(store
            .get::<RemoteTurnRef>("sess_old_api", "remote", "turn")
            .is_err());
        let kept_after: Session = store.get("local", "session", "sess_kept_web").unwrap();
        assert_eq!(kept_after.history.len(), 1);
        let old_web_after: Session = store
            .get("local", "session", "sess_old_closed_web")
            .unwrap();
        assert!(old_web_after.history.is_empty());
        assert!(old_web_after.can_reopen_closed());
        assert!(old_web_after.can_reopen_saved_web_chat());
        let leaked_after: Session = store.get("local", "session", "sess_leaked_api").unwrap();
        assert!(leaked_after.history.is_empty());

        // Verify artifacts: old_run_art & old_sess_art freed, kept_sess_art preserved.
        assert!(store.artifact_path("default", &old_run_art.id).is_err());
        assert!(store.artifact_path("default", &old_sess_art.id).is_err());
        assert!(store.artifact_path("default", &kept_sess_art.id).is_ok());

        // Second prune is idempotent.
        let second = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(second.pruned_provider_runs, 0);
        assert_eq!(second.compacted_provider_runs, 0);
        assert_eq!(second.pruned_provider_sessions, 0);
        assert_eq!(second.compacted_provider_sessions, 0);

        // Explicit account deletion still wipes run_stats for that account.
        store.delete_account_state("deepseek").unwrap();
        assert_eq!(store.usage_record().unwrap().completed, 0);
    }

    #[test]
    fn busy_protects_ready_sessions_and_remote_ref_matches_turn_id_only() {
        use crate::rpc::pb;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let now = now_ms();
        let old_ts = now - 10 * 86_400_000;
        let mid_ts = now - 2 * 86_400_000;

        let make_session = |id: &str,
                            transport: ProviderTransport,
                            mode: SessionMode,
                            state: SessionState,
                            last_used: i64| Session {
            id: id.into(),
            provider: "deepseek".into(),
            account_id: "deepseek".into(),
            mode,
            target_id: None,
            remote_url: None,
            remote_session_id: None,
            history: vec![Message::user("in-flight context")],
            state,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used,
            reuse_scope: None,
            transport,
        };

        // Ready sessions (old temp & mid API) must be shielded while busy == true.
        let ready_temp = make_session(
            "sess_ready_temp",
            ProviderTransport::Web,
            SessionMode::Temporary,
            SessionState::Ready,
            old_ts,
        );
        let ready_api = make_session(
            "sess_ready_api",
            ProviderTransport::Api,
            SessionMode::Chat,
            SessionState::Ready,
            mid_ts,
        );
        let closed_api = make_session(
            "sess_closed_api",
            ProviderTransport::Api,
            SessionMode::Temporary,
            SessionState::Closed,
            old_ts,
        );
        for s in [&ready_temp, &ready_api, &closed_api] {
            store.put("local", "session", &s.id, s).unwrap();
        }

        // Start an active Core run so busy == true.
        let core_ses = store
            .create_session(
                pb::CreateSessionRequest {
                    workspace_id: crate::core::model::PERSONAL_WORKSPACE_ID.into(),
                    title: Some("Active".into()),
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        let active_run = store
            .create_run(&core_ses.id, "user_input", &pb::InputOrigin::default())
            .unwrap();

        let busy_stats = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert!(busy_stats.busy);
        assert_eq!(busy_stats.pruned_provider_sessions, 1);
        assert_eq!(busy_stats.compacted_provider_sessions, 0);
        // Closed expired session was pruned, while Ready sessions remain intact with history.
        assert!(store
            .get::<Session>("local", "session", "sess_closed_api")
            .is_err());
        assert_eq!(
            store
                .get::<Session>("local", "session", "sess_ready_temp")
                .unwrap()
                .history
                .len(),
            1
        );
        assert_eq!(
            store
                .get::<Session>("local", "session", "sess_ready_api")
                .unwrap()
                .history
                .len(),
            1
        );

        // Attach two remote objects under sess_ready_temp's scope: id='turn' and id='other'.
        let turn_art = artifact(&store, "turn.png", b"turn-bytes", old_ts);
        let other_art = artifact(&store, "other.png", b"other-bytes", old_ts);
        store
            .put(
                "sess_ready_temp",
                "remote",
                "turn",
                &json!({"artifact": turn_art.id}),
            )
            .unwrap();
        store
            .put(
                "sess_ready_temp",
                "remote",
                "other",
                &json!({"artifact": other_art.id}),
            )
            .unwrap();

        // Finish active run -> busy == false: leaked Ready sessions are now reclaimed,
        // `remote/turn` and its artifact are freed, while `remote/other` and its artifact stay intact.
        store
            .finish_run(
                &active_run.id,
                "completed",
                crate::core::store::RunFinish {
                    elapsed_ms: 10,
                    ..Default::default()
                },
            )
            .unwrap();
        let idle_stats = store
            .cache_at(
                Options {
                    days: 7,
                    prune: true,
                    dry_run: false,
                },
                now,
                None,
            )
            .unwrap()
            .unwrap();
        assert!(!idle_stats.busy);
        assert_eq!(idle_stats.pruned_provider_sessions, 1);
        assert_eq!(idle_stats.compacted_provider_sessions, 1);
        assert_eq!(idle_stats.eligible_artifacts, 1);
        assert!(store
            .get::<Session>("local", "session", "sess_ready_temp")
            .is_err());
        assert!(store
            .get::<Session>("local", "session", "sess_ready_api")
            .unwrap()
            .history
            .is_empty());
        assert!(store
            .get::<serde_json::Value>("sess_ready_temp", "remote", "turn")
            .is_err());
        assert!(store
            .get::<serde_json::Value>("sess_ready_temp", "remote", "other")
            .is_ok());
        assert!(store.artifact_path("default", &turn_art.id).is_err());
        assert!(store.artifact_path("default", &other_art.id).is_ok());
    }
}
