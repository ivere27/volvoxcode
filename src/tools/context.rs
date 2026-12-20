//! Tool execution context: workspace boundary, sandbox policy, cancellation,
//! streaming output, read deduplication cache, changed-file tracking, and per-run typed state.
//!
//! `ToolContext` intentionally contains ZERO tool-specific callbacks or flags.
//! Tools that require external services (browser runtime, subagent runner, SQLite store,
//! interaction gate) accept those dependencies via their own constructors.

use std::any::{Any, TypeId};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::agent::cancel::CancelToken;
use crate::agent::events::{OutputStream, DEFAULT_SHELL_TIMEOUT_SECS};
use crate::agent::process::BackgroundProcesses;
use crate::agent::sandbox::{
    ExecutionPolicy, LivePolicy, PathAccessMode, PathAccessVerdict, WorkspaceJail,
};

use super::contract::ToolError;

/// Incremental live-output callback for streaming tools (e.g., `run_shell`).
pub type ToolOutputFn = Arc<dyn Fn(OutputStream, &str) + Send + Sync>;

type ReadCache = Arc<Mutex<BTreeMap<(PathBuf, usize, usize), String>>>;

/// Per-run type-indexed state bag shared across shallow clones of [`ToolContext`].
///
/// Created fresh at the start of each `CodingAgent::run()`, allowing stateful protocols
/// (such as `browser_control`'s per-run `help` handshake) to stay private to their own
/// tool module instead of leaking fields into `ToolContext` or `engine.rs`.
#[derive(Clone, Default)]
pub struct RunState {
    entries: Arc<Mutex<HashMap<TypeId, Box<dyn Any + Send>>>>,
}

impl RunState {
    pub fn get_cloned<T: Clone + Send + 'static>(&self) -> Option<T> {
        let guard = self.entries.lock().ok()?;
        guard
            .get(&TypeId::of::<T>())
            .and_then(|b| b.downcast_ref::<T>())
            .cloned()
    }

    pub fn set<T: Send + 'static>(&self, value: T) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.insert(TypeId::of::<T>(), Box::new(value));
        }
    }

    pub fn with_mut<T: Default + Send + 'static, R>(&self, f: impl FnOnce(&mut T) -> R) -> R {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::new(T::default()));
        let typed = entry
            .downcast_mut::<T>()
            .expect("RunState type mismatch for TypeId");
        f(typed)
    }
}

/// Cross-cutting execution environment passed to every [`super::Tool::execute`] call.
pub struct ToolContext {
    pub environment: Option<BTreeMap<String, String>>,
    pub workspace_root: PathBuf,
    pub shell_timeout: Duration,
    /// Triggered when the surrounding agent run is cancelled; long tools must honour it.
    pub cancel: CancelToken,
    /// Processes started by `start_process` (killed when the last reference is dropped).
    pub background: Arc<BackgroundProcesses>,
    /// Optional live stdout/stderr streaming callback for long-running tools.
    pub on_output: Option<ToolOutputFn>,
    /// Whether `read_file` should elide repeated reads of unchanged file ranges in persistent sessions.
    pub dedup_reads: bool,
    /// Single live policy view driving `WorkspaceJail`, OS sandbox, pack gates, and network checks.
    pub policy: LivePolicy,
    /// Daemon home directory (`<VOLVOXCODE_HOME>`) masked from agent reads except worktree/tmp carve-outs.
    pub volvoxcode_home: Option<PathBuf>,
    /// Per-session writable temp directory (`<VOLVOXCODE_HOME>/tmp/<session_id>`).
    pub session_tmp_dir: Option<PathBuf>,
    /// Optional host network proxy UDS path (Linux `bwrap` relay).
    pub proxy_uds_path: Option<PathBuf>,
    /// Optional host network proxy loopback TCP port (macOS Seatbelt / Windows).
    pub proxy_tcp_port: Option<u16>,
    /// Lazy-startable proxy handle for live `shell_mode` transitions to `Allowlist`/`AllowPublic`.
    pub live_proxy: Option<crate::agent::sandbox::LiveNetworkProxy>,
    /// Canonical call ID of the currently executing tool invocation (e.g. `s1_c0`), injected by
    /// `ToolRegistry` so tools like `spawn_agent` can bind progress events 1:1 to their parent card.
    pub call_id: Option<String>,
    /// Optional workspace-relative path prefixes restricting where file-editing tools may write
    /// (used by scoped `edit` subagents).
    pub write_scope: Option<Vec<PathBuf>>,
    read_cache: ReadCache,
    changed_files: Arc<Mutex<BTreeSet<String>>>,
    run_state: RunState,
}

impl ToolContext {
    pub fn new(workspace_root: PathBuf) -> Self {
        Self {
            environment: None,
            workspace_root,
            shell_timeout: Duration::from_secs(DEFAULT_SHELL_TIMEOUT_SECS),
            cancel: CancelToken::new(),
            background: Arc::default(),
            on_output: None,
            dedup_reads: false,
            policy: LivePolicy::new(ExecutionPolicy::default_coding()),
            volvoxcode_home: None,
            session_tmp_dir: None,
            proxy_uds_path: None,
            proxy_tcp_port: None,
            live_proxy: None,
            call_id: None,
            write_scope: None,
            read_cache: Arc::new(Mutex::new(BTreeMap::new())),
            changed_files: Arc::new(Mutex::new(BTreeSet::new())),
            run_state: RunState::default(),
        }
    }

    /// O(1) shallow clone sharing mutable per-run state (`read_cache`, `changed_files`,
    /// `run_state`, `background`, `cancel`, `policy`) with a call-scoped stream callback.
    pub fn with_output_callback(&self, cb: ToolOutputFn) -> Self {
        self.with_call_context(self.call_id.clone(), cb)
    }

    /// O(1) shallow clone with an explicit `call_id` (preserving current output callback).
    pub fn with_call_id(&self, call_id: Option<String>) -> Self {
        Self {
            environment: self.environment.clone(),
            workspace_root: self.workspace_root.clone(),
            shell_timeout: self.shell_timeout,
            cancel: self.cancel.clone(),
            background: Arc::clone(&self.background),
            on_output: self.on_output.clone(),
            dedup_reads: self.dedup_reads,
            policy: self.policy.clone(),
            volvoxcode_home: self.volvoxcode_home.clone(),
            session_tmp_dir: self.session_tmp_dir.clone(),
            proxy_uds_path: self.proxy_uds_path.clone(),
            proxy_tcp_port: self.proxy_tcp_port,
            live_proxy: self.live_proxy.clone(),
            call_id,
            write_scope: self.write_scope.clone(),
            read_cache: Arc::clone(&self.read_cache),
            changed_files: Arc::clone(&self.changed_files),
            run_state: self.run_state.clone(),
        }
    }

    /// O(1) shallow clone with both a call-scoped `call_id` and stream output callback.
    pub fn with_call_context(&self, call_id: Option<String>, cb: ToolOutputFn) -> Self {
        Self {
            environment: self.environment.clone(),
            workspace_root: self.workspace_root.clone(),
            shell_timeout: self.shell_timeout,
            cancel: self.cancel.clone(),
            background: Arc::clone(&self.background),
            on_output: Some(cb),
            dedup_reads: self.dedup_reads,
            policy: self.policy.clone(),
            volvoxcode_home: self.volvoxcode_home.clone(),
            session_tmp_dir: self.session_tmp_dir.clone(),
            proxy_uds_path: self.proxy_uds_path.clone(),
            proxy_tcp_port: self.proxy_tcp_port,
            live_proxy: self.live_proxy.clone(),
            call_id,
            write_scope: self.write_scope.clone(),
            read_cache: Arc::clone(&self.read_cache),
            changed_files: Arc::clone(&self.changed_files),
            run_state: self.run_state.clone(),
        }
    }

    /// Per-run typed state bag shared across all tool invocations within one agent run.
    pub fn run_state(&self) -> &RunState {
        &self.run_state
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn check_cancelled(&self) -> Result<(), ToolError> {
        if self.cancel.is_cancelled() {
            Err(ToolError::cancelled("cancelled"))
        } else {
            Ok(())
        }
    }

    pub fn emit_output(&self, stream: OutputStream, text: &str) {
        if let Some(cb) = &self.on_output {
            cb(stream, text);
        }
    }

    /// Resolve the host network proxy endpoints for `policy`, lazily starting
    /// `live_proxy` when a mid-turn policy update enabled `Allowlist` or `AllowPublic`
    /// for `shell_mode` on a run that started without a proxy.
    pub fn resolve_proxy(&self, policy: &ExecutionPolicy) -> (Option<PathBuf>, Option<u16>) {
        if !policy.is_yolo()
            && matches!(
                policy.sandbox.network.shell_mode,
                crate::agent::sandbox::NetworkMode::Allowlist
                    | crate::agent::sandbox::NetworkMode::AllowPublic
            )
        {
            if self.proxy_uds_path.is_some() || self.proxy_tcp_port.is_some() {
                return (self.proxy_uds_path.clone(), self.proxy_tcp_port);
            }
            if let Some(live) = &self.live_proxy {
                return live.ensure_started();
            }
        }
        (None, None)
    }

    pub fn jail(&self) -> Result<WorkspaceJail, ToolError> {
        WorkspaceJail::new(
            &self.workspace_root,
            self.policy.clone(),
            self.volvoxcode_home.clone(),
            self.session_tmp_dir.clone(),
        )
        .map(|j| j.with_write_scope(self.write_scope.clone()))
        .map_err(ToolError::exec)
    }

    pub fn canon_root(&self) -> PathBuf {
        fs::canonicalize(&self.workspace_root).unwrap_or_else(|_| self.workspace_root.clone())
    }

    /// Resolve `raw_path` (relative or absolute) through [`WorkspaceJail`] for read/directory access.
    pub fn resolve_workspace_path(&self, raw_path: &str) -> Result<PathBuf, ToolError> {
        let jail = self.jail()?;
        match jail.authorize_path(raw_path, PathAccessMode::Read) {
            PathAccessVerdict::Allowed(p) => Ok(p),
            PathAccessVerdict::DeniedHard { reason } => Err(ToolError::denied(reason)),
            PathAccessVerdict::NeedsEscalation {
                target_resource,
                reason,
                ..
            } => Err(ToolError::denied(format!(
                "escalation required for '{target_resource}': {reason}"
            ))),
        }
    }

    pub fn rel_to_root(&self, path: &Path) -> String {
        path.strip_prefix(self.canon_root())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    /// Invalidate any cached `read_file` ranges for `path` so a follow-up read returns fresh lines.
    pub fn invalidate_read_cache(&self, path: &Path) {
        let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if let Ok(mut cache) = self.read_cache.lock() {
            cache.retain(|(cached_path, _, _), _| cached_path != path && cached_path != &canon);
        }
    }

    /// Record a workspace file mutation and invalidate any cached reads of that file.
    pub fn record_change(&self, path: &Path) {
        let rel = self.rel_to_root(path);
        if let Ok(mut set) = self.changed_files.lock() {
            set.insert(rel);
        }
        self.invalidate_read_cache(path);
    }

    /// Record relative file paths changed by a delegated subagent and invalidate matching read cache entries.
    pub fn record_relative_changes(&self, rel_paths: &[String]) {
        let canon = self.canon_root();
        let mut invalidated_abs = Vec::new();
        if let Ok(mut set) = self.changed_files.lock() {
            for rel in rel_paths {
                let trimmed = rel.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_owned());
                    let joined = canon.join(trimmed);
                    invalidated_abs.push(fs::canonicalize(&joined).unwrap_or(joined));
                }
            }
        }
        if !invalidated_abs.is_empty() {
            if let Ok(mut cache) = self.read_cache.lock() {
                cache.retain(|(cached_path, _, _), _| {
                    !invalidated_abs.iter().any(|p| p == cached_path)
                });
            }
        }
    }

    /// Check whether `(path, start, end)` was previously read with identical content hash.
    /// Returns `true` if unchanged (hit); otherwise stores the new hash and returns `false`.
    pub fn check_and_update_read_cache(
        &self,
        path: PathBuf,
        start: usize,
        end: usize,
        hash: String,
    ) -> bool {
        let key = (path, start, end);
        if let Ok(mut cache) = self.read_cache.lock() {
            if cache.get(&key).is_some_and(|prev| prev == &hash) {
                return true;
            }
            cache.insert(key, hash);
        }
        false
    }

    /// Workspace-relative files touched by mutating tools or subagents so far (sorted).
    pub fn changed_files(&self) -> Vec<String> {
        self.changed_files
            .lock()
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }
}
