//! Unified browser tab pool and declarative session lease manager.
//!
//! Each web account uses a 2-tier tab pool in Chrome managed by a single `TabPool` instance
//! owned by `Service` and shared with `ProviderBackend`:
//! - `Master` (`RolePolicy { warm_standby: 1, hard_cap: None }`):
//!   persistent project conversation tabs (`SessionMode::Chat`). Expands dynamically to protect
//!   every live TUI (`ClientLease`) and active turn (`ActiveTurn`), then reaps idle tabs past
//!   their grace window down to `keep_total = max(pinned_or_grace, warm_standby)`.
//! - `Worker` (`RolePolicy { warm_standby: worker_tabs, hard_cap: Some(worker_tabs) }`):
//!   shared by concurrent multi-agent `TempChat` runs (`SessionMode::Temporary`) and high-priority
//!   system tasks (`/model refresh`, `/usage`, web history enumeration, and conversation deletion).
//!   If all `Worker` slots are actively held, opens a temporary overflow tab and closes it
//!   immediately upon release once `total_worker_tabs > warm_standby`.
//!
//! External web fetches (`browser_fetch`) and `browser_control` tabs are excluded from this pool.

use crate::{
    browser_host::{self as browser, TargetInfo},
    cdp::CdpClient,
    domain::{now_ms, Account, Result, ServiceError, Session, SessionMode, SessionState},
    gemini,
    provider::AccountRoute,
    service::Service,
    store::Store,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

static WORKER_TABS_OVERRIDE: AtomicUsize = AtomicUsize::new(0);

pub type LeaseId = u64;

/// Grace period when a live `HoldProviderSessions` stream removes a session from its snapshot
/// (e.g. `/exit`, `/new`, `/resume` switch), or for unleased one-shot CLI/API sessions.
pub const GRACEFUL_RELEASE_GRACE: Duration = Duration::from_secs(30);

/// Grace period when a `HoldProviderSessions` stream drops abruptly (network outage, daemon crash),
/// and minimum startup grace before reaping unleased tabs after server restart.
pub const DISCONNECT_GRACE: Duration = Duration::from_secs(120);

/// Background reaper tick interval.
pub const REAPER_INTERVAL: Duration = Duration::from_secs(30);

/// Minimum cooldown between preventive `Page.reload` operations on the same Chrome tab.
pub const RELOAD_COOLDOWN: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabHealthSnapshot {
    pub js_heap_used_bytes: u64,
    pub js_event_listeners: u64,
    pub probe_rtt_ms: u64,
    pub frozen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabHealthReason {
    Heap,
    Listeners,
    SlowProbe,
    Frozen,
}

impl TabHealthReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Heap => "heap",
            Self::Listeners => "listeners",
            Self::SlowProbe => "slow_probe",
            Self::Frozen => "frozen",
        }
    }
}

pub struct TabHealthPolicy;

impl TabHealthPolicy {
    pub const MAX_JS_HEAP_BYTES: u64 = 700 * 1024 * 1024;
    pub const MAX_JS_EVENT_LISTENERS: u64 = 4_000;
    pub const MAX_PROBE_RTT_MS: u64 = 1_500;
    pub const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

    pub fn needs_reload(snap: &TabHealthSnapshot) -> Option<TabHealthReason> {
        if snap.frozen {
            return Some(TabHealthReason::Frozen);
        }
        if snap.js_heap_used_bytes > Self::MAX_JS_HEAP_BYTES {
            return Some(TabHealthReason::Heap);
        }
        if snap.js_event_listeners > Self::MAX_JS_EVENT_LISTENERS {
            return Some(TabHealthReason::Listeners);
        }
        if snap.probe_rtt_ms > Self::MAX_PROBE_RTT_MS {
            return Some(TabHealthReason::SlowProbe);
        }
        None
    }
}

pub(crate) fn is_cdp_disconnect_or_timeout(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("cdp connection invalidated")
        || lower.contains("deadline exceeded")
        || lower.contains("timed out")
        || lower.contains("target closed")
        || lower.contains("connection closed")
        || lower.contains("session closed")
        || lower.contains("socket closed")
}

pub(crate) fn is_recoverable_pre_submit_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    if lower.contains("cancel") || lower.contains("verification") || lower.contains("signed out") {
        return false;
    }
    lower.contains("empty model menu") || is_cdp_disconnect_or_timeout(msg)
}

/// Read-only CDP health probe using `Performance.getMetrics` + lightweight `Runtime.evaluate` RTT.
/// Never mutates page JS, DOM, or prototypes.
pub(crate) fn read_tab_health_cdp(cdp: &mut CdpClient) -> TabHealthSnapshot {
    let mut snap = TabHealthSnapshot::default();
    let _ = cdp.call("Performance.enable", json!({}));
    match cdp.call("Performance.getMetrics", json!({})) {
        Ok(val) => {
            if let Some(metrics) = val["metrics"].as_array() {
                for m in metrics {
                    let name = m["name"].as_str().unwrap_or("");
                    let value = m["value"].as_f64().unwrap_or(0.0).max(0.0) as u64;
                    match name {
                        "JSHeapUsedSize" => snap.js_heap_used_bytes = value,
                        "JSEventListeners" => snap.js_event_listeners = value,
                        _ => {}
                    }
                }
            }
        }
        Err(err) => {
            if is_cdp_disconnect_or_timeout(&err) {
                snap.frozen = true;
                return snap;
            }
        }
    }
    let start = Instant::now();
    match cdp.call(
        "Runtime.evaluate",
        json!({"expression": "1", "returnByValue": true}),
    ) {
        Ok(_) => {
            snap.probe_rtt_ms = start.elapsed().as_millis() as u64;
        }
        Err(err) => {
            if is_cdp_disconnect_or_timeout(&err) {
                snap.frozen = true;
            }
        }
    }
    snap
}

/// Probe a live Chrome target for JS heap/listener leaks or main-thread freezing.
/// Returns `None` if a WebSocket connection could not be established (e.g. target closed or mock server).
pub(crate) fn probe_target_health(port: u16, target: &TargetInfo) -> Option<TabHealthSnapshot> {
    let ws_path = browser::ws_path_from_url(&target.ws_url).ok()?;
    let mut cdp = CdpClient::connect(port, &ws_path).ok()?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + TabHealthPolicy::PROBE_TIMEOUT,
    );
    Some(read_tab_health_cdp(&mut cdp))
}

pub(crate) fn reload_target_cdp(port: u16, target: &TargetInfo) -> std::result::Result<(), String> {
    let ws_path = browser::ws_path_from_url(&target.ws_url)?;
    let mut cdp = CdpClient::connect(port, &ws_path)?;
    cdp.set_control(
        crate::agent::CancelToken::new(),
        Instant::now() + Duration::from_secs(5),
    );
    cdp.call("Page.reload", json!({})).map(|_| ())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TabRole {
    Master,
    #[serde(alias = "system")]
    Worker,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RolePolicy {
    /// Warm standby tabs retained even after all holds and grace windows expire.
    pub warm_standby: usize,
    /// Optional normal pool cap (`None` = expand dynamically for concurrent holds).
    pub hard_cap: Option<usize>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabPoolConfig {
    /// Number of reusable Worker (TempChat / system) tabs in the pool (default 2, via `--workers N`).
    pub worker_tabs: usize,
}

impl Default for TabPoolConfig {
    fn default() -> Self {
        Self { worker_tabs: 2 }
    }
}

pub fn set_worker_tabs(store: Option<&Store>, worker_tabs: usize) {
    let clamped = worker_tabs.clamp(1, 16);
    WORKER_TABS_OVERRIDE.store(clamped, Ordering::SeqCst);
    if let Some(store) = store {
        let mut cfg = store
            .get::<Value>("local", "runtime", "tab_pool_config")
            .unwrap_or_else(|_| json!({}));
        cfg["worker_tabs"] = json!(clamped);
        let _ = store.put("local", "runtime", "tab_pool_config", &cfg);
    }
}

pub(crate) fn worker_override() -> Option<u32> {
    let value = WORKER_TABS_OVERRIDE.load(Ordering::SeqCst);
    (value > 0).then_some(value as u32)
}

impl TabPoolConfig {
    pub fn load(store: Option<&Store>) -> Self {
        let stored = store.and_then(|s| s.get::<Value>("local", "runtime", "tab_pool_config").ok());
        let stored_workers = stored
            .as_ref()
            .and_then(|v| v["worker_tabs"].as_u64())
            .map(|n| (n as usize).clamp(1, 16));

        let worker_override = WORKER_TABS_OVERRIDE.load(Ordering::SeqCst);
        let worker_tabs = if worker_override > 0 {
            worker_override
        } else {
            stored_workers.unwrap_or(2)
        };
        Self { worker_tabs }
    }

    pub fn policy(&self, role: TabRole) -> RolePolicy {
        match role {
            TabRole::Master => RolePolicy {
                warm_standby: 1,
                hard_cap: None,
            },
            TabRole::Worker => RolePolicy {
                warm_standby: self.worker_tabs,
                hard_cap: Some(self.worker_tabs),
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabSlot {
    pub target_id: String,
    pub role: TabRole,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub last_used: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TabPoolState {
    #[serde(default)]
    pub slots: Vec<TabSlot>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TabPoolStats {
    pub master_tabs_pinned: usize,
    pub master_tabs_idle: usize,
    pub worker_tabs_total: usize,
    pub reaped_total: u64,
    pub reloaded_unhealthy_total: u64,
    pub closed_frozen_total: u64,
}

#[derive(Debug, Clone, Copy)]
struct UnleasedInfo {
    since: Instant,
    grace: Duration,
}

struct TabPoolRuntime {
    started_at: Instant,
    next_lease_id: LeaseId,
    client_leases: HashMap<LeaseId, HashSet<String>>,
    unleased: HashMap<String, UnleasedInfo>,
    system_holds: HashSet<String>,
    last_reload_at: HashMap<String, Instant>,
    reaped_total: u64,
    reloaded_unhealthy_total: u64,
    closed_frozen_total: u64,
}

impl TabPoolRuntime {
    fn new() -> Self {
        Self {
            started_at: Instant::now(),
            next_lease_id: 1,
            client_leases: HashMap::new(),
            unleased: HashMap::new(),
            system_holds: HashSet::new(),
            last_reload_at: HashMap::new(),
            reaped_total: 0,
            reloaded_unhealthy_total: 0,
            closed_frozen_total: 0,
        }
    }

    fn is_leased_anywhere(&self, session_id: &str) -> bool {
        self.client_leases
            .values()
            .any(|set| set.contains(session_id))
    }

    fn all_leased_sessions(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for set in self.client_leases.values() {
            out.extend(set.iter().cloned());
        }
        out
    }
}

#[derive(Debug, Clone)]
struct RuntimeSnapshot {
    started_at: Instant,
    leased_sessions: HashSet<String>,
    unleased: HashMap<String, UnleasedInfo>,
    system_holds: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotStatus {
    /// Held by `ClientLease`, `ActiveTurn`, or `SystemTask`. Must never be closed or stolen.
    Pinned,
    /// Released (or unleased within grace/startup window). Prefer preserving over creating new tabs,
    /// but not closed by Reaper yet.
    Grace,
    /// Owned by a session whose holds and grace window have expired. May be detached and reused
    /// or closed by Reaper.
    Reclaimable,
    /// Unowned warm slot (`session_id.is_none()` and not system-held).
    Idle,
}

/// Unified per-service browser tab pool and session lease manager.
pub struct TabPool {
    runtime: Mutex<TabPoolRuntime>,
    /// Serializes slot table read-modify-write operations without ever holding `runtime` across I/O.
    slot_lock: Mutex<()>,
}

impl Default for TabPool {
    fn default() -> Self {
        Self::new()
    }
}

impl TabPool {
    pub fn new() -> Self {
        Self {
            runtime: Mutex::new(TabPoolRuntime::new()),
            slot_lock: Mutex::new(()),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_started_at(&self, started_at: Instant) {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .started_at = started_at;
    }

    fn runtime_snapshot(&self) -> RuntimeSnapshot {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        RuntimeSnapshot {
            started_at: rt.started_at,
            leased_sessions: rt.all_leased_sessions(),
            unleased: rt.unleased.clone(),
            system_holds: rt.system_holds.clone(),
        }
    }

    /// Register a new client lease stream (`HoldProviderSessions`) and return its unique `LeaseId`.
    pub fn register_client_lease(&self) -> LeaseId {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let id = rt.next_lease_id;
        rt.next_lease_id = rt.next_lease_id.wrapping_add(1).max(1);
        rt.client_leases.insert(id, HashSet::new());
        id
    }

    /// Replace the full session snapshot for `lease_id`.
    /// Sessions removed from this snapshot (and not held by any other lease) enter
    /// `GRACEFUL_RELEASE_GRACE` (30s).
    pub fn update_client_lease(
        &self,
        lease_id: LeaseId,
        session_ids: impl IntoIterator<Item = String>,
    ) {
        self.update_client_lease_at(lease_id, session_ids, Instant::now());
    }

    pub(crate) fn update_client_lease_at(
        &self,
        lease_id: LeaseId,
        session_ids: impl IntoIterator<Item = String>,
        now: Instant,
    ) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let new_set: HashSet<String> = session_ids
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        let prev_set = rt
            .client_leases
            .insert(lease_id, new_set.clone())
            .unwrap_or_default();
        for sid in &new_set {
            rt.unleased.remove(sid);
        }
        for removed in prev_set.difference(&new_set) {
            if !rt.is_leased_anywhere(removed) {
                rt.unleased.insert(
                    removed.clone(),
                    UnleasedInfo {
                        since: now,
                        grace: GRACEFUL_RELEASE_GRACE,
                    },
                );
            }
        }
    }

    /// Drop a client lease stream (e.g. abrupt disconnect or client shutdown).
    /// Sessions no longer held by any other lease enter `DISCONNECT_GRACE` (120s).
    pub fn drop_client_lease(&self, lease_id: LeaseId) {
        self.drop_client_lease_at(lease_id, Instant::now());
    }

    pub(crate) fn drop_client_lease_at(&self, lease_id: LeaseId, now: Instant) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        let Some(prev_set) = rt.client_leases.remove(&lease_id) else {
            return;
        };
        for removed in prev_set {
            if !rt.is_leased_anywhere(&removed) {
                rt.unleased.insert(
                    removed,
                    UnleasedInfo {
                        since: now,
                        grace: DISCONNECT_GRACE,
                    },
                );
            }
        }
    }

    pub fn is_session_leased(&self, session_id: &str) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_leased_anywhere(session_id)
    }

    pub fn leased_session_ids(&self) -> HashSet<String> {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .all_leased_sessions()
    }

    pub fn is_system_held(&self, target_id: &str) -> bool {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_holds
            .contains(target_id)
    }

    fn insert_system_hold(&self, target_id: String) {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_holds
            .insert(target_id);
    }

    fn remove_system_hold(&self, target_id: &str) {
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .system_holds
            .remove(target_id);
    }

    /// Returns `true` if `target_id` is eligible for a preventive `Page.reload` (not within 120s cooldown).
    pub fn can_reload_tab(&self, target_id: &str, now: Instant) -> bool {
        let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.last_reload_at
            .get(target_id)
            .is_none_or(|prev| now.saturating_duration_since(*prev) >= RELOAD_COOLDOWN)
    }

    /// Record a preventive/recovery `Page.reload` on `target_id`.
    pub fn record_tab_reload(&self, target_id: &str, now: Instant) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.last_reload_at.insert(target_id.to_owned(), now);
        rt.reloaded_unhealthy_total = rt.reloaded_unhealthy_total.saturating_add(1);
    }

    pub fn record_frozen_close(&self) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.closed_frozen_total = rt.closed_frozen_total.saturating_add(1);
    }

    fn record_reaped(&self) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.reaped_total = rt.reaped_total.saturating_add(1);
    }

    pub fn stats(&self, store: &Store) -> TabPoolStats {
        let snap = self.runtime_snapshot();
        let (reaped_total, reloaded_unhealthy_total, closed_frozen_total) = {
            let rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
            (
                rt.reaped_total,
                rt.reloaded_unhealthy_total,
                rt.closed_frozen_total,
            )
        };
        let now_inst = Instant::now();
        let now_epoch_ms = now_ms();
        let sessions_by_id: HashMap<String, Session> = store
            .list::<Session>("local", "session")
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();
        let mut stats = TabPoolStats {
            reaped_total,
            reloaded_unhealthy_total,
            closed_frozen_total,
            ..Default::default()
        };
        for account in store
            .list::<Account>("local", "account")
            .unwrap_or_default()
        {
            let state = load_state(store, &account.id);
            for slot in state.slots {
                match slot.role {
                    TabRole::Master => {
                        let sess = slot
                            .session_id
                            .as_deref()
                            .and_then(|sid| sessions_by_id.get(sid));
                        match classify_slot(&slot, sess, &snap, now_inst, now_epoch_ms) {
                            SlotStatus::Pinned | SlotStatus::Grace => {
                                stats.master_tabs_pinned += 1;
                            }
                            SlotStatus::Reclaimable | SlotStatus::Idle => {
                                stats.master_tabs_idle += 1;
                            }
                        }
                    }
                    TabRole::Worker => {
                        stats.worker_tabs_total += 1;
                    }
                }
            }
        }
        stats
    }

    /// Enroll or update a tab used by a system task (`/usage`, `/model refresh`, `/delete`) in the
    /// `Worker` pool. Returns `true` if the tab belongs to the persistent `Worker` pool (and must
    /// NOT be closed on drop), or `false` if all `Worker` slots are currently busy so this tab is
    /// an overflow temporary tab that should be closed immediately on completion.
    pub(crate) fn record_system_tab_id(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        target_id: &str,
    ) -> bool {
        let _slot_guard = self.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
        let config = TabPoolConfig::load(Some(store));
        let effective_port = if port > 0 {
            port
        } else {
            store
                .get::<Account>("local", "account", account_id)
                .ok()
                .and_then(|a| a.browser)
                .map(|b| b.effective_port())
                .unwrap_or(0)
        };
        let mut state = if effective_port > 0 {
            match browser::list_targets(effective_port) {
                Ok(targets) => reconcile(store, account_id, &targets),
                Err(_) => load_state(store, account_id),
            }
        } else {
            load_state(store, account_id)
        };

        if let Some(slot) = state.slots.iter_mut().find(|s| s.target_id == target_id) {
            slot.role = TabRole::Worker;
            slot.last_used = now_ms();
            let _ = save_state(store, account_id, &state);
            return true;
        }

        let worker_count = state
            .slots
            .iter()
            .filter(|s| s.role == TabRole::Worker)
            .count();
        if worker_count < config.worker_tabs {
            state.slots.push(TabSlot {
                target_id: target_id.to_owned(),
                role: TabRole::Worker,
                session_id: None,
                last_used: now_ms(),
            });
            let _ = save_state(store, account_id, &state);
            true
        } else {
            false
        }
    }

    /// Find a reusable non-worker `Master` tab for persistent chat sessions matching a provider matcher.
    #[cfg(test)]
    pub(crate) fn find_reusable_target_for(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        matcher: &TabPoolMatcher<'_>,
    ) -> Option<TargetInfo> {
        let owned = active_session_targets(store)?;
        let busy_system = self.runtime_snapshot().system_holds;
        let worker_tabs = all_worker_tab_ids(store, Some(account_id));
        browser::list_targets(port).ok()?.into_iter().find(|t| {
            t.target_type == "page"
                && !owned.contains(&t.id)
                && !busy_system.contains(&t.id)
                && !worker_tabs.contains(&t.id)
                && (matcher.is_reusable_url)(&t.url)
        })
    }

    /// Preempt an `Idle` `Worker` tab from the pool for high-priority system operations
    /// (`/usage`, history, catalog discovery, chat deletion).
    pub(crate) fn find_system_target_for(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        matcher: &TabPoolMatcher<'_>,
    ) -> Option<TargetInfo> {
        let _slot_guard = self.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.find_system_target_for_locked(store, account_id, port, matcher)
    }

    pub(crate) fn reserve_system_target_for(
        self: &Arc<Self>,
        store: &Store,
        account_id: &str,
        port: u16,
        matcher: &TabPoolMatcher<'_>,
    ) -> Option<(TargetInfo, SystemTabLease)> {
        let _slot_guard = self.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
        let target = self.find_system_target_for_locked(store, account_id, port, matcher)?;
        let lease = SystemTabLease::acquire(Some(self), target.id.clone());
        Some((target, lease))
    }

    fn find_system_target_for_locked(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        matcher: &TabPoolMatcher<'_>,
    ) -> Option<TargetInfo> {
        let config = TabPoolConfig::load(Some(store));
        let mut owned = active_session_targets(store)?;
        owned.extend(self.runtime_snapshot().system_holds);
        let targets = browser::list_targets(port).ok()?;
        let state = reconcile(store, account_id, &targets);

        // 1. Prefer any idle Worker slot in the pool.
        if let Some(slot) = state
            .slots
            .iter()
            .filter(|s| {
                s.role == TabRole::Worker && s.session_id.is_none() && !owned.contains(&s.target_id)
            })
            .min_by_key(|s| s.last_used)
        {
            if let Some(found) = targets
                .iter()
                .find(|t| t.target_type == "page" && t.id == slot.target_id)
            {
                return Some(found.clone());
            }
        }

        // 2. If all configured Worker slots are already allocated (and busy), return None so the
        //    system task opens a temporary overflow tab instead of disturbing active tabs.
        let worker_count = state
            .slots
            .iter()
            .filter(|s| s.role == TabRole::Worker)
            .count();
        if worker_count >= config.worker_tabs {
            return None;
        }

        // 3. Otherwise, adopt an untracked non-conversation page matching this account's route into
        //    the Worker pool.
        let tracked_ids: HashSet<&str> = state.slots.iter().map(|s| s.target_id.as_str()).collect();
        targets.into_iter().find(|t| {
            t.target_type == "page"
                && !tracked_ids.contains(t.id.as_str())
                && !owned.contains(&t.id)
                && !(matcher.is_chat_url)(&t.url)
                && ((matcher.is_reusable_url)(&t.url) || (matcher.is_system_page_url)(&t.url))
        })
    }

    pub(crate) fn find_system_gemini_target_for_route(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        route: &AccountRoute,
    ) -> Option<TargetInfo> {
        gemini_matcher_for(route, |matcher| {
            self.find_system_target_for(store, account_id, port, matcher)
        })
    }

    pub(crate) fn reserve_system_gemini_target_for_route(
        self: &Arc<Self>,
        store: &Store,
        account_id: &str,
        port: u16,
        route: &AccountRoute,
    ) -> Option<(TargetInfo, SystemTabLease)> {
        gemini_matcher_for(route, |matcher| {
            self.reserve_system_target_for(store, account_id, port, matcher)
        })
    }

    /// Acquire or allocate a `Master` (`SessionMode::Chat`) or `Worker` (`SessionMode::Temporary`)
    /// tab from the account's pool. Returns `(TargetInfo, is_reused_existing_tab)`.
    ///
    /// Priority:
    /// 1. `Idle` unowned pooled slot of the exact role.
    /// 2. `Reclaimable` pooled slot of the exact role (grace expired; detaches old session).
    /// 3. Untracked reusable provider page in Chrome.
    /// 4. New tab if `hard_cap` is `None` (`Master`) or `role_count < hard_cap` (`Worker`).
    /// 5. For `Worker` at `hard_cap`: evict LRU non-held slot (even if in `Grace`), or create
    ///    a temporary overflow tab if all `Worker` slots are actively `Pinned`.
    pub(crate) fn acquire_session_tab_for(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        session_id: &str,
        mode: &SessionMode,
        matcher: &TabPoolMatcher<'_>,
    ) -> Result<(TargetInfo, bool)> {
        self.acquire_session_tab_for_at(
            store,
            account_id,
            port,
            session_id,
            mode,
            matcher,
            Instant::now(),
            now_ms(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn acquire_session_tab_for_at(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        session_id: &str,
        mode: &SessionMode,
        matcher: &TabPoolMatcher<'_>,
        now_inst: Instant,
        now_epoch_ms: i64,
    ) -> Result<(TargetInfo, bool)> {
        let _slot_guard = self.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
        let role = match mode {
            SessionMode::Chat => TabRole::Master,
            SessionMode::Temporary => TabRole::Worker,
        };
        let config = TabPoolConfig::load(Some(store));
        let policy = config.policy(role);
        let targets = browser::list_targets(port).map_err(|e| ServiceError::backend(e, false))?;
        let mut state = reconcile(store, account_id, &targets);
        let snap = self.runtime_snapshot();
        let mut owned = active_session_targets(store).unwrap_or_default();
        owned.extend(snap.system_holds.iter().cloned());
        let worker_tabs = all_worker_tab_ids(store, Some(account_id));
        let sessions_by_id: HashMap<String, Session> = store
            .list::<Session>("local", "session")
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();

        let find_reusable_target = |id: &str| -> Option<TargetInfo> {
            targets
                .iter()
                .find(|t| {
                    t.target_type == "page"
                        && t.id == id
                        && (role == TabRole::Worker || !worker_tabs.contains(&t.id))
                        && ((matcher.is_reusable_url)(&t.url)
                            || (role == TabRole::Worker && (matcher.is_system_page_url)(&t.url)))
                })
                .cloned()
        };

        // 1. Prefer an `Idle` (unowned) pooled slot of the exact requested role.
        let idle_candidates = state.slots.iter().enumerate().filter(|(_, s)| {
            s.role == role
                && s.session_id.is_none()
                && !owned.contains(&s.target_id)
                && find_reusable_target(&s.target_id).is_some()
        });
        let chosen_idle = match role {
            TabRole::Master => idle_candidates.max_by_key(|(_, s)| s.last_used),
            TabRole::Worker => idle_candidates.min_by_key(|(_, s)| s.last_used),
        };
        if let Some((slot_idx, _)) = chosen_idle {
            let target = find_reusable_target(&state.slots[slot_idx].target_id).unwrap();
            state.slots[slot_idx].session_id = Some(session_id.to_owned());
            state.slots[slot_idx].last_used = now_epoch_ms;
            let _ = save_state(store, account_id, &state);
            return Ok((target, true));
        }

        // 2. Reuse a `Reclaimable` (grace-expired, unheld) pooled slot of the exact role before
        //    creating a new Chrome tab.
        if let Some(reclaim_idx) = state
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if s.role != role || find_reusable_target(&s.target_id).is_none() {
                    return false;
                }
                let sess = s
                    .session_id
                    .as_deref()
                    .and_then(|sid| sessions_by_id.get(sid));
                classify_slot(s, sess, &snap, now_inst, now_epoch_ms) == SlotStatus::Reclaimable
            })
            .min_by_key(|(_, s)| s.last_used)
            .map(|(idx, _)| idx)
        {
            if let Some(old_sid) = detach_slot_session(store, &mut state.slots[reclaim_idx]) {
                self.runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unleased
                    .remove(&old_sid);
            }
            let target = find_reusable_target(&state.slots[reclaim_idx].target_id).unwrap();
            state.slots[reclaim_idx].session_id = Some(session_id.to_owned());
            state.slots[reclaim_idx].last_used = now_epoch_ms;
            let _ = save_state(store, account_id, &state);
            return Ok((target, true));
        }

        // 3. Adopt an untracked reusable provider page in Chrome matching this account's route.
        let tracked_ids: HashSet<&str> = state.slots.iter().map(|s| s.target_id.as_str()).collect();
        if let Some(untracked) = targets.iter().find(|t| {
            t.target_type == "page"
                && !tracked_ids.contains(t.id.as_str())
                && !owned.contains(&t.id)
                && (role == TabRole::Worker || !worker_tabs.contains(&t.id))
                && (matcher.is_reusable_url)(&t.url)
        }) {
            state.slots.push(TabSlot {
                target_id: untracked.id.clone(),
                role,
                session_id: Some(session_id.to_owned()),
                last_used: now_epoch_ms,
            });
            let _ = save_state(store, account_id, &state);
            return Ok((untracked.clone(), true));
        }

        // 4. Create a new tab if `hard_cap` is None (Master) or below `hard_cap` (Worker).
        let role_count = state.slots.iter().filter(|s| s.role == role).count();
        if policy.hard_cap.is_none_or(|cap| role_count < cap) {
            let created = browser::create_tab(port, matcher.entry_url)
                .map_err(|e| ServiceError::backend(e, false))?;
            state.slots.push(TabSlot {
                target_id: created.id.clone(),
                role,
                session_id: Some(session_id.to_owned()),
                last_used: now_epoch_ms,
            });
            let _ = save_state(store, account_id, &state);
            return Ok((created, false));
        }

        // 5. Role is at `hard_cap` (Worker): evict LRU non-Pinned slot (e.g. in Grace).
        //    Never steal a Pinned slot (ClientLease / ActiveTurn / SystemTask).
        if let Some(evict_idx) = state
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                if s.role != role || find_reusable_target(&s.target_id).is_none() {
                    return false;
                }
                let sess = s
                    .session_id
                    .as_deref()
                    .and_then(|sid| sessions_by_id.get(sid));
                classify_slot(s, sess, &snap, now_inst, now_epoch_ms) != SlotStatus::Pinned
            })
            .min_by_key(|(_, s)| s.last_used)
            .map(|(idx, _)| idx)
        {
            if let Some(old_sid) = detach_slot_session(store, &mut state.slots[evict_idx]) {
                self.runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unleased
                    .remove(&old_sid);
            }
            let target = find_reusable_target(&state.slots[evict_idx].target_id).unwrap();
            state.slots[evict_idx].session_id = Some(session_id.to_owned());
            state.slots[evict_idx].last_used = now_epoch_ms;
            let _ = save_state(store, account_id, &state);
            return Ok((target, true));
        }

        // 6. All Worker slots are actively Pinned: open a temporary overflow tab so the Hold
        //    invariant is never violated. It will be closed on release since total > warm_standby.
        let created = browser::create_tab(port, matcher.entry_url)
            .map_err(|e| ServiceError::backend(e, false))?;
        state.slots.push(TabSlot {
            target_id: created.id.clone(),
            role,
            session_id: Some(session_id.to_owned()),
            last_used: now_epoch_ms,
        });
        let _ = save_state(store, account_id, &state);
        Ok((created, false))
    }

    pub(crate) fn acquire_session_tab_for_route(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        session_id: &str,
        mode: &SessionMode,
        route: &AccountRoute,
    ) -> Result<(TargetInfo, bool)> {
        gemini_matcher_for(route, |matcher| {
            self.acquire_session_tab_for(store, account_id, port, session_id, mode, matcher)
        })
    }

    /// Release a session's tab back to the pool as `Idle`, closing the Chrome tab immediately
    /// if the role currently has more pooled tabs than `policy.warm_standby` (e.g. Worker
    /// overflow or explicitly deleted Master session when multiple Master tabs exist).
    pub(crate) fn release_session_tab_for(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        session: &Session,
        _matcher: &TabPoolMatcher<'_>,
    ) -> Result<()> {
        let Some(target_id) = session.target_id.as_deref() else {
            return Ok(());
        };
        let _slot_guard = self.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
        let config = TabPoolConfig::load(Some(store));
        let targets = browser::list_targets(port).unwrap_or_default();
        let mut state = reconcile(store, account_id, &targets);
        let role = match session.mode {
            SessionMode::Chat => TabRole::Master,
            SessionMode::Temporary => TabRole::Worker,
        };
        let policy = config.policy(role);

        if let Some(slot) = state.slots.iter_mut().find(|s| s.target_id == target_id) {
            slot.role = role;
            slot.session_id = None;
            slot.last_used = now_ms();
        } else if targets
            .iter()
            .any(|t| t.target_type == "page" && t.id == target_id)
        {
            state.slots.push(TabSlot {
                target_id: target_id.to_owned(),
                role,
                session_id: None,
                last_used: now_ms(),
            });
        }

        // Remove any lingering unleased entry for this explicitly released session.
        self.runtime
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .unleased
            .remove(&session.id);

        let system_held = self.is_system_held(target_id);
        let role_tabs_count = state.slots.iter().filter(|s| s.role == role).count();
        if !system_held && role_tabs_count > policy.warm_standby {
            state.slots.retain(|s| s.target_id != target_id);
            let _ = save_state(store, account_id, &state);
            let _ = browser::close_tab(port, target_id);
            return Ok(());
        }

        let _ = save_state(store, account_id, &state);
        Ok(())
    }

    pub(crate) fn release_session_tab_for_route(
        &self,
        store: &Store,
        account_id: &str,
        port: u16,
        session: &Session,
        route: &AccountRoute,
    ) -> Result<()> {
        gemini_matcher_for(route, |matcher| {
            self.release_session_tab_for(store, account_id, port, session, matcher)
        })
    }

    /// Background reaper: detaches grace-expired sessions, closes excess idle tabs above
    /// `keep_total = max(pinned_or_grace, warm_standby)`, and runs the read-only health pass.
    ///
    /// Concurrency & safety (Section 4.4):
    /// 1. Acquires per-account `browser_manager().gate(account_id).try_read_owned()`; skips if busy.
    /// 2. Acquires `service.session_gate(sid).try_acquire_owned()` and double-checks `Session`
    ///    state + `TabPool` holds before detaching/closing.
    /// 3. Never holds `runtime` mutex across CDP HTTP calls and runs all `slot_lock` + CDP I/O
    ///    inside `spawn_blocking` so Tokio worker threads are never blocked.
    pub async fn reap_idle_tabs(self: &Arc<Self>, service: &Service) {
        self.reap_idle_tabs_at(service, Instant::now(), now_ms())
            .await;
    }

    pub(crate) async fn reap_idle_tabs_at(
        self: &Arc<Self>,
        service: &Service,
        now_inst: Instant,
        now_epoch_ms: i64,
    ) {
        let accounts = match service.store.list::<Account>("local", "account") {
            Ok(list) => list,
            Err(_) => return,
        };
        let config = TabPoolConfig::load(Some(&service.store));

        for account in accounts {
            let Some(browser_cfg) = account.browser.clone() else {
                continue;
            };
            let port = browser_cfg.effective_port();
            if port == 0 {
                continue;
            }
            let Ok(_browser_permit) = service.browser_manager().gate(&account.id).try_read_owned()
            else {
                continue;
            };

            let cfg_check = browser_cfg.clone();
            let targets = match tokio::task::spawn_blocking(move || {
                if !browser::is_port_alive(port) {
                    return None;
                }
                if !browser::inspect_running_cdp(port)
                    .is_some_and(|meta| meta.matches_browser(&cfg_check))
                {
                    return None;
                }
                browser::list_targets(port).ok()
            })
            .await
            {
                Ok(Some(t)) => t,
                _ => continue,
            };

            self.reap_account_tabs_at(
                service,
                &account.id,
                port,
                &targets,
                config,
                now_inst,
                now_epoch_ms,
                true,
            )
            .await;
        }
        self.prune_runtime_maps(now_inst);
    }

    fn prune_runtime_maps(&self, now_inst: Instant) {
        let mut rt = self.runtime.lock().unwrap_or_else(|e| e.into_inner());
        rt.last_reload_at
            .retain(|_, ts| now_inst.saturating_duration_since(*ts) < RELOAD_COOLDOWN);
        rt.unleased.retain(|_, info| {
            now_inst.saturating_duration_since(info.since) < info.grace.saturating_mul(2)
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn reap_account_tabs_at(
        self: &Arc<Self>,
        service: &Service,
        account_id: &str,
        port: u16,
        targets: &[TargetInfo],
        config: TabPoolConfig,
        now_inst: Instant,
        now_epoch_ms: i64,
        check_health: bool,
    ) {
        let mut state = {
            let pool = Arc::clone(self);
            let store = service.store.clone();
            let acct = account_id.to_owned();
            let targets_vec = targets.to_vec();
            match tokio::task::spawn_blocking(move || {
                let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                reconcile(&store, &acct, &targets_vec)
            })
            .await
            {
                Ok(s) => s,
                Err(_) => return,
            }
        };
        let snap = self.runtime_snapshot();
        let sessions_by_id: HashMap<String, Session> = service
            .store
            .list::<Session>("local", "session")
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();

        let mut to_close: Vec<(String, TabRole, Option<String>)> = Vec::new();
        let mut detached_pairs: Vec<(String, String)> = Vec::new();

        for role in [TabRole::Master, TabRole::Worker] {
            let policy = config.policy(role);
            let mut pinned_or_grace_count = 0usize;
            let mut reclaimable_indices: Vec<usize> = Vec::new();
            let mut idle_indices: Vec<usize> = Vec::new();
            let mut total_role_tabs = 0usize;

            for (idx, slot) in state.slots.iter().enumerate() {
                if slot.role != role {
                    continue;
                }
                total_role_tabs += 1;
                let sess = slot
                    .session_id
                    .as_deref()
                    .and_then(|sid| sessions_by_id.get(sid));
                match classify_slot(slot, sess, &snap, now_inst, now_epoch_ms) {
                    SlotStatus::Pinned | SlotStatus::Grace => {
                        pinned_or_grace_count += 1;
                    }
                    SlotStatus::Reclaimable => {
                        reclaimable_indices.push(idx);
                    }
                    SlotStatus::Idle => {
                        idle_indices.push(idx);
                    }
                }
            }

            // Detach all Reclaimable slots after acquiring session_gate + double-checking holds.
            let mut detached_for_close: Vec<(usize, Option<String>)> = Vec::new();
            for idx in reclaimable_indices {
                let target_id = state.slots[idx].target_id.clone();
                let Some(sid) = state.slots[idx].session_id.clone() else {
                    idle_indices.push(idx);
                    continue;
                };
                let Ok(_session_permit) = service.session_gate(&sid).try_acquire_owned() else {
                    pinned_or_grace_count += 1;
                    continue;
                };
                let fresh_snap = self.runtime_snapshot();
                let fresh_session = service.store.get::<Session>("local", "session", &sid).ok();
                if classify_slot(
                    &state.slots[idx],
                    fresh_session.as_ref(),
                    &fresh_snap,
                    now_inst,
                    now_epoch_ms,
                ) != SlotStatus::Reclaimable
                {
                    pinned_or_grace_count += 1;
                    continue;
                }
                if let Some(mut sess) = fresh_session {
                    if sess.target_id.as_deref() == Some(target_id.as_str()) {
                        sess.target_id = None;
                        if (sess.mode == SessionMode::Temporary || sess.remote_url.is_none())
                            && sess.state == SessionState::Ready
                        {
                            sess.state = SessionState::Invalidated;
                        }
                        let _ = service.store.put("local", "session", &sess.id, &sess);
                    }
                }
                state.slots[idx].session_id = None;
                detached_pairs.push((target_id, sid.clone()));
                self.runtime
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unleased
                    .remove(&sid);
                detached_for_close.push((idx, Some(sid)));
            }

            let keep_total = pinned_or_grace_count.max(policy.warm_standby);
            let close_count = total_role_tabs.saturating_sub(keep_total);
            if close_count == 0 {
                continue;
            }

            // Build close candidates from idle + newly-detached slots, oldest `last_used` first.
            let mut candidates: Vec<(usize, i64, Option<String>)> = idle_indices
                .into_iter()
                .map(|idx| (idx, state.slots[idx].last_used, None))
                .chain(
                    detached_for_close
                        .into_iter()
                        .map(|(idx, sid)| (idx, state.slots[idx].last_used, sid)),
                )
                .collect();
            candidates.sort_by_key(|(_, last_used, _)| *last_used);

            for (idx, _, detached_sid) in candidates.into_iter().take(close_count) {
                let target_id = state.slots[idx].target_id.clone();
                if self.is_system_held(&target_id) {
                    continue;
                }
                to_close.push((target_id, role, detached_sid));
            }
        }

        // Persist exact detached `(target_id, detached_sid)` pairs and reserve verified
        // close candidates with `SystemTabLease` under `slot_lock` (inside `spawn_blocking`)
        // so no concurrent turn can acquire a tab while `close_tab` is in flight.
        let (verified_close, close_leases) = if !detached_pairs.is_empty() || !to_close.is_empty() {
            let pool = Arc::clone(self);
            let store = service.store.clone();
            let acct = account_id.to_owned();
            let to_close_req = to_close;
            tokio::task::spawn_blocking(move || {
                let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                let mut latest = load_state(&store, &acct);
                let mut dirty = false;
                for (tid, detached_sid) in &detached_pairs {
                    if let Some(slot) = latest.slots.iter_mut().find(|s| s.target_id == *tid) {
                        if slot.session_id.as_deref() == Some(detached_sid.as_str()) {
                            slot.session_id = None;
                            dirty = true;
                        }
                    }
                }
                if dirty {
                    let _ = save_state(&store, &acct, &latest);
                }
                let mut verified = Vec::new();
                let mut leases = Vec::new();
                for (tid, role, detached_sid) in to_close_req {
                    let still_idle = latest
                        .slots
                        .iter()
                        .any(|s| s.target_id == tid && s.session_id.is_none());
                    if still_idle && !pool.is_system_held(&tid) {
                        leases.push(SystemTabLease::acquire(Some(&pool), tid.clone()));
                        verified.push((tid, role, detached_sid));
                    }
                }
                (verified, leases)
            })
            .await
            .unwrap_or_default()
        } else {
            (Vec::new(), Vec::new())
        };

        let mut closed_set = HashSet::new();
        if !verified_close.is_empty() {
            let close_ids: Vec<String> =
                verified_close.iter().map(|(id, _, _)| id.clone()).collect();
            closed_set = tokio::task::spawn_blocking(move || {
                let mut ok_ids = HashSet::new();
                for tid in close_ids {
                    if browser::close_tab(port, &tid).is_ok() {
                        ok_ids.insert(tid);
                    }
                }
                ok_ids
            })
            .await
            .unwrap_or_default();

            if !closed_set.is_empty() {
                let pool = Arc::clone(self);
                let store = service.store.clone();
                let acct = account_id.to_owned();
                let closed_for_save = closed_set.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                    let mut latest = load_state(&store, &acct);
                    latest
                        .slots
                        .retain(|s| !closed_for_save.contains(&s.target_id));
                    let _ = save_state(&store, &acct, &latest);
                })
                .await;
            }
            drop(close_leases);

            for (tid, role, detached_sid) in verified_close {
                if closed_set.contains(&tid) {
                    self.record_reaped();
                    let role_label = match role {
                        TabRole::Master => "master",
                        TabRole::Worker => "worker",
                    };
                    eprintln!(
                        "reaped idle {role_label} tab: {tid} (account={account_id}, detached_session={})",
                        detached_sid.as_deref().unwrap_or("none")
                    );
                }
            }
        } else {
            drop(close_leases);
        }

        if check_health {
            let remaining_targets: Vec<TargetInfo> = targets
                .iter()
                .filter(|t| !closed_set.contains(&t.id))
                .cloned()
                .collect();
            self.reap_unhealthy_tabs_at(
                service,
                account_id,
                port,
                &remaining_targets,
                now_inst,
                now_epoch_ms,
            )
            .await;
        }
        self.prune_runtime_maps(now_inst);
    }

    /// Background health pass: closes unhealthy/frozen `Idle`/`Grace`/`Reclaimable`/`warm_standby`
    /// tabs instead of keeping them warm, and reloads unhealthy `Pinned` `Chat` tabs (or detaches
    /// them for lazy re-hydration if completely frozen). Never touches `ActiveTurn` or `SystemTask`
    /// tabs, and never auto-reloads `SessionMode::Temporary` tabs.
    async fn reap_unhealthy_tabs_at(
        self: &Arc<Self>,
        service: &Service,
        account_id: &str,
        port: u16,
        targets: &[TargetInfo],
        now_inst: Instant,
        now_epoch_ms: i64,
    ) {
        let state = {
            let store = service.store.clone();
            let acct = account_id.to_owned();
            match tokio::task::spawn_blocking(move || load_state(&store, &acct)).await {
                Ok(s) => s,
                Err(_) => return,
            }
        };
        let snap = self.runtime_snapshot();
        let targets_by_id: HashMap<&str, &TargetInfo> =
            targets.iter().map(|t| (t.id.as_str(), t)).collect();
        let sessions_by_id: HashMap<String, Session> = service
            .store
            .list::<Session>("local", "session")
            .unwrap_or_default()
            .into_iter()
            .map(|s| (s.id.clone(), s))
            .collect();

        let mut probe_list: Vec<(TabSlot, TargetInfo)> = Vec::new();
        for slot in &state.slots {
            if snap.system_holds.contains(&slot.target_id) {
                continue;
            }
            let sess = slot
                .session_id
                .as_deref()
                .and_then(|sid| sessions_by_id.get(sid));
            if sess.is_some_and(|s| {
                matches!(s.state, SessionState::Running | SessionState::AwaitingHuman)
            }) {
                continue;
            }
            if let Some(target) = targets_by_id.get(slot.target_id.as_str()) {
                probe_list.push((slot.clone(), (*target).clone()));
            }
        }

        for (slot, target) in probe_list {
            let target_clone = target.clone();
            let health =
                match tokio::task::spawn_blocking(move || probe_target_health(port, &target_clone))
                    .await
                {
                    Ok(Some(h)) => h,
                    _ => continue,
                };
            let Some(reason) = TabHealthPolicy::needs_reload(&health) else {
                continue;
            };
            let is_pinned = slot
                .session_id
                .as_deref()
                .is_some_and(|sid| self.is_session_leased(sid));

            if !is_pinned {
                // Unhealthy warm_standby / Grace / Reclaimable tab: hold session_gate (if owned)
                // and SystemTabLease across the entire verify -> close_tab -> slot removal window.
                let _session_permit = if let Some(sid) = slot.session_id.as_deref() {
                    let Ok(permit) = service.session_gate(sid).try_acquire_owned() else {
                        continue;
                    };
                    Some(permit)
                } else {
                    None
                };

                // Re-verify under slot_lock (in spawn_blocking) and acquire a closing lease.
                let pool = Arc::clone(self);
                let store = service.store.clone();
                let acct = account_id.to_owned();
                let expected_tid = slot.target_id.clone();
                let expected_sid = slot.session_id.clone();
                let is_frozen = health.frozen;
                let close_lease = match tokio::task::spawn_blocking(move || {
                    let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if pool.is_system_held(&expected_tid) {
                        return None;
                    }
                    let latest = load_state(&store, &acct);
                    let cur = latest.slots.iter().find(|s| s.target_id == expected_tid)?;
                    if cur.session_id != expected_sid {
                        return None;
                    }
                    if let Some(sid) = expected_sid.as_deref() {
                        if pool.is_session_leased(sid) {
                            return None;
                        }
                        if let Ok(mut s) = store.get::<Session>("local", "session", sid) {
                            if matches!(
                                s.state,
                                SessionState::Running | SessionState::AwaitingHuman
                            ) {
                                return None;
                            }
                            // Protect Temporary sessions during Grace (e.g. DISCONNECT_GRACE)
                            // unless the tab is completely frozen, so brief network outages do
                            // not destroy in-memory /temp conversation history.
                            if s.mode == SessionMode::Temporary && !is_frozen {
                                let fresh_snap = pool.runtime_snapshot();
                                if classify_slot(cur, Some(&s), &fresh_snap, now_inst, now_epoch_ms)
                                    == SlotStatus::Grace
                                {
                                    return None;
                                }
                            }
                            if s.target_id.as_deref() == Some(expected_tid.as_str()) {
                                s.target_id = None;
                                if (s.mode == SessionMode::Temporary || s.remote_url.is_none())
                                    && s.state == SessionState::Ready
                                {
                                    s.state = SessionState::Invalidated;
                                }
                                let _ = store.put("local", "session", &s.id, &s);
                            }
                        }
                    }
                    Some(SystemTabLease::acquire(Some(&pool), expected_tid))
                })
                .await
                {
                    Ok(Some(lease)) => lease,
                    _ => continue,
                };

                let tid = slot.target_id.clone();
                let closed = tokio::task::spawn_blocking(move || browser::close_tab(port, &tid))
                    .await
                    .is_ok_and(|r| r.is_ok());
                if closed {
                    let pool = Arc::clone(self);
                    let store = service.store.clone();
                    let acct = account_id.to_owned();
                    let rm_tid = slot.target_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut latest = load_state(&store, &acct);
                        latest.slots.retain(|s| s.target_id != rm_tid);
                        let _ = save_state(&store, &acct, &latest);
                    })
                    .await;
                    self.record_frozen_close();
                    eprintln!(
                        "closed unhealthy idle tab: {} (account={account_id}, reason={}, heap_mb={}, listeners={})",
                        slot.target_id,
                        reason.as_str(),
                        health.js_heap_used_bytes / (1024 * 1024),
                        health.js_event_listeners
                    );
                }
                drop(close_lease);
                drop(_session_permit);
                continue;
            }

            // Pinned tab: never auto-reload Temporary tabs; only invalidate+close if completely frozen.
            let Some(sid) = slot.session_id.as_deref() else {
                continue;
            };
            let Ok(_permit) = service.session_gate(sid).try_acquire_owned() else {
                continue;
            };
            if self.is_system_held(&slot.target_id) {
                continue;
            }
            let Ok(mut fresh_sess) = service.store.get::<Session>("local", "session", sid) else {
                continue;
            };
            if matches!(
                fresh_sess.state,
                SessionState::Running | SessionState::AwaitingHuman
            ) || fresh_sess.target_id.as_deref() != Some(slot.target_id.as_str())
            {
                continue;
            }
            if fresh_sess.mode == SessionMode::Temporary {
                if health.frozen {
                    let _close_lease = SystemTabLease::acquire(Some(self), slot.target_id.clone());
                    fresh_sess.target_id = None;
                    if fresh_sess.state == SessionState::Ready {
                        fresh_sess.state = SessionState::Invalidated;
                    }
                    let _ = service
                        .store
                        .put("local", "session", &fresh_sess.id, &fresh_sess);
                    let tid = slot.target_id.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || browser::close_tab(port, &tid)).await;
                    let pool = Arc::clone(self);
                    let store = service.store.clone();
                    let acct = account_id.to_owned();
                    let rm_tid = slot.target_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut latest = load_state(&store, &acct);
                        latest.slots.retain(|s| s.target_id != rm_tid);
                        let _ = save_state(&store, &acct, &latest);
                    })
                    .await;
                    self.record_frozen_close();
                }
                continue;
            }
            if fresh_sess.remote_url.is_none() || fresh_sess.state != SessionState::Ready {
                continue;
            }
            if !health.frozen && !self.can_reload_tab(&slot.target_id, now_inst) {
                continue;
            }
            let reload_res = if health.frozen {
                Err("tab is frozen".to_string())
            } else {
                let target_reload = target.clone();
                tokio::task::spawn_blocking(move || reload_target_cdp(port, &target_reload))
                    .await
                    .unwrap_or_else(|e| Err(e.to_string()))
            };
            match reload_res {
                Ok(()) => {
                    self.record_tab_reload(&slot.target_id, now_inst);
                    eprintln!(
                        "reloaded unhealthy tab: {} (reason={}, heap_mb={}, listeners={})",
                        slot.target_id,
                        reason.as_str(),
                        health.js_heap_used_bytes / (1024 * 1024),
                        health.js_event_listeners
                    );
                }
                Err(_) => {
                    // Frozen or reload failed: close tab and detach target_id for lazy re-hydrate.
                    let _close_lease = SystemTabLease::acquire(Some(self), slot.target_id.clone());
                    fresh_sess.target_id = None;
                    let _ = service
                        .store
                        .put("local", "session", &fresh_sess.id, &fresh_sess);
                    let tid = slot.target_id.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || browser::close_tab(port, &tid)).await;
                    let pool = Arc::clone(self);
                    let store = service.store.clone();
                    let acct = account_id.to_owned();
                    let rm_tid = slot.target_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _slot_guard = pool.slot_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let mut latest = load_state(&store, &acct);
                        latest.slots.retain(|s| s.target_id != rm_tid);
                        let _ = save_state(&store, &acct, &latest);
                    })
                    .await;
                    self.record_frozen_close();
                    eprintln!(
                        "replaced frozen tab: {} -> lazy-rehydrate (account={account_id}, session={})",
                        slot.target_id, fresh_sess.id
                    );
                }
            }
        }
    }
}

fn classify_slot(
    slot: &TabSlot,
    session: Option<&Session>,
    snap: &RuntimeSnapshot,
    now_inst: Instant,
    now_epoch_ms: i64,
) -> SlotStatus {
    // 1. SystemTask hold
    if snap.system_holds.contains(&slot.target_id) {
        return SlotStatus::Pinned;
    }

    // 2. ActiveTurn hold
    if let Some(sess) = session {
        if matches!(
            sess.state,
            SessionState::Running | SessionState::AwaitingHuman
        ) {
            return SlotStatus::Pinned;
        }
    }

    let Some(sid) = slot.session_id.as_deref() else {
        return SlotStatus::Idle;
    };

    // 3. ClientLease hold
    if snap.leased_sessions.contains(sid) {
        return SlotStatus::Pinned;
    }

    // 4. Grace window for previously-leased sessions (Graceful 30s or Disconnect 120s)
    if let Some(info) = snap.unleased.get(sid) {
        return if now_inst.saturating_duration_since(info.since) < info.grace {
            SlotStatus::Grace
        } else {
            SlotStatus::Reclaimable
        };
    }

    // 5. Server Startup Grace (120s lower bound before reaping never-leased existing tabs)
    if now_inst.saturating_duration_since(snap.started_at) < DISCONNECT_GRACE {
        return SlotStatus::Grace;
    }

    // 6. Unleased Fallback (30s since max(session.last_used, slot.last_used))
    let last_activity_ms = session
        .map(|s| s.last_used)
        .unwrap_or(0)
        .max(slot.last_used);
    if now_epoch_ms.saturating_sub(last_activity_ms) < GRACEFUL_RELEASE_GRACE.as_millis() as i64 {
        SlotStatus::Grace
    } else {
        SlotStatus::Reclaimable
    }
}

fn detach_slot_session(store: &Store, slot: &mut TabSlot) -> Option<String> {
    let old_sid = slot.session_id.take()?;
    if let Ok(mut old_session) = store.get::<Session>("local", "session", &old_sid) {
        if old_session.target_id.as_deref() == Some(slot.target_id.as_str()) {
            old_session.target_id = None;
            if (old_session.mode == SessionMode::Temporary || old_session.remote_url.is_none())
                && old_session.state == SessionState::Ready
            {
                old_session.state = SessionState::Invalidated;
            }
            let _ = store.put("local", "session", &old_session.id, &old_session);
        }
    }
    Some(old_sid)
}

pub(crate) struct SystemTabLease {
    target_id: String,
    pool: Option<Arc<TabPool>>,
}

impl SystemTabLease {
    pub(crate) fn acquire(pool: Option<&Arc<TabPool>>, target_id: impl Into<String>) -> Self {
        let target_id = target_id.into();
        let pool = pool.cloned();
        if let Some(p) = &pool {
            p.insert_system_hold(target_id.clone());
        }
        Self { target_id, pool }
    }
}

impl Drop for SystemTabLease {
    fn drop(&mut self) {
        if let Some(p) = &self.pool {
            p.remove_system_hold(&self.target_id);
        }
    }
}

pub(crate) fn all_worker_tab_ids(store: &Store, extra_account: Option<&str>) -> HashSet<String> {
    let mut ids = HashSet::new();
    let mut account_ids: Vec<String> = store
        .list::<Account>("local", "account")
        .unwrap_or_default()
        .into_iter()
        .map(|a| a.id)
        .collect();
    if let Some(extra) = extra_account {
        if !extra.is_empty() && !account_ids.iter().any(|id| id == extra) {
            account_ids.push(extra.to_owned());
        }
    }
    for account_id in account_ids {
        for slot in load_state(store, &account_id).slots {
            if slot.role == TabRole::Worker {
                ids.insert(slot.target_id);
            }
        }
    }
    ids
}

pub(crate) fn load_state(store: &Store, account_id: &str) -> TabPoolState {
    store
        .get::<TabPoolState>(account_id, "runtime", "tab_pool")
        .unwrap_or_default()
}

pub(crate) fn save_state(store: &Store, account_id: &str, state: &TabPoolState) -> Result<()> {
    store.put(account_id, "runtime", "tab_pool", state)
}

fn active_sessions(store: &Store) -> Vec<Session> {
    store
        .list::<Session>("local", "session")
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_inactive())
        .collect()
}

pub(crate) fn active_session_targets(store: &Store) -> Option<HashSet<String>> {
    Some(
        store
            .list::<Session>("local", "session")
            .ok()?
            .into_iter()
            .filter(|s| !s.is_inactive())
            .filter_map(|s| s.target_id)
            .collect(),
    )
}

/// Media recovery may reuse only a live target still owned by this conversation.
/// Closed sessions retain target IDs for history, but their tabs can be recycled.
pub(crate) fn owned_media_target(
    store: &Store,
    session: &Session,
    targets: Vec<TargetInfo>,
) -> Result<Option<TargetInfo>> {
    if session.is_inactive() {
        return Ok(None);
    }
    let Some(id) = session.target_id.as_deref() else {
        return Ok(None);
    };
    if store
        .list::<Session>("local", "session")?
        .iter()
        .any(|other| {
            other.id != session.id && !other.is_inactive() && other.target_id.as_deref() == Some(id)
        })
    {
        return Ok(None);
    }
    let Some(expected) = session
        .remote_url
        .as_deref()
        .and_then(|url| crate::url_lite::Url::parse(url).ok())
    else {
        return Ok(None);
    };
    Ok(targets.into_iter().find(|target| {
        target.id == id
            && target.target_type == "page"
            && crate::url_lite::Url::parse(&target.url).is_ok_and(|actual| {
                actual.origin_ascii() == expected.origin_ascii()
                    && actual.path() == expected.path()
                    && actual.query() == expected.query()
            })
    }))
}

/// Reconcile persisted pool slots with live Chrome targets and active sessions.
pub(crate) fn reconcile(store: &Store, account_id: &str, targets: &[TargetInfo]) -> TabPoolState {
    let live_ids: HashSet<&str> = targets
        .iter()
        .filter(|t| t.target_type == "page")
        .map(|t| t.id.as_str())
        .collect();
    let sessions = active_sessions(store);
    let mut state = load_state(store, account_id);

    // Drop slots whose Chrome tab no longer exists.
    state
        .slots
        .retain(|s| live_ids.contains(s.target_id.as_str()));

    // Release session bindings for sessions that are closed/deleted/invalidated/outcome_unknown,
    // keeping the underlying tab warm in its role (Master or Worker) for in-place reuse.
    let active_by_id: HashMap<&str, &Session> =
        sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    for slot in &mut state.slots {
        if let Some(sid) = slot.session_id.as_deref() {
            if let Some(sess) = active_by_id.get(sid) {
                // Acquisition reserves a slot before the provider saves target_id.
                // Keep that reservation while preparation is still running.
                if sess.target_id.as_deref() != Some(slot.target_id.as_str())
                    && sess.state != SessionState::Running
                {
                    slot.session_id = None;
                }
            } else {
                slot.session_id = None;
            }
        }
    }

    // Ensure every active session for this account with a live target_id is represented in slots.
    for sess in sessions.iter().filter(|s| s.account_id == account_id) {
        let Some(tid) = sess.target_id.as_deref() else {
            continue;
        };
        if !live_ids.contains(tid) {
            continue;
        }
        let role = match sess.mode {
            SessionMode::Chat => TabRole::Master,
            SessionMode::Temporary => TabRole::Worker,
        };
        if let Some(slot) = state.slots.iter_mut().find(|s| s.target_id == tid) {
            slot.role = role;
            slot.session_id = Some(sess.id.clone());
            slot.last_used = slot.last_used.max(sess.last_used);
        } else {
            state.slots.push(TabSlot {
                target_id: tid.to_owned(),
                role,
                session_id: Some(sess.id.clone()),
                last_used: if sess.last_used > 0 {
                    sess.last_used
                } else {
                    now_ms()
                },
            });
        }
    }

    let _ = save_state(store, account_id, &state);
    state
}

pub(crate) struct TabPoolMatcher<'a> {
    pub entry_url: &'a str,
    pub is_reusable_url: &'a dyn Fn(&str) -> bool,
    pub is_chat_url: &'a dyn Fn(&str) -> bool,
    pub is_system_page_url: &'a dyn Fn(&str) -> bool,
}

pub(crate) fn gemini_matcher_for<R>(
    route: &AccountRoute,
    f: impl FnOnce(&TabPoolMatcher<'_>) -> R,
) -> R {
    let is_reusable = |url: &str| gemini::is_reusable_gemini_url(url);
    let is_chat = |url: &str| gemini::url_has_chat_id(url);
    let is_system = |url: &str| gemini::is_gemini_usage_url(url);
    let matcher = TabPoolMatcher {
        entry_url: &route.entry_url,
        is_reusable_url: &is_reusable,
        is_chat_url: &is_chat,
        is_system_page_url: &is_system,
    };
    f(&matcher)
}

#[cfg(test)]
pub(crate) fn default_gemini_route() -> AccountRoute {
    AccountRoute {
        entry_url: browser::GEMINI_APP_URL.into(),
        usage_url: Some("https://gemini.google.com/usage".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{default_provider, AccountBrowser, ProviderTransport};

    fn media_session() -> Session {
        Session {
            id: "a".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: Some("reused".into()),
            remote_url: Some("https://gemini.google.com/app/chat-a".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: now_ms(),
            reuse_scope: None,
        }
    }

    type MockChromeHandle = (
        browser::MockHttpServer,
        Arc<Mutex<Vec<Value>>>,
        Arc<Mutex<Vec<String>>>,
    );

    fn spawn_mock_chrome() -> MockChromeHandle {
        let pages: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let created_count = Arc::new(Mutex::new(0usize));
        let closed_ids = Arc::new(Mutex::new(Vec::<String>::new()));

        let pages_srv = pages.clone();
        let created_srv = created_count.clone();
        let closed_srv = closed_ids.clone();
        let server = browser::MockHttpServer::spawn(move |stream, req_str, port| {
            let first_line = req_str.lines().next().unwrap_or("");
            if first_line.contains("/devtools/browser/") {
                let mut ws = browser::MockHttpServer::accept_ws(stream, req_str);
                if let Ok(msg) = ws.read() {
                    if let Ok(txt) = msg.to_text() {
                        let v: Value = serde_json::from_str(txt).unwrap();
                        let mut c = created_srv.lock().unwrap();
                        *c += 1;
                        let new_id = format!("tab-created-{}", *c);
                        let entry = json!({
                            "id": new_id,
                            "type": "page",
                            "title": "Gemini",
                            "url": "https://gemini.google.com/app",
                            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{new_id}")
                        });
                        pages_srv.lock().unwrap().push(entry);
                        let reply = json!({
                            "id": v["id"],
                            "result": { "targetId": new_id }
                        });
                        let _ = ws.send(tokio_tungstenite::tungstenite::Message::Text(
                            reply.to_string().into(),
                        ));
                    }
                }
                return;
            }
            let body = if first_line.contains("/json/version") {
                json!({
                    "Browser": "Chrome/fixture",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/browser/fixture")
                })
                .to_string()
            } else if let Some(rest) = first_line.split("/json/close/").nth(1) {
                let id = rest.split_whitespace().next().unwrap_or("").to_owned();
                closed_srv.lock().unwrap().push(id.clone());
                pages_srv.lock().unwrap().retain(|p| p["id"] != id);
                "\"Target is closing\"".to_owned()
            } else {
                serde_json::to_string(&*pages_srv.lock().unwrap()).unwrap()
            };
            browser::MockHttpServer::write_json(stream, &body);
        });
        (server, pages, closed_ids)
    }

    #[test]
    fn media_recovery_rejects_recycled_and_navigated_targets() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut session = media_session();
        let mut target = TargetInfo {
            id: "reused".into(),
            target_type: "page".into(),
            title: "fixture".into(),
            url: session.remote_url.clone().unwrap(),
            ws_url: "ws://127.0.0.1:1/reused".into(),
        };
        store
            .put("local", "session", &session.id, &session)
            .unwrap();
        assert!(owned_media_target(&store, &session, vec![target.clone()])
            .unwrap()
            .is_some());
        target.url = "https://gemini.google.com/app/chat-b".into();
        assert!(owned_media_target(&store, &session, vec![target.clone()])
            .unwrap()
            .is_none());
        target.url = session.remote_url.clone().unwrap();
        let mut other = session.clone();
        other.id = "b".into();
        store.put("local", "session", &other.id, &other).unwrap();
        assert!(owned_media_target(&store, &session, vec![target.clone()])
            .unwrap()
            .is_none());
        other.state = SessionState::Closed;
        store.put("local", "session", &other.id, &other).unwrap();
        session.state = SessionState::Closed;
        assert!(owned_media_target(&store, &session, vec![target])
            .unwrap()
            .is_none());
    }

    #[test]
    fn reconciliation_preserves_a_running_sessions_pending_tab_reservation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let mut session = media_session();
        session.mode = SessionMode::Temporary;
        session.state = SessionState::Running;
        session.target_id = None;
        store
            .put("local", "session", &session.id, &session)
            .unwrap();
        let state = TabPoolState {
            slots: vec![TabSlot {
                target_id: "reserved".into(),
                role: TabRole::Worker,
                session_id: Some(session.id.clone()),
                last_used: now_ms(),
            }],
        };
        save_state(&store, "default", &state).unwrap();
        let target = TargetInfo {
            id: "reserved".into(),
            target_type: "page".into(),
            title: String::new(),
            url: browser::GEMINI_APP_URL.into(),
            ws_url: "ws://127.0.0.1:1/reserved".into(),
        };
        let state = reconcile(&store, "default", std::slice::from_ref(&target));
        assert_eq!(state.slots[0].session_id.as_deref(), Some("a"));
        session.target_id = Some("gone-old-target".into());
        store
            .put("local", "session", &session.id, &session)
            .unwrap();
        let state = reconcile(&store, "default", &[target]);
        assert_eq!(state.slots[0].session_id.as_deref(), Some("a"));
    }

    #[test]
    fn two_tier_tab_pool_shares_worker_tabs_for_system_and_overflows_only_when_all_workers_busy() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        let route = default_gemini_route();
        let (server, pages, closed_ids) = spawn_mock_chrome();
        let port = server.port;
        pages.lock().unwrap().push(json!({
            "id": "tab-sys",
            "type": "page",
            "title": "Gemini",
            "url": "https://gemini.google.com/app",
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/tab-sys")
        }));
        let account = Account {
            id: "default".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: Some(AccountBrowser::external(
                port,
                dir.path().join("profile"),
                None,
            )),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store.put("local", "account", "default", &account).unwrap();

        set_worker_tabs(Some(&store), 2);

        // 1. System task acquires an idle Worker tab -> claims tab-sys into the Worker pool
        let sys = pool
            .find_system_gemini_target_for_route(&store, "default", port, &route)
            .unwrap();
        assert_eq!(sys.id, "tab-sys");
        assert!(pool.record_system_tab_id(&store, "default", port, &sys.id));

        // 2. Allocate Master session 1 (Workspace A) -> creates dedicated tab-created-1
        let (master1, reused) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "sess-master-1",
                &SessionMode::Chat,
                &route,
            )
            .unwrap();
        assert!(!reused);
        assert_eq!(master1.id, "tab-created-1");
        let s_master1 = Session {
            id: "sess-master-1".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: Some(master1.id.clone()),
            remote_url: Some("https://gemini.google.com/app/chat_one".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: now_ms(),
            reuse_scope: None,
        };
        store
            .put("local", "session", &s_master1.id, &s_master1)
            .unwrap();

        // 3. Allocate Master session 2 (Workspace B) -> creates dedicated tab-created-2
        let (master2, reused) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "sess-master-2",
                &SessionMode::Chat,
                &route,
            )
            .unwrap();
        assert!(!reused);
        assert_eq!(master2.id, "tab-created-2");
        let s_master2 = Session {
            id: "sess-master-2".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Chat,
            target_id: Some(master2.id.clone()),
            remote_url: Some("https://gemini.google.com/app/chat_two".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: now_ms(),
            reuse_scope: None,
        };
        store
            .put("local", "session", &s_master2.id, &s_master2)
            .unwrap();

        // 4. Worker session 1 reuses idle Worker tab `tab-sys` in-place
        let (worker1, reused) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "sess-worker-1",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        assert!(reused);
        assert_eq!(worker1.id, "tab-sys");
        let mut s_worker1 = Session {
            id: "sess-worker-1".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Temporary,
            target_id: Some(worker1.id.clone()),
            remote_url: Some("https://gemini.google.com/app".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 2,
            last_used: now_ms(),
            reuse_scope: None,
        };
        store
            .put("local", "session", &s_worker1.id, &s_worker1)
            .unwrap();

        // 5. While Worker 1 is active, a System task still has 1 free Worker slot -> creates tab-created-3
        assert!(pool
            .find_system_gemini_target_for_route(&store, "default", port, &route)
            .is_none());
        let sys2 = gemini::SystemGeminiTab::acquire_persistent(
            Some(&pool),
            port,
            None,
            "https://gemini.google.com/usage",
        )
        .unwrap();
        assert_eq!(sys2.target.id, "tab-created-3");
        assert!(pool.record_system_tab_id(&store, "default", port, &sys2.target.id));
        drop(sys2);
        assert!(closed_ids.lock().unwrap().is_empty());

        // 6. Worker session 2 reuses the second pooled Worker tab `tab-created-3` in-place
        let (worker2, reused) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "sess-worker-2",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        assert!(reused);
        assert_eq!(worker2.id, "tab-created-3");
        let mut s_worker2 = Session {
            id: "sess-worker-2".into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode: SessionMode::Temporary,
            target_id: Some(worker2.id.clone()),
            remote_url: Some("https://gemini.google.com/app".into()),
            remote_session_id: None,
            history: vec![],
            state: SessionState::Ready,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used: now_ms(),
            reuse_scope: None,
        };
        store
            .put("local", "session", &s_worker2.id, &s_worker2)
            .unwrap();

        // 7. All 2 Worker tabs are busy -> System task opens overflow tab-created-4, closed on drop
        assert!(pool
            .find_system_gemini_target_for_route(&store, "default", port, &route)
            .is_none());
        let mut overflow = gemini::SystemGeminiTab::acquire_persistent(
            Some(&pool),
            port,
            None,
            "https://gemini.google.com/usage",
        )
        .unwrap();
        assert_eq!(overflow.target.id, "tab-created-4");
        overflow.keep_persistent =
            pool.record_system_tab_id(&store, "default", port, &overflow.target.id);
        assert!(!overflow.keep_persistent);
        drop(overflow);
        assert_eq!(
            *closed_ids.lock().unwrap(),
            vec!["tab-created-4".to_string()]
        );

        // 8. Release both Worker sessions -> keeps both Worker tabs in pool (warm_standby = 2)
        for w in [&mut s_worker1, &mut s_worker2] {
            w.state = SessionState::Closed;
            store.put("local", "session", &w.id, w).unwrap();
            pool.release_session_tab_for_route(&store, "default", port, w, &route)
                .unwrap();
        }
        let preempted = pool
            .find_system_gemini_target_for_route(&store, "default", port, &route)
            .map(|t| t.id)
            .unwrap();
        assert!(matches!(preempted.as_str(), "tab-sys" | "tab-created-3"));

        // 9. Holding a SystemTabLease prevents a concurrent Worker turn from stealing it
        let (reserved, lease) = pool
            .reserve_system_gemini_target_for_route(&store, "default", port, &route)
            .unwrap();
        let (worker3, reused3) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "sess-worker-3",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        assert!(reused3);
        assert_ne!(
            worker3.id, reserved.id,
            "active /usage Worker tab must not be acquired by a concurrent Worker turn"
        );
        drop(lease);
    }

    struct DummyBackend;
    impl crate::service::Backend for DummyBackend {
        fn generate(
            &self,
            _account: &Account,
            _session: &mut Session,
            _request: &crate::domain::TurnRequest,
            _cancel: crate::agent::CancelToken,
            _emit: crate::service::Emit<'_>,
        ) -> Result<crate::domain::TurnResult> {
            unreachable!()
        }
        fn close(&self, _account: &Account, _session: &Session) -> Result<()> {
            Ok(())
        }
    }

    fn make_session(
        id: &str,
        mode: SessionMode,
        target_id: Option<&str>,
        remote_url: Option<&str>,
        state: SessionState,
        last_used: i64,
    ) -> Session {
        Session {
            id: id.into(),
            provider: default_provider(),
            account_id: "default".into(),
            transport: ProviderTransport::Web,
            mode,
            target_id: target_id.map(str::to_owned),
            remote_url: remote_url.map(str::to_owned),
            remote_session_id: None,
            history: vec![],
            state,
            model: None,
            thinking: None,
            tool_digest: String::new(),
            remote_turns: 1,
            last_used,
            reuse_scope: None,
        }
    }

    fn push_page(pages: &Arc<Mutex<Vec<Value>>>, port: u16, id: &str, url: &str) -> TargetInfo {
        pages.lock().unwrap().push(json!({
            "id": id,
            "type": "page",
            "title": "Gemini",
            "url": url,
            "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/{id}")
        }));
        TargetInfo {
            id: id.into(),
            target_type: "page".into(),
            title: "Gemini".into(),
            url: url.into(),
            ws_url: format!("ws://127.0.0.1:{port}/devtools/page/{id}"),
        }
    }

    #[tokio::test]
    async fn concurrent_leases_protection_and_warm_standby_reaping() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        // Pretend server started 10 minutes ago so startup grace is elapsed.
        let t0 = Instant::now();
        pool.set_started_at(t0.checked_sub(Duration::from_secs(600)).unwrap_or(t0));
        let service =
            Service::with_tab_pool(store.clone(), Arc::new(DummyBackend), pool.clone()).unwrap();
        let (server, pages, closed_ids) = spawn_mock_chrome();
        let port = server.port;

        let mut targets = Vec::new();
        let mut leases = Vec::new();
        for i in 1..=5 {
            let sid = format!("sess-{i}");
            let tid = format!("tab-{i}");
            let url = format!("https://gemini.google.com/app/chat-{i}");
            targets.push(push_page(&pages, port, &tid, &url));
            let s = make_session(
                &sid,
                SessionMode::Chat,
                Some(&tid),
                Some(&url),
                SessionState::Ready,
                100 * i as i64,
            );
            store.put("local", "session", &sid, &s).unwrap();
            let lid = pool.register_client_lease();
            pool.update_client_lease_at(lid, [sid], t0);
            leases.push(lid);
        }

        // Scenario 1: 5 live ClientLeases -> reap closes 0 tabs.
        let cfg = TabPoolConfig { worker_tabs: 2 };
        pool.reap_account_tabs_at(
            &service, "default", port, &targets, cfg, t0, 1_000_000, false,
        )
        .await;
        assert!(closed_ids.lock().unwrap().is_empty());

        // Scenario 2a: 3 of 5 sessions gracefully removed + 31s grace -> 3 closed, 2 pinned remain.
        for lid in &leases[0..3] {
            pool.update_client_lease_at(*lid, std::iter::empty::<String>(), t0);
        }
        let t_grace = t0 + Duration::from_secs(31);
        pool.reap_account_tabs_at(
            &service, "default", port, &targets, cfg, t_grace, 1_031_000, false,
        )
        .await;
        let closed_first = closed_ids.lock().unwrap().clone();
        assert_eq!(closed_first.len(), 3);
        for i in 1..=3 {
            let s: Session = store.get("local", "session", &format!("sess-{i}")).unwrap();
            assert_eq!(s.state, SessionState::Ready);
            assert!(s.remote_url.is_some());
            assert!(s.target_id.is_none());
        }

        // Scenario 2b: remaining 2 released + 31s -> warm_standby=1 closes 1, keeps 1 warm.
        let targets_remaining: Vec<TargetInfo> = targets
            .into_iter()
            .filter(|t| !closed_first.contains(&t.id))
            .collect();
        for lid in &leases[3..5] {
            pool.update_client_lease_at(*lid, std::iter::empty::<String>(), t_grace);
        }
        let t_final = t_grace + Duration::from_secs(31);
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &targets_remaining,
            cfg,
            t_final,
            1_062_000,
            false,
        )
        .await;
        assert_eq!(closed_ids.lock().unwrap().len(), 4);
        let state = load_state(&store, "default");
        assert_eq!(state.slots.len(), 1);
        assert_eq!(state.slots[0].role, TabRole::Master);
    }

    #[tokio::test]
    async fn shared_lease_refcount_and_disconnect_grace_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        let t0 = Instant::now();
        pool.set_started_at(t0.checked_sub(Duration::from_secs(600)).unwrap_or(t0));
        let service =
            Service::with_tab_pool(store.clone(), Arc::new(DummyBackend), pool.clone()).unwrap();
        let (server, pages, closed_ids) = spawn_mock_chrome();
        let port = server.port;

        let t1 = push_page(&pages, port, "tab-1", "https://gemini.google.com/app/c1");
        let t2 = push_page(&pages, port, "tab-2", "https://gemini.google.com/app/c2");
        store
            .put(
                "local",
                "session",
                "s1",
                &make_session(
                    "s1",
                    SessionMode::Chat,
                    Some("tab-1"),
                    Some("https://gemini.google.com/app/c1"),
                    SessionState::Ready,
                    10,
                ),
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "s2",
                &make_session(
                    "s2",
                    SessionMode::Chat,
                    Some("tab-2"),
                    Some("https://gemini.google.com/app/c2"),
                    SessionState::Ready,
                    20,
                ),
            )
            .unwrap();

        // Scenario 3: Two leases hold s1; dropping 1 keeps s1 Pinned.
        let l1 = pool.register_client_lease();
        let l2 = pool.register_client_lease();
        let l3 = pool.register_client_lease();
        pool.update_client_lease_at(l1, ["s1".to_string()], t0);
        pool.update_client_lease_at(l2, ["s1".to_string()], t0);
        pool.update_client_lease_at(l3, ["s2".to_string()], t0);
        pool.drop_client_lease_at(l1, t0);
        assert!(pool.is_session_leased("s1"));

        // Scenario 4: Drop last lease l2 -> enters 120s DISCONNECT_GRACE.
        pool.drop_client_lease_at(l2, t0);
        assert!(!pool.is_session_leased("s1"));
        let targets = vec![t1.clone(), t2.clone()];
        let cfg = TabPoolConfig { worker_tabs: 2 };
        // At +60s (< 120s), tab-1 is still in Grace -> NOT closed!
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &targets,
            cfg,
            t0 + Duration::from_secs(60),
            1_000_000,
            false,
        )
        .await;
        assert!(closed_ids.lock().unwrap().is_empty());

        // Reconnect at +90s -> re-acquires lease; even at +130s tab-1 is NOT closed!
        let l4 = pool.register_client_lease();
        pool.update_client_lease_at(l4, ["s1".to_string()], t0 + Duration::from_secs(90));
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &targets,
            cfg,
            t0 + Duration::from_secs(130),
            1_130_000,
            false,
        )
        .await;
        assert!(closed_ids.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn orphan_temp_and_no_url_chat_invalidate_and_worker_overflow_closes_on_release() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        let t0 = Instant::now();
        pool.set_started_at(t0.checked_sub(Duration::from_secs(600)).unwrap_or(t0));
        let service =
            Service::with_tab_pool(store.clone(), Arc::new(DummyBackend), pool.clone()).unwrap();
        let (server, pages, closed_ids) = spawn_mock_chrome();
        let port = server.port;
        let route = default_gemini_route();
        set_worker_tabs(Some(&store), 2);

        // Scenario 5: Orphan /temp session + Chat with remote_url=None both transition to Invalidated.
        let tw = push_page(&pages, port, "tab-w1", "https://gemini.google.com/app");
        let tm1 = push_page(&pages, port, "tab-m1", "https://gemini.google.com/app");
        let tm2 = push_page(&pages, port, "tab-m2", "https://gemini.google.com/app/c2");
        store
            .put(
                "local",
                "session",
                "temp-1",
                &make_session(
                    "temp-1",
                    SessionMode::Temporary,
                    Some("tab-w1"),
                    None,
                    SessionState::Ready,
                    10,
                ),
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "chat-nourl",
                &make_session(
                    "chat-nourl",
                    SessionMode::Chat,
                    Some("tab-m1"),
                    None,
                    SessionState::Ready,
                    10,
                ),
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "chat-pinned",
                &make_session(
                    "chat-pinned",
                    SessionMode::Chat,
                    Some("tab-m2"),
                    Some("https://gemini.google.com/app/c2"),
                    SessionState::Ready,
                    20,
                ),
            )
            .unwrap();
        let l_pin = pool.register_client_lease();
        pool.update_client_lease_at(l_pin, ["chat-pinned".to_string()], t0);

        let cfg = TabPoolConfig { worker_tabs: 2 };
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &[tw, tm1, tm2],
            cfg,
            t0 + Duration::from_secs(60),
            1_000_000,
            false,
        )
        .await;

        let s_temp: Session = store.get("local", "session", "temp-1").unwrap();
        assert_eq!(s_temp.state, SessionState::Invalidated);
        assert!(s_temp.target_id.is_none());
        let s_nourl: Session = store.get("local", "session", "chat-nourl").unwrap();
        assert_eq!(s_nourl.state, SessionState::Invalidated);
        assert!(s_nourl.target_id.is_none());
        // Worker tab-w1 is within warm_standby=2 so NOT closed; Master tab-m1 IS closed.
        assert_eq!(*closed_ids.lock().unwrap(), vec!["tab-m1".to_string()]);

        // Scenario 6: Worker overflow when all 2 Worker slots are Pinned by ClientLeases.
        let (w1, _) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "temp-a",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "temp-a",
                &make_session(
                    "temp-a",
                    SessionMode::Temporary,
                    Some(&w1.id),
                    None,
                    SessionState::Ready,
                    100,
                ),
            )
            .unwrap();
        let (w2, _) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "temp-b",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "temp-b",
                &make_session(
                    "temp-b",
                    SessionMode::Temporary,
                    Some(&w2.id),
                    None,
                    SessionState::Ready,
                    100,
                ),
            )
            .unwrap();
        let l_workers = pool.register_client_lease();
        pool.update_client_lease_at(l_workers, ["temp-a".to_string(), "temp-b".to_string()], t0);

        // 3rd Worker session must overflow (create new tab) instead of stealing temp-a or temp-b.
        let (w3, reused3) = pool
            .acquire_session_tab_for_route(
                &store,
                "default",
                port,
                "temp-c",
                &SessionMode::Temporary,
                &route,
            )
            .unwrap();
        assert!(!reused3);
        assert_ne!(w3.id, w1.id);
        assert_ne!(w3.id, w2.id);
        let mut s_c = make_session(
            "temp-c",
            SessionMode::Temporary,
            Some(&w3.id),
            None,
            SessionState::Closed,
            100,
        );
        store.put("local", "session", "temp-c", &s_c).unwrap();
        // Releasing overflow Worker tab immediately closes it since 3 > warm_standby(2).
        pool.release_session_tab_for_route(&store, "default", port, &s_c, &route)
            .unwrap();
        assert!(closed_ids.lock().unwrap().contains(&w3.id));
        s_c.target_id = None;
    }

    #[tokio::test]
    async fn running_protection_unleased_fallback_startup_grace_and_reclaimable_reuse() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        let t0 = Instant::now();
        pool.set_started_at(t0);
        let service =
            Service::with_tab_pool(store.clone(), Arc::new(DummyBackend), pool.clone()).unwrap();
        let (server, pages, closed_ids) = spawn_mock_chrome();
        let port = server.port;
        let route = default_gemini_route();

        let t1 = push_page(&pages, port, "tab-run", "https://gemini.google.com/app/r1");
        let t2 = push_page(&pages, port, "tab-api", "https://gemini.google.com/app/a1");
        store
            .put(
                "local",
                "session",
                "s-run",
                &make_session(
                    "s-run",
                    SessionMode::Chat,
                    Some("tab-run"),
                    Some("https://gemini.google.com/app/r1"),
                    SessionState::Running,
                    1_000,
                ),
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "s-api",
                &make_session(
                    "s-api",
                    SessionMode::Chat,
                    Some("tab-api"),
                    Some("https://gemini.google.com/app/a1"),
                    SessionState::Ready,
                    1_000,
                ),
            )
            .unwrap();

        let cfg = TabPoolConfig { worker_tabs: 2 };
        let targets = vec![t1, t2];

        // Scenario 7a: Within 120s startup grace, unleased s-api is NOT closed even if last_used is old.
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &targets,
            cfg,
            t0 + Duration::from_secs(60),
            500_000,
            false,
        )
        .await;
        assert!(closed_ids.lock().unwrap().is_empty());

        // Scenario 7b: Past 120s startup grace, s-api within 30s of last_used is still protected.
        let t_after_startup = t0 + Duration::from_secs(125);
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &targets,
            cfg,
            t_after_startup,
            20_000,
            false,
        )
        .await;
        assert!(closed_ids.lock().unwrap().is_empty());

        // Scenario 8: Once s-api is Reclaimable (> 30s after last_used), acquire_session_tab_for_at
        // reuses tab-api in-place instead of creating a new tab!
        let (reused_target, reused) = gemini_matcher_for(&route, |m| {
            pool.acquire_session_tab_for_at(
                &store,
                "default",
                port,
                "s-new",
                &SessionMode::Chat,
                m,
                t_after_startup,
                1_000_000,
            )
        })
        .unwrap();
        assert!(reused);
        assert_eq!(reused_target.id, "tab-api");
        let detached_api: Session = store.get("local", "session", "s-api").unwrap();
        assert!(detached_api.target_id.is_none());
        assert_eq!(detached_api.state, SessionState::Ready);
        // Running session s-run was never touched.
        let still_running: Session = store.get("local", "session", "s-run").unwrap();
        assert_eq!(still_running.target_id.as_deref(), Some("tab-run"));
    }

    #[test]
    fn tab_health_policy_thresholds_and_reload_cooldown() {
        let healthy = TabHealthSnapshot {
            js_heap_used_bytes: 300 * 1024 * 1024,
            js_event_listeners: 500,
            probe_rtt_ms: 40,
            frozen: false,
        };
        assert_eq!(TabHealthPolicy::needs_reload(&healthy), None);

        let high_heap = TabHealthSnapshot {
            js_heap_used_bytes: 750 * 1024 * 1024,
            ..healthy.clone()
        };
        assert_eq!(
            TabHealthPolicy::needs_reload(&high_heap),
            Some(TabHealthReason::Heap)
        );

        let high_listeners = TabHealthSnapshot {
            js_event_listeners: 4_500,
            ..healthy.clone()
        };
        assert_eq!(
            TabHealthPolicy::needs_reload(&high_listeners),
            Some(TabHealthReason::Listeners)
        );

        let slow = TabHealthSnapshot {
            probe_rtt_ms: 1_800,
            ..healthy.clone()
        };
        assert_eq!(
            TabHealthPolicy::needs_reload(&slow),
            Some(TabHealthReason::SlowProbe)
        );

        let frozen = TabHealthSnapshot {
            frozen: true,
            ..healthy
        };
        assert_eq!(
            TabHealthPolicy::needs_reload(&frozen),
            Some(TabHealthReason::Frozen)
        );

        // Cooldown: 120s per tab.
        let pool = TabPool::new();
        let t0 = Instant::now();
        assert!(pool.can_reload_tab("tab-1", t0));
        pool.record_tab_reload("tab-1", t0);
        assert!(!pool.can_reload_tab("tab-1", t0 + Duration::from_secs(60)));
        assert!(pool.can_reload_tab("tab-1", t0 + Duration::from_secs(120)));
        assert!(pool.can_reload_tab("tab-2", t0 + Duration::from_secs(1)));

        // Pre-submit error classifier.
        assert!(is_recoverable_pre_submit_error(
            "UI contract changed: empty model menu"
        ));
        assert!(is_recoverable_pre_submit_error(
            "CDP connection invalidated"
        ));
        assert!(!is_recoverable_pre_submit_error("cancelled"));
        assert!(!is_recoverable_pre_submit_error("verification required"));
    }

    #[tokio::test]
    async fn unhealthy_warm_standby_tab_is_closed_even_when_idle_reap_list_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let pool = Arc::new(TabPool::new());
        let t0 = Instant::now();
        pool.set_started_at(t0.checked_sub(Duration::from_secs(600)).unwrap_or(t0));
        let service =
            Service::with_tab_pool(store.clone(), Arc::new(DummyBackend), pool.clone()).unwrap();

        // Mock Chrome that serves BOTH /json/close AND a WS /devtools/page/tab-warm endpoint
        // reporting 900 MiB JSHeapUsedSize.
        let closed_ids: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let closed_srv = closed_ids.clone();
        let server = browser::MockHttpServer::spawn(move |stream, req_str, port| {
            let first_line = req_str.lines().next().unwrap_or("");
            if first_line.contains("/devtools/page/") {
                let mut ws = browser::MockHttpServer::accept_ws(stream, req_str);
                while let Ok(msg) = ws.read() {
                    let Ok(txt) = msg.to_text() else {
                        break;
                    };
                    let Ok(v) = serde_json::from_str::<Value>(txt) else {
                        break;
                    };
                    let method = v["method"].as_str().unwrap_or("");
                    let reply = if method == "Performance.getMetrics" {
                        json!({
                            "id": v["id"],
                            "result": {
                                "metrics": [
                                    {"name": "JSHeapUsedSize", "value": 900_000_000.0},
                                    {"name": "JSEventListeners", "value": 200.0}
                                ]
                            }
                        })
                    } else if method == "Runtime.evaluate" {
                        json!({
                            "id": v["id"],
                            "result": {"result": {"type": "number", "value": 1}}
                        })
                    } else {
                        json!({"id": v["id"], "result": {}})
                    };
                    if ws
                        .send(tokio_tungstenite::tungstenite::Message::Text(
                            reply.to_string().into(),
                        ))
                        .is_err()
                    {
                        break;
                    }
                }
                return;
            }
            let body = if let Some(rest) = first_line.split("/json/close/").nth(1) {
                let id = rest.split_whitespace().next().unwrap_or("").to_owned();
                closed_srv.lock().unwrap().push(id);
                "\"Target is closing\"".to_owned()
            } else {
                json!([{
                    "id": "tab-warm",
                    "type": "page",
                    "title": "Gemini",
                    "url": "https://gemini.google.com/app",
                    "webSocketDebuggerUrl": format!("ws://127.0.0.1:{port}/devtools/page/tab-warm")
                }])
                .to_string()
            };
            browser::MockHttpServer::write_json(stream, &body);
        });
        let port = server.port;

        // Seed 1 idle Master warm_standby tab (so normal reap has to_close.is_empty() == true).
        save_state(
            &store,
            "default",
            &TabPoolState {
                slots: vec![TabSlot {
                    target_id: "tab-warm".into(),
                    role: TabRole::Master,
                    session_id: None,
                    last_used: 100,
                }],
            },
        )
        .unwrap();
        let target = TargetInfo {
            id: "tab-warm".into(),
            target_type: "page".into(),
            title: "Gemini".into(),
            url: "https://gemini.google.com/app".into(),
            ws_url: format!("ws://127.0.0.1:{port}/devtools/page/tab-warm"),
        };

        let cfg = TabPoolConfig { worker_tabs: 2 };
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &[target],
            cfg,
            t0,
            1_000_000,
            true,
        )
        .await;

        assert_eq!(
            *closed_ids.lock().unwrap(),
            vec!["tab-warm".to_string()],
            "unhealthy warm_standby tab must be closed even when normal reap to_close is empty"
        );
        let stats = pool.stats(&store);
        assert_eq!(stats.closed_frozen_total, 1);
        assert!(load_state(&store, "default").slots.is_empty());

        // Temporary session in DISCONNECT_GRACE with high heap (not frozen) must NOT be closed
        // or invalidated so brief Wi-Fi drops preserve /temp conversation history.
        let temp_sess = make_session(
            "temp-grace",
            SessionMode::Temporary,
            Some("tab-warm"),
            None,
            SessionState::Ready,
            1_000_000,
        );
        store
            .put("local", "session", &temp_sess.id, &temp_sess)
            .unwrap();
        let lid = pool.register_client_lease();
        pool.update_client_lease_at(lid, ["temp-grace".to_string()], t0);
        pool.drop_client_lease_at(lid, t0);
        let target_temp = TargetInfo {
            id: "tab-warm".into(),
            target_type: "page".into(),
            title: "Gemini".into(),
            url: "https://gemini.google.com/app".into(),
            ws_url: format!("ws://127.0.0.1:{port}/devtools/page/tab-warm"),
        };
        closed_ids.lock().unwrap().clear();
        pool.reap_account_tabs_at(
            &service,
            "default",
            port,
            &[target_temp],
            cfg,
            t0 + Duration::from_secs(30),
            1_030_000,
            true,
        )
        .await;
        assert!(
            closed_ids.lock().unwrap().is_empty(),
            "non-frozen Temporary tab in DISCONNECT_GRACE must be preserved"
        );
        let preserved: Session = store.get("local", "session", "temp-grace").unwrap();
        assert_eq!(preserved.state, SessionState::Ready);
        assert_eq!(preserved.target_id.as_deref(), Some("tab-warm"));
    }
}
