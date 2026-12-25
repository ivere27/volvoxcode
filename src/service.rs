use crate::{
    agent::CancelToken,
    domain::*,
    provider::{ProviderContext, ProviderRegistry},
    secrets::SecretStore,
    store::Store,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{
    OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore,
};
pub(crate) mod cleanup;
pub(crate) mod history;

pub type Emit<'a> = &'a mut dyn FnMut(&str, Value) -> Result<()>;
pub trait Backend: Send + Sync + 'static {
    fn generate(
        &self,
        account: &Account,
        session: &mut Session,
        request: &TurnRequest,
        cancel: CancelToken,
        emit: Emit<'_>,
    ) -> Result<TurnResult>;
    fn close(&self, account: &Account, session: &Session) -> Result<()>;
    fn delete_conversation(
        &self,
        _account: &Account,
        _session: &Session,
        _cancel: CancelToken,
    ) -> Result<()> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "chat_cleanup",
            "backend cannot delete web conversations",
        ))
    }
    fn media(&self, _account: &Account, _session: &Session) -> Result<Vec<String>> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "download",
            "backend has no media recovery",
        ))
    }
    fn clear_web_history(
        &self,
        _account: &Account,
        _cancel: CancelToken,
        _progress: &mut dyn FnMut(&str, u32) -> Result<()>,
    ) -> Result<u32> {
        Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "web_history",
            "backend cannot clear web history",
        ))
    }
    fn provider_info(&self, _provider_id: &str) -> Option<crate::provider::ProviderInfo> {
        None
    }
    fn list_providers(&self) -> Vec<crate::provider::ProviderInfo> {
        Vec::new()
    }
    fn provider_transport(&self, provider_id: &str) -> ProviderTransport {
        self.provider_info(provider_id)
            .map(|info| info.transport)
            .unwrap_or(ProviderTransport::Web)
    }
    fn provider_allows_anonymous(&self, provider_id: &str) -> bool {
        self.provider_info(provider_id)
            .is_some_and(|info| info.allow_anonymous)
    }
    fn first_byte_timeout_secs(&self, provider_id: &str) -> Option<u64> {
        self.provider_info(provider_id)
            .and_then(|info| info.first_byte_timeout_secs)
    }
    fn account_input_lock(&self, _account_id: &str) -> Option<Arc<Mutex<()>>> {
        None
    }
}

pub(crate) struct TempDirGuard {
    path: std::path::PathBuf,
    lease: Option<std::fs::File>,
}
impl TempDirGuard {
    pub(crate) fn new(path: std::path::PathBuf) -> Result<Self> {
        use fs2::FileExt;
        std::fs::create_dir_all(&path).map_err(ServiceError::storage)?;
        let lease = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(path.join(".lease"))
            .map_err(ServiceError::storage)?;
        lease.lock_exclusive().map_err(ServiceError::storage)?;
        Ok(Self {
            path,
            lease: Some(lease),
        })
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        drop(self.lease.take());
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

pub struct ProviderBackend {
    pub store: Store,
    pub providers: Arc<ProviderRegistry>,
    pub secrets: SecretStore,
    pub tab_pool: Arc<crate::tab_pool::TabPool>,
    input_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

pub type WebBackend = ProviderBackend;

impl ProviderBackend {
    pub fn new(store: Store) -> Self {
        Self::with_providers(store, ProviderRegistry::with_builtins())
    }

    pub fn with_providers(store: Store, providers: Arc<ProviderRegistry>) -> Self {
        Self::with_providers_and_tab_pool(
            store,
            providers,
            Arc::new(crate::tab_pool::TabPool::new()),
        )
    }

    pub fn with_providers_and_tab_pool(
        store: Store,
        providers: Arc<ProviderRegistry>,
        tab_pool: Arc<crate::tab_pool::TabPool>,
    ) -> Self {
        let secrets = SecretStore::for_home(store.root());
        Self {
            store,
            providers,
            secrets,
            tab_pool,
            input_locks: Mutex::new(HashMap::new()),
        }
    }

    fn input_lock(&self, account_id: &str) -> Arc<Mutex<()>> {
        self.input_locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

impl Backend for ProviderBackend {
    fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
        self.providers.resolve(provider_id).ok().map(|p| p.info())
    }

    fn list_providers(&self) -> Vec<crate::provider::ProviderInfo> {
        self.providers.list()
    }

    fn account_input_lock(&self, account_id: &str) -> Option<Arc<Mutex<()>>> {
        Some(self.input_lock(account_id))
    }

    fn clear_web_history(
        &self,
        account: &Account,
        cancel: CancelToken,
        progress: &mut dyn FnMut(&str, u32) -> Result<()>,
    ) -> Result<u32> {
        let provider = self.providers.resolve(&account.provider)?;
        let Some(web) = provider.as_web() else {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "web_history",
                format!(
                    "provider '{}' does not support web history cleanup",
                    account.provider
                ),
            ));
        };
        let input_lock = self.input_lock(&account.id);
        let ctx = ProviderContext::with_store_and_input_lock(&self.store, &input_lock)
            .with_tab_pool(&self.tab_pool);
        let browser = ctx.browser_for_account(account)?;
        web.clear_web_history(&ctx, &browser, account, cancel, progress)
    }

    fn delete_conversation(
        &self,
        account: &Account,
        session: &Session,
        cancel: CancelToken,
    ) -> Result<()> {
        let provider = self.providers.resolve(&account.provider)?;
        let Some(web) = provider.as_web() else {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "chat_cleanup",
                format!(
                    "provider '{}' does not support web conversation deletion",
                    account.provider
                ),
            ));
        };
        let input_lock = self.input_lock(&account.id);
        let ctx = ProviderContext::with_store_and_input_lock(&self.store, &input_lock)
            .with_tab_pool(&self.tab_pool);
        let browser = ctx.browser_for_account(account)?;
        web.delete_conversation(&ctx, &browser, account, session, cancel)
    }

    fn generate(
        &self,
        account: &Account,
        session: &mut Session,
        request: &TurnRequest,
        cancel: CancelToken,
        emit: Emit<'_>,
    ) -> Result<TurnResult> {
        let provider = self.providers.resolve(&account.provider)?;
        let input_lock = self.input_lock(&account.id);
        provider.generate(
            &ProviderContext::with_all(&self.store, &self.secrets, &input_lock)
                .with_tab_pool(&self.tab_pool),
            account,
            session,
            request,
            cancel,
            emit,
        )
    }

    fn media(&self, account: &Account, session: &Session) -> Result<Vec<String>> {
        let provider = self.providers.resolve(&account.provider)?;
        let Some(web) = provider.as_web() else {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "download",
                format!(
                    "provider '{}' does not support media recovery",
                    account.provider
                ),
            ));
        };
        let ctx = ProviderContext::with_store(&self.store).with_tab_pool(&self.tab_pool);
        let browser = ctx.browser_for_account(account)?;
        web.recover_media(&ctx, &browser, account, session)
    }

    fn close(&self, account: &Account, session: &Session) -> Result<()> {
        let provider = self.providers.resolve(&account.provider)?;
        provider.close_session(
            &ProviderContext::with_store(&self.store).with_tab_pool(&self.tab_pool),
            account,
            session,
        )
    }
}

const MAX_RETAINED_COMPLETED_EVENT_RUNS: usize = 128;
const MAX_RETAINED_COMPLETED_EVENT_BYTES: usize = 16 * 1024 * 1024;
const EVENT_PAGE_LIMIT: usize = 256;

fn is_ephemeral_stream_event(kind: &str) -> bool {
    matches!(
        kind,
        "text_delta" | "thought_delta" | "thought_redacted" | "stream_alive"
    )
}

fn approx_json_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(_) => 16,
        Value::String(s) => s.len() + 2,
        Value::Array(items) => 2 + items.iter().map(approx_json_bytes).sum::<usize>(),
        Value::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| k.len() + 4 + approx_json_bytes(v))
                .sum::<usize>()
        }
    }
}

fn approx_event_bytes(event: &Event) -> usize {
    event.kind.len() + event.run_id.len() + approx_json_bytes(&event.data) + 64
}

struct RunEventBuffer {
    events: Vec<Event>,
    approx_bytes: usize,
    terminal: bool,
}

#[derive(Default)]
struct RunEventLog {
    runs: HashMap<String, RunEventBuffer>,
    completed_order: std::collections::VecDeque<String>,
    completed_bytes: usize,
}

pub(crate) fn clear_unneeded_session_history(session: &mut Session) {
    if !session.is_continuable() || session.transport != ProviderTransport::Api {
        session.history.clear();
    }
}

#[derive(Default)]
struct RunEventBus {
    channels: Mutex<HashMap<String, tokio::sync::watch::Sender<u64>>>,
    log: Mutex<RunEventLog>,
}

pub(crate) struct RunSubscription {
    run_id: String,
    rx: Option<tokio::sync::watch::Receiver<u64>>,
    bus: Arc<RunEventBus>,
}

impl RunSubscription {
    pub(crate) fn mark_seen(&mut self) {
        if let Some(rx) = &mut self.rx {
            let _ = rx.borrow_and_update();
        }
    }

    pub(crate) async fn wait(&mut self) {
        if let Some(rx) = &mut self.rx {
            // Bounded fallback wait ensures any out-of-band store writes are still noticed.
            let _ = tokio::time::timeout(Duration::from_millis(500), rx.changed()).await;
        }
    }
}

impl Drop for RunSubscription {
    fn drop(&mut self) {
        drop(self.rx.take());
        self.bus.prune(&self.run_id);
    }
}

impl RunEventBus {
    fn subscribe(self: &Arc<Self>, run_id: &str) -> RunSubscription {
        let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        let tx = channels
            .entry(run_id.to_owned())
            .or_insert_with(|| tokio::sync::watch::channel(0u64).0);
        RunSubscription {
            run_id: run_id.to_owned(),
            rx: Some(tx.subscribe()),
            bus: Arc::clone(self),
        }
    }

    fn start(&self, run_id: &str) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        log.runs.insert(
            run_id.to_owned(),
            RunEventBuffer {
                events: Vec::new(),
                approx_bytes: 0,
                terminal: false,
            },
        );
    }

    fn discard(&self, run_id: &str) {
        let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(removed) = log.runs.remove(run_id) {
            if removed.terminal {
                log.completed_bytes = log.completed_bytes.saturating_sub(removed.approx_bytes);
                log.completed_order.retain(|id| id != run_id);
            }
        }
    }

    fn is_tracked(&self, run_id: &str) -> bool {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runs
            .contains_key(run_id)
    }

    fn is_active(&self, run_id: &str) -> Option<bool> {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .runs
            .get(run_id)
            .map(|buf| !buf.terminal)
    }

    fn insert_sorted(events: &mut Vec<Event>, event: Event) {
        if events
            .last()
            .is_none_or(|last| last.sequence < event.sequence)
        {
            events.push(event);
        } else {
            let pos = events.partition_point(|e| e.sequence < event.sequence);
            events.insert(pos, event);
        }
    }

    fn push(&self, run_id: &str, event: Event) {
        {
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(buf) = log.runs.get_mut(run_id) {
                let bytes = approx_event_bytes(&event);
                Self::insert_sorted(&mut buf.events, event);
                buf.approx_bytes = buf.approx_bytes.saturating_add(bytes);
                if buf.terminal {
                    log.completed_bytes = log.completed_bytes.saturating_add(bytes);
                }
            }
        }
        self.notify(run_id);
    }

    fn finish(&self, run_id: &str, terminal_event: Option<Event>) {
        {
            let mut log = self.log.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(buf) = log.runs.get_mut(run_id) {
                if let Some(event) = terminal_event {
                    let bytes = approx_event_bytes(&event);
                    Self::insert_sorted(&mut buf.events, event);
                    buf.approx_bytes = buf.approx_bytes.saturating_add(bytes);
                }
                if !buf.terminal {
                    buf.terminal = true;
                    let bytes = buf.approx_bytes;
                    log.completed_bytes = log.completed_bytes.saturating_add(bytes);
                    log.completed_order.push_back(run_id.to_owned());
                    while log.completed_order.len() > 1
                        && (log.completed_order.len() > MAX_RETAINED_COMPLETED_EVENT_RUNS
                            || log.completed_bytes > MAX_RETAINED_COMPLETED_EVENT_BYTES)
                    {
                        let Some(oldest) = log.completed_order.pop_front() else {
                            break;
                        };
                        if let Some(evicted) = log.runs.remove(&oldest) {
                            log.completed_bytes =
                                log.completed_bytes.saturating_sub(evicted.approx_bytes);
                        }
                    }
                }
            }
        }
        self.close(run_id);
    }

    fn page_if_tracked(
        &self,
        run_id: &str,
        after: i64,
        limit: usize,
    ) -> Option<(Vec<Event>, bool)> {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let buf = log.runs.get(run_id)?;
        let start = buf.events.partition_point(|e| e.sequence <= after);
        let remaining = &buf.events[start..];
        let take = remaining.len().min(limit);
        let has_more = remaining.len() > take;
        Some((remaining[..take].to_vec(), has_more))
    }

    fn events_by_kinds_if_tracked(&self, run_id: &str, kinds: &[&str]) -> Option<Vec<Event>> {
        let log = self.log.lock().unwrap_or_else(|e| e.into_inner());
        let buf = log.runs.get(run_id)?;
        Some(
            buf.events
                .iter()
                .filter(|e| kinds.contains(&e.kind.as_str()))
                .cloned()
                .collect(),
        )
    }

    fn notify(&self, run_id: &str) {
        let tx = self
            .channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(run_id)
            .cloned();
        if let Some(tx) = tx {
            tx.send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }

    fn close(&self, run_id: &str) {
        let tx = self
            .channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(run_id);
        if let Some(tx) = tx {
            tx.send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }

    fn prune(&self, run_id: &str) {
        let mut channels = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = channels.get(run_id) {
            if tx.receiver_count() == 0 {
                channels.remove(run_id);
            }
        }
    }
}

/// Per-account browser concurrency gate (1 Account = 1 Profile = 1 Port).
///
/// - `lifecycle` read lock: allows concurrent operations (Master + Worker tabs, usage,
///   cleanup, media recovery, model refresh) within the same account.
/// - `lifecycle` write lock: serializes exclusive browser lifecycle operations for this
///   account (`OpenLogin`, `SetAccountView`, `AttachBrowser`, `DetachBrowser`,
///   `DeleteAccount`, login monitor refresh).
/// - `input_lock`: serializes focus/typing/dropdown interactions inside this account's
///   Chrome window without blocking other accounts.
#[derive(Default)]
pub struct AccountBrowserGate {
    lifecycle: Arc<RwLock<()>>,
    input_lock: Arc<Mutex<()>>,
}

impl AccountBrowserGate {
    pub async fn read_owned(&self) -> OwnedRwLockReadGuard<()> {
        self.lifecycle.clone().read_owned().await
    }

    pub fn try_read_owned(
        &self,
    ) -> std::result::Result<OwnedRwLockReadGuard<()>, tokio::sync::TryLockError> {
        self.lifecycle.clone().try_read_owned()
    }

    pub async fn write_owned(&self) -> OwnedRwLockWriteGuard<()> {
        self.lifecycle.clone().write_owned().await
    }

    pub fn try_write_owned(
        &self,
    ) -> std::result::Result<OwnedRwLockWriteGuard<()>, tokio::sync::TryLockError> {
        self.lifecycle.clone().try_write_owned()
    }

    pub fn input_lock(&self) -> Arc<Mutex<()>> {
        self.input_lock.clone()
    }
}

/// Registry of independent per-account browser gates.
///
/// Each Web Account owns its own Chrome `--user-data-dir` and dedicated CDP port, so
/// operations on one account never block or shut down another account's Chrome.
#[derive(Default)]
pub struct BrowserManager {
    gates: Mutex<HashMap<String, Arc<AccountBrowserGate>>>,
}

impl BrowserManager {
    pub fn gate(&self, account_id: &str) -> Arc<AccountBrowserGate> {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(account_id.to_owned())
            .or_insert_with(|| Arc::new(AccountBrowserGate::default()))
            .clone()
    }

    pub fn input_lock(&self, account_id: &str) -> Arc<Mutex<()>> {
        self.gate(account_id).input_lock()
    }

    pub fn remove(&self, account_id: &str) {
        self.gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account_id);
    }
}

/// Exclusive account operations (history deletion, media recovery, model refresh) wait
/// for all model turns on that account; independent conversations hold shared turn ownership.
#[derive(Default)]
pub struct AccountGate {
    lock: Arc<RwLock<()>>,
    preparation: Mutex<()>,
}

impl AccountGate {
    pub async fn acquire_owned(
        self: Arc<Self>,
    ) -> std::result::Result<OwnedRwLockWriteGuard<()>, std::convert::Infallible> {
        Ok(self.lock.clone().write_owned().await)
    }

    pub fn try_acquire_owned(
        self: Arc<Self>,
    ) -> std::result::Result<OwnedRwLockWriteGuard<()>, tokio::sync::TryLockError> {
        self.lock.clone().try_write_owned()
    }
}

struct TurnPermits {
    _browser: Option<OwnedRwLockReadGuard<()>>,
    _account: OwnedRwLockReadGuard<()>,
    _session: Option<OwnedSemaphorePermit>,
    _worker: Option<OwnedSemaphorePermit>,
}

pub struct Service {
    pub store: Store,
    pub tab_pool: Arc<crate::tab_pool::TabPool>,
    pub shutdown: tokio::sync::Notify,
    stopping: std::sync::atomic::AtomicBool,
    backend: Arc<dyn Backend>,
    admission: Arc<Semaphore>,
    api_concurrency: Arc<Semaphore>,
    browser_manager: Arc<BrowserManager>,
    accounts: Mutex<HashMap<String, Arc<AccountGate>>>,
    sessions: Mutex<HashMap<String, std::sync::Weak<Semaphore>>>,
    workers: Mutex<HashMap<String, Arc<Semaphore>>>,
    controls: Mutex<HashMap<String, CancelToken>>,
    persistence_failures: Mutex<HashMap<String, Run>>,
    run_bus: Arc<RunEventBus>,
    cleanup_running: std::sync::atomic::AtomicBool,
    reaper_running: std::sync::atomic::AtomicBool,
    cleanup_notify: Arc<tokio::sync::Notify>,
    cleanup_cancel: CancelToken,
}

impl Drop for Service {
    fn drop(&mut self) {
        // Background loops hold only a Weak<Service> while idle-waiting on
        // `cleanup_notify`; cancelling wakes them so they exit instead of
        // parking forever once the service is gone.
        self.cleanup_cancel.cancel();
    }
}

impl Service {
    pub fn new(store: Store, backend: Arc<dyn Backend>) -> Result<Arc<Self>> {
        Self::with_tab_pool(store, backend, Arc::new(crate::tab_pool::TabPool::new()))
    }

    pub fn with_tab_pool(
        store: Store,
        backend: Arc<dyn Backend>,
        tab_pool: Arc<crate::tab_pool::TabPool>,
    ) -> Result<Arc<Self>> {
        store.recover()?;
        history::recover(&store)?;
        Ok(Arc::new(Self {
            store,
            tab_pool,
            shutdown: tokio::sync::Notify::new(),
            stopping: false.into(),
            browser_manager: Arc::new(BrowserManager::default()),
            backend,
            admission: Arc::new(Semaphore::new(32)),
            api_concurrency: Arc::new(Semaphore::new(8)),
            accounts: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            workers: Mutex::new(HashMap::new()),
            controls: Mutex::new(HashMap::new()),
            persistence_failures: Mutex::new(HashMap::new()),
            run_bus: Arc::new(RunEventBus::default()),
            cleanup_running: false.into(),
            reaper_running: false.into(),
            cleanup_notify: Arc::new(tokio::sync::Notify::new()),
            cleanup_cancel: CancelToken::new(),
        }))
    }

    pub(crate) fn start_tab_reaper(self: &Arc<Self>) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .reaper_running
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let weak = Arc::downgrade(self);
        let cancel = self.cleanup_cancel.clone();
        runtime.spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(crate::tab_pool::REAPER_INTERVAL) => {}
                }
                let Some(service) = weak.upgrade() else {
                    break;
                };
                if service.stopping.load(std::sync::atomic::Ordering::SeqCst)
                    || cancel.is_cancelled()
                {
                    break;
                }
                service.tab_pool.reap_idle_tabs(&service).await;
            }
        });
    }
    pub(crate) fn subscribe_run(&self, run_id: &str) -> RunSubscription {
        self.run_bus.subscribe(run_id)
    }
    fn record_run_event(&self, run_id: &str, kind: &str, data: Value) -> Result<Event> {
        let event = if is_ephemeral_stream_event(kind) && self.run_bus.is_tracked(run_id) {
            Event {
                sequence: self.store.next_ephemeral_event_seq(),
                run_id: run_id.into(),
                kind: kind.into(),
                data,
                at: now_ms(),
            }
        } else {
            self.store.event(run_id, kind, data)?
        };
        self.run_bus.push(run_id, event.clone());
        Ok(event)
    }
    pub(crate) fn is_run_active_fast(&self, run_id: &str) -> Option<bool> {
        self.run_bus.is_active(run_id)
    }
    pub fn read_events(&self, run_id: &str, after: i64) -> Result<Vec<Event>> {
        if let Some((events, _)) = self
            .run_bus
            .page_if_tracked(run_id, after, EVENT_PAGE_LIMIT)
        {
            return Ok(events);
        }
        self.store.events(run_id, after)
    }
    pub fn events_by_kinds(&self, run_id: &str, kinds: &[&str]) -> Result<Vec<Event>> {
        if let Some(events) = self.run_bus.events_by_kinds_if_tracked(run_id, kinds) {
            return Ok(events);
        }
        self.store.events_by_kinds(run_id, kinds)
    }
    pub(crate) async fn snapshot_async(&self, id: &str) -> Result<Run> {
        if let Some(run) = self
            .persistence_failures
            .lock()
            .map_err(ServiceError::storage)?
            .get(id)
            .cloned()
        {
            return Ok(run);
        }
        let key = id.to_owned();
        self.store
            .blocking(move |store| store.get("local", "run", &key))
            .await
    }
    pub(crate) async fn next_event_page(
        &self,
        run_id: &str,
        after: &mut i64,
    ) -> Result<(Vec<Event>, bool)> {
        if let Some((events, has_more)) =
            self.run_bus
                .page_if_tracked(run_id, *after, EVENT_PAGE_LIMIT)
        {
            if let Some(last) = events.last() {
                *after = last.sequence;
            }
            return Ok((events, has_more));
        }
        let key = run_id.to_owned();
        let cursor = *after;
        let events = self
            .store
            .blocking(move |store| store.events(&key, cursor))
            .await?;
        if let Some(last) = events.last() {
            *after = last.sequence;
        }
        let has_more = events.len() == EVENT_PAGE_LIMIT;
        Ok((events, has_more))
    }
    pub fn begin_shutdown(&self) {
        self.stopping
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.cleanup_cancel.cancel();
        for token in self
            .controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
        {
            token.cancel();
        }
        self.shutdown.notify_waiters();
        self.shutdown.notify_one();
    }
    pub fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
        self.backend.provider_info(provider_id)
    }

    pub fn list_providers(&self) -> Vec<crate::provider::ProviderInfo> {
        self.backend.list_providers()
    }

    pub fn provider_info_for_account(
        &self,
        account_id: &str,
    ) -> Option<crate::provider::ProviderInfo> {
        let account = self
            .store
            .get::<Account>("local", "account", account_id)
            .ok()?;
        self.provider_info(&account.provider)
    }

    pub fn browser_manager(&self) -> Arc<BrowserManager> {
        self.browser_manager.clone()
    }
    pub fn input_lock(&self, account_id: &str) -> Arc<Mutex<()>> {
        self.backend
            .account_input_lock(account_id)
            .unwrap_or_else(|| self.browser_manager.input_lock(account_id))
    }
    pub fn account_gate(&self, id: &str) -> Arc<AccountGate> {
        self.accounts
            .lock()
            .unwrap()
            .entry(id.into())
            .or_insert_with(|| Arc::new(AccountGate::default()))
            .clone()
    }
    pub async fn submit_async(self: &Arc<Self>, request: TurnRequest) -> Result<String> {
        let service = self.clone();
        tokio::task::spawn_blocking(move || service.submit(request))
            .await
            .map_err(ServiceError::storage)?
    }
    pub fn submit(self: &Arc<Self>, mut request: TurnRequest) -> Result<String> {
        if !self
            .persistence_failures
            .lock()
            .map_err(ServiceError::storage)?
            .is_empty()
        {
            return Err(ServiceError::new(
                ErrorCode::StorageFailure,
                "admission",
                "storage failed; repair storage and restart the host before accepting more work",
            ));
        }
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ServiceError::invalid("host is stopping"));
        }
        if request.account_id.trim().is_empty() {
            request.account_id = self
                .store
                .resolve_active_account_id()
                .unwrap_or_else(|_| default_account());
        }
        crate::protocol::validate(&request)?;
        if let Some(id) = self.store.accepted(&request)? {
            return Ok(id);
        }
        let account: Account = self.store.get("local", "account", &request.account_id)?;
        if request.has_sampling_or_format_params()
            && self.backend.provider_transport(&account.provider) != ProviderTransport::Api
        {
            return Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "validate",
                format!(
                    "sampling or response_format parameters are not supported by provider '{}'",
                    account.provider
                ),
            ));
        }
        let allow_anonymous = self.backend.provider_allows_anonymous(&account.provider);
        if account.state != "ready" && !(allow_anonymous && account.state == "auth_required") {
            let code = match account.state.as_str() {
                "auth_required" => ErrorCode::AuthRequired,
                "disabled" => ErrorCode::InvalidRequest,
                _ => ErrorCode::VerificationRequired,
            };
            return Err(ServiceError::new(
                code,
                "account",
                format!("account {} is {}", account.id, account.state),
            ));
        }
        // An explicit session is the sole continuation authority. Never infer it from a global last request.
        if let Some(id) = &request.session_id {
            let session: Session = self.store.get("local", "session", id)?;
            if session.account_id != account.id
                || session.provider != account.provider
                || session.mode != request.mode
            {
                return Err(ServiceError::invalid(
                    "session ownership, provider, mode, or state mismatch",
                ));
            }
            if !session.is_continuable() {
                return Err(uncontinuable_session_error(&session, "validate"));
            }
        }
        let admission = self.admission.clone().try_acquire_owned().map_err(|_| {
            ServiceError::new(ErrorCode::QueueFull, "queue", "queue capacity reached")
        })?;
        let run = Run {
            id: id("run"),
            provider: account.provider.clone(),
            state: "queued".into(),
            request,
            result: None,
            error: None,
            created_at: now_ms(),
            updated_at: now_ms(),
        };
        // Shutdown sets stopping before taking this lock. Recheck while holding
        // it so every accepted run is either rejected or included in cancellation.
        let mut controls = self.controls.lock().map_err(ServiceError::storage)?;
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ServiceError::invalid("host is stopping"));
        }
        if self.web_history_active(&run.request.account_id)? {
            return Err(ServiceError::invalid(
                "web history cleanup is active; wait for it to finish before starting a turn",
            ));
        }
        if let Some(existing) = self.store.accept(&run)? {
            return Ok(existing);
        }
        self.run_bus.start(&run.id);
        let cancel = CancelToken::new();
        controls.insert(run.id.clone(), cancel.clone());
        drop(controls);
        if let Err(err) = self.record_run_event(&run.id, "queued", json!({})) {
            self.controls.lock().unwrap().remove(&run.id);
            self.run_bus.discard(&run.id);
            return Err(err);
        }
        let service = self.clone();
        let run_id = run.id.clone();
        tokio::spawn(async move {
            service.execute(run, account, cancel, admission).await;
        });
        Ok(run_id)
    }
    pub(crate) fn session_gate(&self, id: &str) -> Arc<Semaphore> {
        let mut gates = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        gates.retain(|_, gate| gate.strong_count() > 0);
        if let Some(gate) = gates.get(id).and_then(std::sync::Weak::upgrade) {
            return gate;
        }
        let gate = Arc::new(Semaphore::new(1));
        gates.insert(id.into(), Arc::downgrade(&gate));
        gate
    }

    async fn acquire_turn_permits(
        &self,
        account: &Account,
        request: &TurnRequest,
        cancel: &CancelToken,
        deadline: Instant,
    ) -> Result<TurnPermits> {
        let transport = self.backend.provider_transport(&account.provider);
        let acquiring = async {
            // Wait for this conversation before consuming a shared Worker slot.
            let session = if let Some(id) = request.session_id.as_deref() {
                Some(
                    self.session_gate(id)
                        .acquire_owned()
                        .await
                        .map_err(ServiceError::storage)?,
                )
            } else {
                None
            };
            let (browser, worker) = if transport == ProviderTransport::Api {
                let api_permit = self
                    .api_concurrency
                    .clone()
                    .acquire_owned()
                    .await
                    .map_err(ServiceError::storage)?;
                (None, Some(api_permit))
            } else {
                let worker = if request.mode == SessionMode::Temporary {
                    let gate = {
                        let mut workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
                        workers
                            .entry(account.id.clone())
                            .or_insert_with(|| {
                                Arc::new(Semaphore::new(
                                    crate::tab_pool::TabPoolConfig::load(Some(&self.store))
                                        .worker_tabs,
                                ))
                            })
                            .clone()
                    };
                    Some(gate.acquire_owned().await.map_err(ServiceError::storage)?)
                } else {
                    None
                };
                let browser = Some(self.browser_manager.gate(&account.id).read_owned().await);
                (browser, worker)
            };
            let account = self
                .account_gate(&account.id)
                .lock
                .clone()
                .read_owned()
                .await;
            Ok(TurnPermits {
                _browser: browser,
                _account: account,
                _session: session,
                _worker: worker,
            })
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ServiceError::new(
                ErrorCode::Cancelled, "queue", "request cancelled while queued",
            )),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => Err(ServiceError::new(
                ErrorCode::DeadlineExceeded, "queue", "queue deadline exceeded",
            )),
            permits = acquiring => permits,
        }
    }
    fn prepare_run_session(
        &self,
        account: &Account,
        worker_run: &mut Run,
        request: &mut TurnRequest,
        session_permit: &mut Option<OwnedSemaphorePermit>,
    ) -> Result<Session> {
        let gate = self.account_gate(&account.id);
        let _preparation = gate.preparation.lock().map_err(ServiceError::storage)?;
        let tools = digest(
            serde_json::to_vec(&json!({
                "tools": worker_run.request.tools,
                "choice": worker_run.request.tool_choice,
                "parallel": worker_run.request.parallel_tool_calls,
                "output_hint": worker_run.request.output_token_hint,
                "temperature": worker_run.request.temperature,
                "top_p": worker_run.request.top_p,
                "stop": worker_run.request.stop,
                "response_format": worker_run.request.response_format,
            }))
            .map_err(ServiceError::storage)?
            .as_slice(),
        );
        let mut reuse = request.reuse_scope.is_some()
            && request.session_id.is_none()
            && request.mode == SessionMode::Chat
            && request.artifacts.is_empty()
            && !request.generate_image;
        let mut known = self.store.sessions_for_account(&account.id)?;
        if reuse {
            let candidates: Vec<_> = known
                .iter()
                .filter(|s| {
                    s.account_id == account.id
                        && s.provider == account.provider
                        && s.state == SessionState::Ready
                        && s.reuse_scope == request.reuse_scope
                        && request
                            .model
                            .as_ref()
                            .is_none_or(|model| s.model.as_ref() == Some(model))
                        && s.thinking == request.thinking
                        && s.tool_digest == tools
                        && now_ms() - s.last_used < 30 * 60 * 1000
                        && exact_history_prefix(&s.history, &request.messages)
                })
                .collect();
            if candidates.len() == 1 {
                let session = candidates[0];
                // An explicit request can have reserved this ready session while
                // waiting for the account gate. Never race or evict its turn.
                if let Ok(permit) = self.session_gate(&session.id).try_acquire_owned() {
                    *session_permit = Some(permit);
                    let skipped = session.history.len();
                    request.messages.drain(..skipped);
                    request.session_id = Some(session.id.clone());
                    request.omit_tool_contract = true;
                    self.record_run_event(
                        &worker_run.id,
                        "cache_hit",
                        json!({"session_id": session.id, "skipped_messages": skipped}),
                    )?;
                }
            }
            request.retention = SessionRetention::Retain;
            if request.session_id.is_none() {
                // Keep at most two provider cache tabs per account; explicit user sessions are never evicted.
                let count = known
                    .iter()
                    .filter(|s| {
                        s.account_id == account.id && s.reuse_scope.is_some() && !s.is_inactive()
                    })
                    .count();
                if count >= 2 {
                    let mut idle = known
                        .iter_mut()
                        .filter(|s| {
                            s.account_id == account.id
                                && s.reuse_scope.is_some()
                                && !s.is_inactive()
                                && s.state != SessionState::Running
                        })
                        .collect::<Vec<_>>();
                    idle.sort_by_key(|s| s.last_used);
                    let evictable = idle.into_iter().find_map(|session| {
                        self.session_gate(&session.id)
                            .try_acquire_owned()
                            .ok()
                            .map(|permit| (session, permit))
                    });
                    if let Some((old, _permit)) = evictable {
                        self.backend.close(account, old)?;
                        old.target_id = None;
                        old.state = SessionState::Closed;
                        clear_unneeded_session_history(old);
                        self.store.put("local", "session", &old.id, old)?;
                    } else {
                        // Both retained cache conversations are in use. Run this
                        // independent request without retaining a third cache entry.
                        reuse = false;
                        request.reuse_scope = None;
                        request.retention = SessionRetention::Ephemeral;
                    }
                }
            }
        }
        let transport = self.backend.provider_transport(&account.provider);
        let mut session = if let Some(id) = &request.session_id {
            let s: Session = self.store.get("local", "session", id)?;
            if s.account_id != account.id
                || s.provider != account.provider
                || s.mode != request.mode
            {
                return Err(ServiceError::invalid(
                    "session ownership, provider, mode, or state mismatch",
                ));
            }
            if !s.is_continuable() {
                return Err(uncontinuable_session_error(&s, "prepare"));
            }
            s
        } else {
            Session {
                id: id("session"),
                provider: account.provider.clone(),
                account_id: account.id.clone(),
                transport,
                mode: worker_run.request.mode,
                target_id: None,
                remote_url: None,
                remote_session_id: None,
                history: vec![],
                state: SessionState::Ready,
                model: None,
                thinking: None,
                tool_digest: tools.clone(),
                remote_turns: 0,
                last_used: now_ms(),
                reuse_scope: if reuse {
                    request.reuse_scope.clone()
                } else {
                    None
                },
            }
        };
        // A relay continuation may arrive with an explicit session. Verify the
        // retained contract before omitting it, just as for prefix reuse.
        if request.session_id.is_some()
            && session.tool_digest == tools
            && (session.remote_turns > 0 || !session.history.is_empty())
        {
            request.omit_tool_contract = true;
        }
        // Changing a tool contract is explicit in the next prompt, never silently cached.
        session.tool_digest = tools;
        session.state = SessionState::Running;
        worker_run.state = "preparing".into();
        self.store.put("local", "run", &worker_run.id, worker_run)?;
        self.store.put("local", "session", &session.id, &session)?;
        self.record_run_event(&worker_run.id, "session", json!({"session_id": session.id}))?;
        Ok(session)
    }
    fn finalize_run_session(
        &self,
        account: &Account,
        worker_run: &Run,
        request: &TurnRequest,
        session: &mut Session,
        result: &Result<TurnResult>,
    ) -> Result<()> {
        let gate = self.account_gate(&account.id);
        let _preparation = gate.preparation.lock().map_err(ServiceError::storage)?;
        let transport = self.backend.provider_transport(&account.provider);
        if let Ok(value) = result {
            session.state = SessionState::Ready;
            let mut turn_messages = request.messages.clone();
            if transport == ProviderTransport::Api && !request.artifacts.is_empty() {
                let existing: std::collections::HashSet<&str> = turn_messages
                    .iter()
                    .flat_map(|m| m.blocks.iter())
                    .filter_map(|b| match b {
                        Block::Artifact { artifact_id } => Some(artifact_id.as_str()),
                        _ => None,
                    })
                    .collect();
                let missing: Vec<Block> = request
                    .artifacts
                    .iter()
                    .filter(|id| !existing.contains(id.as_str()))
                    .cloned()
                    .map(|artifact_id| Block::Artifact { artifact_id })
                    .collect();
                if !missing.is_empty() {
                    if let Some(last_user) = turn_messages
                        .iter_mut()
                        .rev()
                        .find(|m| matches!(m.role, Role::User))
                    {
                        last_user.blocks.extend(missing);
                    } else {
                        turn_messages.push(Message {
                            role: Role::User,
                            blocks: missing,
                        });
                    }
                }
            }
            session.history.extend(turn_messages);
            let mut blocks = Vec::new();
            for thought in &value.thoughts {
                blocks.push(Block::Thought {
                    thought: thought.clone(),
                });
            }
            blocks.push(Block::Text {
                text: value.text.clone(),
            });
            blocks.extend(
                value
                    .tool_calls
                    .iter()
                    .cloned()
                    .map(|call| Block::ToolCall { call }),
            );
            session.history.push(Message {
                role: Role::Assistant,
                blocks,
            });
            if transport == ProviderTransport::Api {
                // Direct API providers and Relay persist the resolved/normalized API model ID
                // onto `session.model` during `generate()`. Only fall back here when a backend
                // did not populate `session.model`, avoiding overwriting normalized IDs (e.g.
                // Gemini `models/` stripping) or gateway aliases (`volvox-default`), and never
                // letting an upstream SSE echo alias replace the requested model.
                if session.model.is_none() {
                    if let Some(model) = request
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
                        .or_else(|| {
                            value
                                .model
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
                        })
                    {
                        session.model = Some(model.to_owned());
                    }
                }
            } else if let Some(model) = value.model.as_ref().or(request.model.as_ref()) {
                session.model = Some(model.clone());
            }
            if let Some(thinking) = request.thinking.as_ref() {
                session.thinking = Some(thinking.clone());
            }
        } else if !session.state.is_terminated() {
            if transport == ProviderTransport::Api {
                session.state = if session.remote_turns > 0 {
                    SessionState::Ready
                } else {
                    SessionState::Closed
                };
            } else if result
                .as_ref()
                .err()
                .is_some_and(|e| e.code == ErrorCode::SessionUnavailable)
            {
                session.state = SessionState::Invalidated;
                session.target_id = None;
                clear_unneeded_session_history(session);
            } else {
                let unsubmitted_existing = session.remote_turns > 0
                    && worker_run.state != "submitted"
                    && result
                        .as_ref()
                        .err()
                        .is_none_or(|e| e.code != ErrorCode::SubmissionOutcomeUnknown);
                session.state = if unsubmitted_existing {
                    SessionState::Ready
                } else {
                    SessionState::OutcomeUnknown
                };
            }
        }
        let human_required = transport == ProviderTransport::Web
            && result.as_ref().err().is_some_and(|error| {
                matches!(
                    error.code,
                    ErrorCode::AuthRequired | ErrorCode::VerificationRequired
                )
            });
        if human_required {
            session.state = SessionState::AwaitingHuman;
            self.record_run_event(
                &worker_run.id,
                "human_required",
                json!({
                    "account_id": account.id,
                    "session_id": session.id,
                    "submission_may_have_occurred": worker_run.state == "submitted",
                    "action": "Complete verification on the daemon host, then explicitly refresh and resume."
                }),
            )?;
        }
        session.last_used = now_ms();
        // Keep the actual challenge tab available for the human. Closing it
        // here can destroy the only actionable verification screen.
        // Also release unsubmitted ephemeral sessions if prepare/upload failed
        // before sending anything, so they neither leak Chrome tabs nor fill
        // the retained session cap.
        let keep_alive_session = request.retention.should_retain_turn()
            && (result.is_ok() || session.remote_url.is_some() || worker_run.state == "submitted");
        if !human_required
            && !session.state.is_terminated()
            && !keep_alive_session
            && request.session_id.is_none()
        {
            match self.backend.close(account, session) {
                Ok(()) => {
                    session.target_id = None;
                    session.state = SessionState::Closed;
                    clear_unneeded_session_history(session);
                }
                Err(e) => {
                    session.state = SessionState::CleanupPending;
                    let _ = self.record_run_event(
                        &worker_run.id,
                        "cleanup_failed",
                        json!({"error": e}),
                    );
                }
            }
        }
        self.store.put("local", "session", &session.id, session)?;
        if let Err(error) = result {
            let next_state = if transport == ProviderTransport::Api {
                (error.code == ErrorCode::AuthRequired).then_some("auth_required")
            } else if matches!(
                error.code,
                ErrorCode::AuthRequired | ErrorCode::VerificationRequired
            ) {
                Some("awaiting_human")
            } else {
                None
            };
            if let Some(state) = next_state {
                // Reload the latest persisted account so identity/label/browser bound during
                // `generate()` are never overwritten by the pre-turn snapshot.
                let mut latest = self
                    .store
                    .get::<Account>("local", "account", &account.id)
                    .unwrap_or_else(|_| account.clone());
                latest.state = state.into();
                self.store.put("local", "account", &latest.id, &latest)?;
            }
        }
        Ok(())
    }
    async fn execute(
        self: Arc<Self>,
        mut run: Run,
        account: Account,
        cancel: CancelToken,
        _admission: OwnedSemaphorePermit,
    ) {
        let transport = self.backend.provider_transport(&account.provider);
        let first_byte_timeout = run
            .request
            .first_byte_timeout_secs
            .or_else(|| self.backend.first_byte_timeout_secs(&account.provider))
            .unwrap_or(run.request.timeout_secs);
        let queue_timeout_secs = if run.request.timeout_secs == 0 {
            first_byte_timeout.max(300)
        } else if transport == ProviderTransport::Api {
            run.request.timeout_secs.max(first_byte_timeout).max(1)
        } else {
            run.request.timeout_secs.max(1)
        };
        let deadline = Instant::now() + Duration::from_secs(queue_timeout_secs);
        let permit = match self
            .acquire_turn_permits(&account, &run.request, &cancel, deadline)
            .await
        {
            Ok(permit) => permit,
            Err(error) => {
                self.finish(&mut run, Err(error));
                return;
            }
        };
        let service = self.clone();
        let mut worker_run = run.clone();
        let attempt_account = account.clone();
        let attempt_cancel = cancel.clone();
        let result = tokio::task::spawn_blocking(move || -> Result<TurnResult> {
            let mut permits = permit;
            let current: Account = service.store.get("local", "account", &attempt_account.id)?;
            let allow_anonymous = service.backend.provider_allows_anonymous(&current.provider);
            if current.state != "ready" && !(allow_anonymous && current.state == "auth_required") {
                let code = match current.state.as_str() {
                    "auth_required" => ErrorCode::AuthRequired,
                    "disabled" => ErrorCode::InvalidRequest,
                    _ => ErrorCode::VerificationRequired,
                };
                return Err(ServiceError::new(
                    code,
                    "account",
                    "account paused while queued",
                ));
            }
            crate::protocol::validate(&worker_run.request)?;
            let mut request = worker_run.request.clone();
            let mut session = service.prepare_run_session(
                &current,
                &mut worker_run,
                &mut request,
                &mut permits._session,
            )?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if transport != ProviderTransport::Api {
                request.timeout_secs = if worker_run.request.timeout_secs == 0 {
                    0
                } else {
                    remaining.as_secs().max(1)
                };
            } else {
                request.timeout_secs = worker_run.request.timeout_secs;
            }
            let mut emit = |kind: &str, data: Value| -> Result<()> {
                if kind == "submitted" {
                    worker_run.state = "submitted".into();
                    service
                        .store
                        .put("local", "run", &worker_run.id, &worker_run)?;
                }
                service.record_run_event(&worker_run.id, kind, data)?;
                Ok(())
            };
            let result = if attempt_cancel.is_cancelled() {
                Err(ServiceError::new(
                    ErrorCode::Cancelled,
                    "queue",
                    "request cancelled during preparation",
                ))
            } else if remaining.is_zero() {
                Err(ServiceError::new(
                    ErrorCode::DeadlineExceeded,
                    "queue",
                    "deadline exceeded during preparation",
                ))
            } else {
                service.backend.generate(
                    &current,
                    &mut session,
                    &request,
                    attempt_cancel.clone(),
                    &mut emit,
                )
            };
            service.finalize_run_session(&current, &worker_run, &request, &mut session, &result)?;
            result
        })
        .await
        .unwrap_or_else(|e| {
            Err(ServiceError::new(
                ErrorCode::Internal,
                "worker",
                e.to_string(),
            ))
        });
        self.finish(&mut run, result);
    }
    fn finish(&self, run: &mut Run, result: Result<TurnResult>) {
        match result {
            Ok(result) => {
                run.state = "completed".into();
                run.result = Some(result);
            }
            Err(error) => {
                run.state = match error.code {
                    ErrorCode::Cancelled => "cancelled",
                    ErrorCode::SubmissionOutcomeUnknown => "outcome_unknown",
                    ErrorCode::VerificationRequired | ErrorCode::AuthRequired => "awaiting_human",
                    _ => "failed",
                }
                .into();
                run.error = Some(error);
            }
        }
        run.updated_at = now_ms();
        if let Err(e) = self.store.put("local", "run", &run.id, run) {
            eprintln!("persist run {}: {e}", run.id);
            run.state = "failed".into();
            run.error = Some(e);
            run.result = None;
            self.persistence_failures
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(run.id.clone(), run.clone());
        }
        let terminal_data = match (&run.result, &run.error) {
            (Some(res), None) => json!({
                "session_id": res.session_id,
                "model": res.model,
                "usage": res.usage,
                "text_chars": res.text.len(),
                "tool_calls": res.tool_calls.len(),
                "finish_reason": res.finish_reason,
            }),
            (_, Some(err)) => json!({"error": err}),
            (None, None) => json!({}),
        };
        let terminal_event = self.store.event(&run.id, &run.state, terminal_data).ok();
        self.controls.lock().unwrap().remove(&run.id);
        self.run_bus.finish(&run.id, terminal_event);
    }
    pub fn cancel(&self, id: &str) -> Result<()> {
        let _: Run = self.store.get("local", "run", id)?;
        if let Some(token) = self.controls.lock().unwrap().get(id) {
            token.cancel();
        }
        Ok(())
    }
    pub async fn wait(&self, id: &str) -> Result<Run> {
        let mut sub = self.subscribe_run(id);
        loop {
            sub.mark_seen();
            let run = self.snapshot_async(id).await?;
            if !run.is_active() {
                return Ok(run);
            }
            sub.wait().await;
        }
    }
    pub fn snapshot(&self, id: &str) -> Result<Run> {
        if let Some(run) = self
            .persistence_failures
            .lock()
            .map_err(ServiceError::storage)?
            .get(id)
            .cloned()
        {
            return Ok(run);
        }
        self.store.get("local", "run", id)
    }
    pub async fn recover_media(self: &Arc<Self>, id: &str) -> Result<Vec<String>> {
        let key = id.to_owned();
        let (session, account): (Session, Account) = self
            .store
            .blocking(move |store| {
                let session: Session = store.get("local", "session", &key)?;
                let account: Account = store.get("local", "account", &session.account_id)?;
                Ok((session, account))
            })
            .await?;
        let browser_permit = self.browser_manager.gate(&account.id).read_owned().await;
        let permit = self
            .account_gate(&session.account_id)
            .acquire_owned()
            .await
            .map_err(ServiceError::storage)?;
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let _browser_permit = browser_permit;
            let _permit = permit;
            let session: Session = service.store.get("local", "session", &session.id)?;
            let account: Account = service.store.get("local", "account", &session.account_id)?;
            if account.state != "ready" {
                return Err(ServiceError::invalid(
                    "resolve the account before downloading",
                ));
            }
            let artifacts = service.backend.media(&account, &session)?;
            service.store.event(
                &session.id,
                "artifacts_recovered",
                json!({"artifacts":artifacts}),
            )?;
            Ok(artifacts)
        })
        .await
        .map_err(ServiceError::storage)?
    }
    pub async fn close_session(self: &Arc<Self>, id: &str) -> Result<()> {
        let key = id.to_owned();
        let session: Session = self
            .store
            .blocking(move |store| store.get("local", "session", &key))
            .await?;
        let transport = if session.transport == ProviderTransport::Api {
            ProviderTransport::Api
        } else {
            self.backend.provider_transport(&session.provider)
        };
        let session_permit = self
            .session_gate(&session.id)
            .acquire_owned()
            .await
            .map_err(ServiceError::storage)?;
        let browser_permit = if transport == ProviderTransport::Api {
            None
        } else {
            Some(
                self.browser_manager
                    .gate(&session.account_id)
                    .read_owned()
                    .await,
            )
        };
        let account_permit = self
            .account_gate(&session.account_id)
            .lock
            .clone()
            .read_owned()
            .await;
        let store = self.store.clone();
        let backend = self.backend.clone();
        tokio::task::spawn_blocking(move || {
            let _session_permit = session_permit;
            let _browser_permit = browser_permit;
            let _account_permit = account_permit;
            let mut session: Session = store.get("local", "session", &session.id)?;
            let account: Account = store.get("local", "account", &session.account_id)?;
            backend.close(&account, &session)?;
            session.target_id = None;
            if session.state != SessionState::Deleted {
                session.state = SessionState::Closed;
            }
            clear_unneeded_session_history(&mut session);
            store.put("local", "session", &session.id, &session)
        })
        .await
        .map_err(ServiceError::storage)?
    }
    pub async fn close_sessions(
        self: &Arc<Self>,
        ids: &[String],
    ) -> (Vec<String>, Vec<String>, Vec<(String, ServiceError)>) {
        let mut seen = std::collections::HashSet::new();
        let mut closed = Vec::new();
        let mut skipped = Vec::new();
        let mut errors = Vec::new();
        for id in ids {
            if !seen.insert(id.clone()) {
                continue;
            }
            let key = id.clone();
            match self
                .store
                .blocking(move |store| store.get::<Session>("local", "session", &key))
                .await
            {
                Ok(session) if session.is_inactive() => {
                    skipped.push(id.clone());
                    continue;
                }
                Err(err) if err.code == ErrorCode::NotFound => {
                    skipped.push(id.clone());
                    continue;
                }
                Err(err) => {
                    errors.push((id.clone(), err));
                    continue;
                }
                Ok(_) => {}
            }
            match self.close_session(id).await {
                Ok(()) => closed.push(id.clone()),
                Err(err) if err.code == ErrorCode::NotFound => skipped.push(id.clone()),
                Err(err) => errors.push((id.clone(), err)),
            }
        }
        (closed, skipped, errors)
    }
}

fn uncontinuable_session_error(session: &Session, stage: &str) -> ServiceError {
    match session.state {
        SessionState::Closed | SessionState::Invalidated | SessionState::CleanupPending => {
            ServiceError::session_unavailable(stage, "session no longer available")
        }
        SessionState::OutcomeUnknown => ServiceError::new(
            ErrorCode::SubmissionOutcomeUnknown,
            stage,
            "session outcome is unknown; reconcile before retrying",
        ),
        _ => ServiceError::invalid("session ownership, provider, mode, or state mismatch"),
    }
}

/// Exact complete messages only. Empty text blocks are normalized because clients omit them on tool calls.
fn exact_history_prefix(history: &[Message], input: &[Message]) -> bool {
    if history.is_empty() || history.len() >= input.len() {
        return false;
    }
    fn normalized(messages: &[Message]) -> Vec<Value> {
        messages.iter().map(|m|json!({"role":m.role,"blocks":m.blocks.iter().filter(|b|!matches!(b,Block::Text{text} if text.is_empty())).collect::<Vec<_>>()})).collect()
    }
    normalized(history) == normalized(&input[..history.len()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct UnexpectedBackend(AtomicUsize);
    impl Backend for UnexpectedBackend {
        fn generate(
            &self,
            _: &Account,
            _: &mut Session,
            _: &TurnRequest,
            _: CancelToken,
            _: Emit<'_>,
        ) -> Result<TurnResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(ServiceError::invalid("unexpected backend call"))
        }
        fn close(&self, _: &Account, _: &Session) -> Result<()> {
            Ok(())
        }
    }

    fn wait_until(predicate: impl Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !predicate() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        predicate()
    }

    #[test]
    fn cache_reuse_and_eviction_respect_explicit_session_reservations() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let account = Account {
            id: default_account(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        let service = Service::new(
            store.clone(),
            Arc::new(UnexpectedBackend(AtomicUsize::new(0))),
        )
        .unwrap();
        let prepare = |mut request: TurnRequest| {
            let mut run = Run {
                id: id("test-run"),
                provider: default_provider(),
                state: "queued".into(),
                request: request.clone(),
                result: None,
                error: None,
                created_at: now_ms(),
                updated_at: now_ms(),
            };
            let mut permit = None;
            let session = service
                .prepare_run_session(&account, &mut run, &mut request, &mut permit)
                .unwrap();
            (session, request, permit)
        };
        let mut seed = TurnRequest::text("seed");
        seed.reuse_scope = Some("cache-scope".into());
        let (mut cached, _, _) = prepare(seed.clone());
        cached.state = SessionState::Ready;
        cached.history = seed.messages.clone();
        cached.history.push(Message {
            role: Role::Assistant,
            blocks: vec![Block::Text {
                text: "answer".into(),
            }],
        });
        store.put("local", "session", &cached.id, &cached).unwrap();
        let explicit = service
            .session_gate(&cached.id)
            .try_acquire_owned()
            .unwrap();
        let mut followup = seed.clone();
        followup.messages = cached.history.clone();
        followup
            .messages
            .extend(TurnRequest::text("followup").messages);
        let (mut fresh, sent, _) = prepare(followup.clone());
        assert_ne!(
            fresh.id, cached.id,
            "do not steal the explicitly reserved session"
        );
        assert_eq!(
            sent.messages.len(),
            3,
            "fallback must retain the complete history"
        );
        assert!(sent.session_id.is_none());
        fresh.state = SessionState::Ready;
        store.put("local", "session", &fresh.id, &fresh).unwrap();
        let second_explicit = service.session_gate(&fresh.id).try_acquire_owned().unwrap();
        let (uncached, sent, _) = prepare(TurnRequest {
            reuse_scope: Some("different-scope".into()),
            ..TurnRequest::text("independent")
        });
        assert!(uncached.reuse_scope.is_none());
        assert!(!sent.retention.should_retain_turn());
        for sid in [&cached.id, &fresh.id] {
            assert_eq!(
                store.get::<Session>("local", "session", sid).unwrap().state,
                SessionState::Ready
            );
        }
        drop(explicit);
        let (reused, _, implicit) = prepare(followup);
        assert_eq!(reused.id, cached.id);
        assert!(implicit.is_some());
        assert!(
            service
                .session_gate(&cached.id)
                .try_acquire_owned()
                .is_err(),
            "cache turn must hold session ownership until finalization"
        );
        drop(implicit);
        drop(second_explicit);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn preparation_deadline_finalizes_the_session_without_generating() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let account = Account {
            id: default_account(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();
        let backend = Arc::new(UnexpectedBackend(AtomicUsize::new(0)));
        let service = Service::new(store.clone(), backend.clone()).unwrap();
        let gate = service.account_gate(&account.id);
        let blocked_gate = gate.clone();
        let (started, ready) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let blocker = std::thread::spawn(move || {
            let _preparing = blocked_gate.preparation.lock().unwrap();
            started.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(3)).unwrap();
        let mut request = TurnRequest::text("expired during preparation");
        request.timeout_secs = 1;
        let id = service.submit(request).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            while gate.lock.clone().try_write_owned().is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(1100)).await;
        release.send(()).unwrap();
        blocker.join().unwrap();
        let run = service.wait(&id).await.unwrap();
        assert_eq!(run.error.unwrap().code, ErrorCode::DeadlineExceeded);
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
        let sessions = store.sessions_for_account(&account.id).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].state, SessionState::Closed);
    }

    #[tokio::test]
    async fn shutdown_rejects_submission_waiting_to_register_without_persisting_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        store
            .put(
                "local",
                "account",
                DEFAULT_ACCOUNT_ID,
                &Account {
                    id: default_account(),
                    provider: default_provider(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: false,
                },
            )
            .unwrap();
        let backend = Arc::new(UnexpectedBackend(AtomicUsize::new(0)));
        let service = Service::new(store.clone(), backend.clone()).unwrap();
        let mut request = TurnRequest::text("shutdown admission fixture");
        request.idempotency_key = Some("shutdown-admission".into());
        let (submission, reached_registration, shutdown_started) = {
            let controls = service.controls.lock().unwrap();
            let submitter = service.clone();
            let submitted = request.clone();
            let submission = tokio::task::spawn_blocking(move || submitter.submit(submitted));
            // A reserved permit proves submit passed its initial stopping check.
            // Holding controls prevents it from registering its cancellation token.
            let reached_registration = wait_until(|| service.admission.available_permits() == 31);
            let stopping = service.clone();
            let shutdown = std::thread::spawn(move || stopping.begin_shutdown());
            let shutdown_started = wait_until(|| service.stopping.load(Ordering::SeqCst));
            drop(controls);
            shutdown.join().unwrap();
            (submission, reached_registration, shutdown_started)
        };
        let result = submission.await.unwrap();
        assert!(reached_registration);
        assert!(shutdown_started);
        assert_eq!(result.unwrap_err().message, "host is stopping");
        assert!(store.list::<Run>("local", "run").unwrap().is_empty());
        assert!(store.accepted(&request).unwrap().is_none());
        assert!(service.controls.lock().unwrap().is_empty());
        assert_eq!(service.admission.available_permits(), 32);
        assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn system_tab_never_steals_chat_tabs_and_reusable_chat_never_steals_system_tab() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store
            .put(
                "local",
                "session",
                "closed-chat",
                &Session {
                    id: "closed-chat".into(),
                    provider: default_provider(),
                    account_id: "default".into(),
                    transport: ProviderTransport::Web,
                    mode: SessionMode::Chat,
                    target_id: Some("tab-chat".into()),
                    remote_url: Some("https://gemini.google.com/app/chat_abc".into()),
                    remote_session_id: None,
                    history: vec![],
                    state: SessionState::Closed,
                    model: None,
                    thinking: None,
                    tool_digest: String::new(),
                    remote_turns: 1,
                    last_used: 1,
                    reuse_scope: None,
                },
            )
            .unwrap();

        let targets_json = std::sync::Arc::new(std::sync::Mutex::new(
            json!([
                {"id":"tab-chat","type":"page","title":"Chat","url":"https://gemini.google.com/app/chat_abc","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/tab-chat"}
            ])
            .to_string(),
        ));
        let body_ref = targets_json.clone();
        let server = crate::browser_host::MockHttpServer::spawn(move |stream, _req, _port| {
            let body = body_ref.lock().unwrap().clone();
            crate::browser_host::MockHttpServer::write_json(stream, &body);
        });
        let port = server.port;

        // 1. Only a conversation tab (/app/chat_abc) exists (even after session closed):
        // find_system_gemini_target MUST return None instead of hijacking it.
        let pool = crate::tab_pool::TabPool::new();
        let route = crate::tab_pool::default_gemini_route();
        assert!(pool
            .find_system_gemini_target_for_route(&store, "default", port, &route)
            .is_none());
        assert_eq!(
            crate::tab_pool::gemini_matcher_for(&route, |m| {
                pool.find_reusable_target_for(&store, "default", port, m)
            })
            .map(|t| t.id)
            .as_deref(),
            Some("tab-chat")
        );

        // 2. Register a dedicated internal system tab at /usage:
        // find_system_gemini_target picks tab-sys while find_reusable_gemini_target excludes it.
        *targets_json.lock().unwrap() = json!([
            {"id":"tab-chat","type":"page","title":"Chat","url":"https://gemini.google.com/app/chat_abc","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/tab-chat"},
            {"id":"tab-sys","type":"page","title":"Usage","url":"https://gemini.google.com/usage","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/tab-sys"}
        ])
        .to_string();
        pool.record_system_tab_id(&store, "gemini", port, "tab-sys");
        assert_eq!(
            pool.find_system_gemini_target_for_route(&store, "gemini", port, &route)
                .map(|t| t.id)
                .as_deref(),
            Some("tab-sys")
        );
        assert_eq!(
            crate::tab_pool::gemini_matcher_for(&route, |m| {
                pool.find_reusable_target_for(&store, "gemini", port, m)
            })
            .map(|t| t.id)
            .as_deref(),
            Some("tab-chat")
        );

        // If no chat tab is left (only system tab on /app), chat reuse STILL skips tab-sys.
        *targets_json.lock().unwrap() = json!([
            {"id":"tab-sys","type":"page","title":"Gemini","url":"https://gemini.google.com/app","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/tab-sys"}
        ])
        .to_string();
        assert!(crate::tab_pool::gemini_matcher_for(&route, |m| {
            pool.find_reusable_target_for(&store, "gemini", port, m)
        })
        .is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn chat_session_with_remote_url_survives_browser_mode_invalidation_and_reopens() {
        struct ResumableChatBackend;
        impl Backend for ResumableChatBackend {
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                _: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                session.target_id = Some(format!("tab-turn-{}", session.remote_turns + 1));
                session.remote_url = Some("https://claude.ai/chat/persisted-123".into());
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: format!("turn {}", session.remote_turns),
                    tool_calls: vec![],
                    artifacts: vec![],
                    model: None,
                    elapsed_ms: 1,
                    usage: None,
                    finish_reason: None,
                    thoughts: Vec::new(),
                    timing: Default::default(),
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        store
            .put(
                "local",
                "account",
                "claude",
                &Account {
                    id: "claude".into(),
                    provider: "claude-web".into(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: false,
                },
            )
            .unwrap();
        let service = Service::new(store.clone(), Arc::new(ResumableChatBackend)).unwrap();

        let mut turn1 = TurnRequest::text("hi");
        turn1.account_id = "claude".into();
        turn1.retention = SessionRetention::Retain;
        let run1_id = service.submit(turn1).unwrap();
        assert!(wait_until(|| {
            matches!(
                store
                    .get::<Run>("local", "run", &run1_id)
                    .unwrap()
                    .state
                    .as_str(),
                "completed" | "failed"
            )
        }));
        let run1: Run = store.get("local", "run", &run1_id).unwrap();
        assert_eq!(run1.state, "completed", "{:?}", run1.error);
        let session_id = run1.result.unwrap().session_id;

        // Simulate `/account hide` restarting Chrome and clearing live tabs.
        crate::account::invalidate_account_sessions(&store, "claude").unwrap();
        let after_hide: Session = store.get("local", "session", &session_id).unwrap();
        assert_eq!(after_hide.state, SessionState::Closed);
        assert!(after_hide.target_id.is_none());
        assert_eq!(
            after_hide.remote_url.as_deref(),
            Some("https://claude.ai/chat/persisted-123")
        );

        let mut turn2 = TurnRequest::text("follow up");
        turn2.account_id = "claude".into();
        turn2.session_id = Some(session_id.clone());
        turn2.retention = SessionRetention::Retain;
        let run2_id = service.submit(turn2).unwrap();
        assert!(wait_until(|| {
            matches!(
                store
                    .get::<Run>("local", "run", &run2_id)
                    .unwrap()
                    .state
                    .as_str(),
                "completed" | "failed"
            )
        }));
        let run2: Run = store.get("local", "run", &run2_id).unwrap();
        assert_eq!(run2.state, "completed", "{:?}", run2.error);
        let res2 = run2.result.unwrap();
        assert_eq!(res2.session_id, session_id);
        assert_eq!(res2.text, "turn 2");

        let reopened: Session = store.get("local", "session", &session_id).unwrap();
        assert_eq!(reopened.state, SessionState::Ready);
        assert_eq!(reopened.remote_turns, 2);
        assert_eq!(reopened.target_id.as_deref(), Some("tab-turn-2"));
    }

    #[test]
    fn submit_rejects_explicit_session_with_mismatched_temporary_mode() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        store
            .put(
                "local",
                "account",
                DEFAULT_ACCOUNT_ID,
                &Account {
                    id: default_account(),
                    provider: default_provider(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: Vec::new(),
                    credentials_configured: false,
                },
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "chat-sess",
                &Session {
                    id: "chat-sess".into(),
                    provider: default_provider(),
                    account_id: default_account(),
                    transport: ProviderTransport::Web,
                    mode: SessionMode::Chat,
                    target_id: Some("tab-1".into()),
                    remote_url: Some("https://gemini.google.com/app/c1".into()),
                    remote_session_id: None,
                    history: vec![],
                    state: SessionState::Ready,
                    model: None,
                    thinking: None,
                    tool_digest: String::new(),
                    remote_turns: 1,
                    last_used: 1,
                    reuse_scope: None,
                },
            )
            .unwrap();
        let service =
            Service::new(store, Arc::new(UnexpectedBackend(AtomicUsize::new(0)))).unwrap();
        let mut req = TurnRequest::text("follow up with wrong mode");
        req.session_id = Some("chat-sess".into());
        req.mode = SessionMode::Temporary;
        let err = service.submit(req).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
        assert!(err
            .message
            .contains("session ownership, provider, mode, or state mismatch"));
    }

    #[tokio::test]
    async fn browser_manager_gates_are_independent_per_account() {
        let manager = BrowserManager::default();
        let gate_a = manager.gate("acct-a");
        let gate_b = manager.gate("acct-b");

        // Holding an exclusive write lock on acct-a blocks acct-a reads/writes,
        // but does NOT block acct-b reads or writes.
        let _write_a = gate_a.try_write_owned().unwrap();
        assert!(gate_a.try_read_owned().is_err());
        assert!(gate_a.try_write_owned().is_err());

        let read_b = gate_b.try_read_owned().expect("acct-b read must not block");
        let read_b2 = gate_b
            .try_read_owned()
            .expect("concurrent reads on acct-b must succeed");
        drop((read_b, read_b2));

        let _write_b = gate_b
            .try_write_owned()
            .expect("acct-b write must not block on acct-a");

        // Each account gets its own independent input_lock.
        assert!(!Arc::ptr_eq(
            &manager.input_lock("acct-a"),
            &manager.input_lock("acct-b")
        ));
    }

    #[tokio::test]
    async fn web_ui_contract_error_keeps_account_ready_and_saved_chat_resumable() {
        struct UiErrorThenOkBackend(AtomicUsize);
        impl Backend for UiErrorThenOkBackend {
            fn generate(
                &self,
                _account: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _cancel: CancelToken,
                emit: &mut dyn FnMut(&str, Value) -> Result<()>,
            ) -> Result<TurnResult> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                emit("submitted", json!({"session_id": session.id}))?;
                if n == 0 {
                    session.remote_url = Some("https://gemini.google.com/app/saved-1".into());
                    session.remote_turns = 1;
                    return Ok(TurnResult {
                        session_id: session.id.clone(),
                        text: "first ok".into(),
                        tool_calls: vec![],
                        artifacts: vec![],
                        model: request.model.clone(),
                        elapsed_ms: 1,
                        usage: None,
                        finish_reason: None,
                        thoughts: Vec::new(),
                        timing: Default::default(),
                    });
                }
                if n == 1 {
                    return Err(ServiceError::new(
                        ErrorCode::UiContractChanged,
                        "generate",
                        "UI contract changed: composer is not empty or ready",
                    ));
                }
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "resumed ok".into(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    model: request.model.clone(),
                    elapsed_ms: 1,
                    usage: None,
                    finish_reason: None,
                    thoughts: Vec::new(),
                    timing: Default::default(),
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "default".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: false,
        };
        store.put("local", "account", "default", &account).unwrap();
        let service = Service::new(
            store.clone(),
            Arc::new(UiErrorThenOkBackend(AtomicUsize::new(0))),
        )
        .unwrap();

        let mut req1 = TurnRequest::text("turn 1");
        req1.retention = SessionRetention::Retain;
        let run1 = service.wait(&service.submit(req1).unwrap()).await.unwrap();
        assert_eq!(run1.state, "completed");
        let sid = run1.result.unwrap().session_id;

        // Turn 2 fails with a per-turn UiContractChanged error.
        let mut req2 = TurnRequest::text("turn 2");
        req2.session_id = Some(sid.clone());
        req2.retention = SessionRetention::Retain;
        let run2 = service.wait(&service.submit(req2).unwrap()).await.unwrap();
        assert_eq!(run2.state, "failed");

        // Account must remain "ready" (not poisoned to "adapter_error").
        let after_err: Account = store.get("local", "account", "default").unwrap();
        assert_eq!(after_err.state, "ready");

        // Turn 3 can immediately resume the same saved Chat session without losing context.
        let mut req3 = TurnRequest::text("turn 3");
        req3.session_id = Some(sid.clone());
        req3.retention = SessionRetention::Retain;
        let run3 = service.wait(&service.submit(req3).unwrap()).await.unwrap();
        assert_eq!(run3.state, "completed");
        assert_eq!(run3.result.unwrap().session_id, sid);
    }

    #[tokio::test]
    async fn live_temp_session_resumes_after_rate_limit_without_cooling_down_account() {
        struct RateLimitThenOkBackend(AtomicUsize);
        impl Backend for RateLimitThenOkBackend {
            fn generate(
                &self,
                _account: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _cancel: CancelToken,
                emit: &mut dyn FnMut(&str, Value) -> Result<()>,
            ) -> Result<TurnResult> {
                let n = self.0.fetch_add(1, Ordering::SeqCst);
                emit("submitted", json!({"session_id": session.id}))?;
                if n == 0 {
                    session.target_id = Some("live-temp-tab-1".into());
                    session.remote_turns = 1;
                    return Ok(TurnResult {
                        session_id: session.id.clone(),
                        text: "temp turn 1 ok".into(),
                        tool_calls: vec![],
                        artifacts: vec![],
                        model: request.model.clone(),
                        elapsed_ms: 1,
                        usage: None,
                        finish_reason: None,
                        thoughts: Vec::new(),
                        timing: Default::default(),
                    });
                }
                if n == 1 {
                    return Err(ServiceError::new(
                        ErrorCode::RateLimited,
                        "generate",
                        "quota exceeded; try again later",
                    ));
                }
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "temp turn 3 resumed ok".into(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    model: request.model.clone(),
                    elapsed_ms: 1,
                    usage: None,
                    finish_reason: None,
                    thoughts: Vec::new(),
                    timing: Default::default(),
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "default".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: false,
        };
        store.put("local", "account", "default", &account).unwrap();
        let service = Service::new(
            store.clone(),
            Arc::new(RateLimitThenOkBackend(AtomicUsize::new(0))),
        )
        .unwrap();

        let mut req1 = TurnRequest::text("temp 1");
        req1.mode = SessionMode::Temporary;
        req1.retention = SessionRetention::Retain;
        let run1 = service.wait(&service.submit(req1).unwrap()).await.unwrap();
        assert_eq!(run1.state, "completed");
        let sid = run1.result.unwrap().session_id;

        // Turn 2 hits RateLimited while the browser tab stays alive.
        let mut req2 = TurnRequest::text("temp 2");
        req2.mode = SessionMode::Temporary;
        req2.session_id = Some(sid.clone());
        req2.retention = SessionRetention::Retain;
        let run2 = service.wait(&service.submit(req2).unwrap()).await.unwrap();
        assert_eq!(run2.state, "failed");

        // Account must remain "ready" (not locked as "cooling_down").
        let after_rl: Account = store.get("local", "account", "default").unwrap();
        assert_eq!(after_rl.state, "ready");

        // Once quota refills, Turn 3 can continue the same live Temp tab!
        let mut req3 = TurnRequest::text("temp 3");
        req3.mode = SessionMode::Temporary;
        req3.session_id = Some(sid.clone());
        req3.retention = SessionRetention::Retain;
        let run3 = service.wait(&service.submit(req3).unwrap()).await.unwrap();
        assert_eq!(run3.state, "completed");
        assert_eq!(run3.result.unwrap().session_id, sid);
    }

    #[tokio::test]
    async fn retained_sessions_without_reuse_scope_are_never_evicted_at_three_concurrent_tuis() {
        struct CountingCloseBackend(Arc<AtomicUsize>);
        impl Backend for CountingCloseBackend {
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                _: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                session.remote_turns += 1;
                session.remote_url = Some(format!("https://gemini.google.com/app/{}", session.id));
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "ok".into(),
                    tool_calls: Vec::new(),
                    artifacts: Vec::new(),
                    model: None,
                    usage: None,
                    finish_reason: None,
                    thoughts: Vec::new(),
                    elapsed_ms: 0,
                    timing: Default::default(),
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "default".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: false,
        };
        store.put("local", "account", "default", &account).unwrap();
        let closes = Arc::new(AtomicUsize::new(0));
        let service = Service::new(
            store.clone(),
            Arc::new(CountingCloseBackend(Arc::clone(&closes))),
        )
        .unwrap();

        let mut session_ids = Vec::new();
        for i in 1..=3 {
            let mut req = TurnRequest::text(format!("tui {i}"));
            req.mode = SessionMode::Chat;
            req.retention = SessionRetention::Retain;
            req.reuse_scope = None;
            let run = service.wait(&service.submit(req).unwrap()).await.unwrap();
            assert_eq!(run.state, "completed");
            session_ids.push(run.result.unwrap().session_id);
        }
        assert_eq!(
            closes.load(Ordering::SeqCst),
            0,
            "3 retained TUI sessions without reuse_scope must never trigger cache eviction"
        );
        for sid in session_ids {
            let s: Session = store.get("local", "session", &sid).unwrap();
            assert_eq!(s.state, SessionState::Ready);
        }
    }

    #[tokio::test]
    async fn service_execute_preserves_unlimited_and_long_idle_timeouts_end_to_end() {
        use std::sync::Mutex;

        type SeenTimeouts = Arc<Mutex<Vec<(u64, Option<u64>)>>>;

        struct CaptureTimeoutBackend {
            transport: ProviderTransport,
            seen: SeenTimeouts,
        }
        impl Backend for CaptureTimeoutBackend {
            fn provider_transport(&self, _provider: &str) -> ProviderTransport {
                self.transport
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                self.seen
                    .lock()
                    .unwrap()
                    .push((request.timeout_secs, request.first_byte_timeout_secs));
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "ok".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 0,
                    model: None,
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        for transport in [ProviderTransport::Api, ProviderTransport::Web] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path()).unwrap();
            let account = Account {
                id: "default".into(),
                provider: default_provider(),
                state: "ready".into(),
                identity: None,
                label: None,
                browser: None,
                api_key_env: None,
                user_field: None,
                header_names: vec![],
                credentials_configured: false,
            };
            store.put("local", "account", "default", &account).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let service = Service::new(
                store.clone(),
                Arc::new(CaptureTimeoutBackend {
                    transport,
                    seen: Arc::clone(&seen),
                }),
            )
            .unwrap();

            for (timeout_secs, fb) in [(0u64, Some(0u64)), (1800u64, Some(1800u64))] {
                let mut req = TurnRequest::text("ping");
                req.timeout_secs = timeout_secs;
                req.first_byte_timeout_secs = fb;
                let run_id = service.submit_async(req).await.unwrap();
                let run = service.wait(&run_id).await.unwrap();
                assert_eq!(
                    run.state, "completed",
                    "transport={transport:?} timeout={timeout_secs}"
                );
            }

            let recorded = seen.lock().unwrap().clone();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0], (0, Some(0)));
            if transport == ProviderTransport::Api {
                assert_eq!(recorded[1], (1800, Some(1800)));
            } else {
                assert!(recorded[1].0 > 900 && recorded[1].0 <= 1800);
                assert_eq!(recorded[1].1, Some(1800));
            }
        }
    }

    #[test]
    fn provider_backend_ssot_resolves_builtins_api_timeout_and_account_info() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let providers = ProviderRegistry::with_builtins();
        let manifest = crate::provider::ProviderManifest {
            id: "deepseek".into(),
            name: "DeepSeek".into(),
            version: "v1".into(),
            kind: "openai_compat".into(),
            default_model: Some("deepseek-chat".into()),
            capabilities: crate::provider::ProviderCapabilities {
                native_tools: true,
                streaming: true,
                ..Default::default()
            },
            openai_compat: Some(crate::provider::OpenAiCompatConfig {
                base_url: "https://api.deepseek.com/v1".into(),
                preset: Some("deepseek".into()),
                auth_mode: AuthMode::ApiKey,
                context_window: Some(128_000),
                first_byte_timeout_secs: Some(45),
                ..Default::default()
            }),
            ..Default::default()
        };
        providers.upsert_manifest(manifest).unwrap();

        let backend = Arc::new(ProviderBackend::with_providers(
            store.clone(),
            Arc::clone(&providers),
        ));
        let service = Service::new(store.clone(), backend).unwrap();

        // Empty provider ID normalizes to DEFAULT_PROVIDER_ID (`gemini-web`).
        let default_info = service.provider_info("").expect("default provider info");
        assert_eq!(default_info.id, crate::provider::DEFAULT_PROVIDER_ID);
        assert_eq!(default_info.transport, ProviderTransport::Web);
        assert_eq!(default_info.first_byte_timeout_secs, None);

        // Runtime API provider carries custom first_byte_timeout_secs, native_tools, context_window.
        let ds_info = service.provider_info("deepseek").expect("deepseek info");
        assert_eq!(ds_info.transport, ProviderTransport::Api);
        assert!(ds_info.capabilities.native_tools);
        assert_eq!(ds_info.context_window, Some(128_000));
        assert_eq!(ds_info.first_byte_timeout_secs, Some(45));
        assert_eq!(
            service.backend.first_byte_timeout_secs("deepseek"),
            Some(45)
        );
        assert_eq!(
            service.backend.provider_transport("deepseek"),
            ProviderTransport::Api
        );
        assert!(service.list_providers().iter().any(|p| p.id == "deepseek"));

        store
            .put(
                "local",
                "account",
                "ds-acct",
                &Account {
                    id: "ds-acct".into(),
                    provider: "deepseek".into(),
                    state: "ready".into(),
                    identity: None,
                    label: None,
                    browser: None,
                    api_key_env: None,
                    user_field: None,
                    header_names: vec![],
                    credentials_configured: true,
                },
            )
            .unwrap();
        assert_eq!(service.provider_info_for_account("ds-acct"), Some(ds_info));
        assert!(service.provider_info_for_account("nonexistent").is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_session_for_api_session_does_not_stall_sibling_turns() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "api-acct".into(),
            provider: "deepseek".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: true,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();

        let close_started = Arc::new(tokio::sync::Notify::new());
        let close_release = Arc::new(std::sync::Mutex::new(false));
        let close_cvar = Arc::new(std::sync::Condvar::new());

        struct SlowCloseApiBackend {
            close_started: Arc<tokio::sync::Notify>,
            close_release: Arc<std::sync::Mutex<bool>>,
            close_cvar: Arc<std::sync::Condvar>,
        }
        impl Backend for SlowCloseApiBackend {
            fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
                (provider_id == "deepseek").then(|| crate::provider::ProviderInfo {
                    id: "deepseek".into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    transport: ProviderTransport::Api,
                    kind: "openai_compat".into(),
                    source: "runtime".into(),
                    endpoint: None,
                    default_model: "deepseek-chat".into(),
                    capabilities: crate::provider::ProviderCapabilities {
                        native_tools: true,
                        ..Default::default()
                    },
                    auth_mode: AuthMode::ApiKey,
                    preset: Some("deepseek".into()),
                    context_window: Some(128_000),
                    warnings: vec![],
                    inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                    allow_anonymous: false,
                    first_byte_timeout_secs: Some(45),
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                _: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "sibling-ok".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 1,
                    model: None,
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                self.close_started.notify_one();
                let mut done = self.close_release.lock().unwrap();
                while !*done {
                    done = self.close_cvar.wait(done).unwrap();
                }
                Ok(())
            }
        }

        let service = Service::new(
            store.clone(),
            Arc::new(SlowCloseApiBackend {
                close_started: Arc::clone(&close_started),
                close_release: Arc::clone(&close_release),
                close_cvar: Arc::clone(&close_cvar),
            }),
        )
        .unwrap();

        // Seed two API sessions on the same account.
        for sid in ["sess-closing", "sess-sibling"] {
            store
                .put(
                    "local",
                    "session",
                    sid,
                    &Session {
                        id: sid.into(),
                        provider: "deepseek".into(),
                        account_id: account.id.clone(),
                        transport: ProviderTransport::Api,
                        mode: SessionMode::Temporary,
                        target_id: None,
                        remote_url: None,
                        remote_session_id: None,
                        history: vec![],
                        state: SessionState::Ready,
                        model: None,
                        thinking: None,
                        tool_digest: String::new(),
                        remote_turns: 1,
                        last_used: now_ms(),
                        reuse_scope: None,
                    },
                )
                .unwrap();
        }

        // Start closing `sess-closing` (which blocks inside backend.close).
        let svc_close = Arc::clone(&service);
        let close_task = tokio::spawn(async move { svc_close.close_session("sess-closing").await });
        tokio::time::timeout(Duration::from_secs(2), close_started.notified())
            .await
            .expect("close_session should enter backend.close");

        // While `sess-closing` is mid-close AND even if browser_manager write lock were held,
        // a sibling turn on `sess-sibling` for the same API account must NOT stall!
        let _browser_write = service
            .browser_manager()
            .gate(&account.id)
            .write_owned()
            .await;
        let mut req = TurnRequest::text("sibling step");
        req.account_id = account.id.clone();
        req.session_id = Some("sess-sibling".into());
        req.mode = SessionMode::Temporary;
        let run_id = service.submit_async(req).await.unwrap();
        let run = tokio::time::timeout(Duration::from_secs(2), service.wait(&run_id))
            .await
            .expect("sibling turn must not stall while another API session is closing")
            .unwrap();
        assert_eq!(run.state, "completed");

        *close_release.lock().unwrap() = true;
        close_cvar.notify_all();
        close_task.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ephemeral_streaming_deltas_stay_in_memory_with_monotonic_sequences_and_post_completion_reads(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "deepseek".into(),
            provider: "deepseek".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: true,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();

        struct BurstStreamingBackend;
        impl Backend for BurstStreamingBackend {
            fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
                Some(crate::provider::ProviderInfo {
                    id: provider_id.into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    transport: ProviderTransport::Api,
                    kind: "openai_compat".into(),
                    source: "runtime".into(),
                    endpoint: None,
                    default_model: "deepseek-chat".into(),
                    capabilities: crate::provider::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    },
                    auth_mode: AuthMode::ApiKey,
                    preset: None,
                    context_window: None,
                    warnings: vec![],
                    inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                    allow_anonymous: false,
                    first_byte_timeout_secs: None,
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                _: &TurnRequest,
                _: CancelToken,
                emit: Emit<'_>,
            ) -> Result<TurnResult> {
                emit("model_info", json!({"model": "deepseek-chat"}))?;
                emit("submitted", json!({"chars": 12}))?;
                for i in 0..300 {
                    emit(
                        "thought_delta",
                        json!({"index": 0, "text": format!("t{i} ")}),
                    )?;
                    emit("text_delta", json!({"text": format!("w{i} ")}))?;
                }
                emit("stream_alive", json!({}))?;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "done".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 5,
                    model: Some("deepseek-chat".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let service = Service::new(store.clone(), Arc::new(BurstStreamingBackend)).unwrap();
        let mut req = TurnRequest::text("burst test");
        req.account_id = account.id.clone();
        let run_id = service.submit_async(req).await.unwrap();
        let run = service.wait(&run_id).await.unwrap();
        assert_eq!(run.state, "completed");

        // Paginated service.read_events returns all durable + ephemeral events in strict order.
        let mut all_events = Vec::new();
        let mut cursor = 0i64;
        loop {
            let page = service.read_events(&run_id, cursor).unwrap();
            if page.is_empty() {
                break;
            }
            for ev in page {
                assert!(
                    ev.sequence > cursor,
                    "event sequence {} must be > previous {}",
                    ev.sequence,
                    cursor
                );
                cursor = ev.sequence;
                all_events.push(ev);
            }
        }
        assert_eq!(
            all_events.iter().filter(|e| e.kind == "text_delta").count(),
            300
        );
        assert_eq!(
            all_events
                .iter()
                .filter(|e| e.kind == "thought_delta")
                .count(),
            300
        );
        assert_eq!(
            all_events
                .iter()
                .filter(|e| e.kind == "stream_alive")
                .count(),
            1
        );
        assert_eq!(all_events.first().unwrap().kind, "queued");
        assert_eq!(all_events.last().unwrap().kind, "completed");

        // events_by_kinds finds ephemeral streaming events post-completion.
        assert_eq!(
            service
                .events_by_kinds(&run_id, &["text_delta"])
                .unwrap()
                .len(),
            300
        );

        // SQLite `events` table must have ZERO ephemeral delta rows, only durable lifecycle rows.
        let persisted = store.events(&run_id, 0).unwrap();
        assert!(
            persisted
                .iter()
                .all(|e| !is_ephemeral_stream_event(&e.kind)),
            "SQLite must not persist per-token streaming deltas: {:?}",
            persisted.iter().map(|e| &e.kind).collect::<Vec<_>>()
        );
        let persisted_kinds: Vec<&str> = persisted.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            persisted_kinds,
            vec!["queued", "session", "model_info", "submitted", "completed"]
        );
        assert!(
            persisted.last().unwrap().sequence > 600,
            "terminal persisted sequence must stay strictly greater than ephemeral delta sequences"
        );
    }

    #[test]
    fn completed_run_event_cache_evicts_oldest_beyond_limit() {
        let bus = RunEventBus::default();
        for idx in 0..(MAX_RETAINED_COMPLETED_EVENT_RUNS + 5) {
            let run_id = format!("run_{idx}");
            bus.start(&run_id);
            bus.push(
                &run_id,
                Event {
                    sequence: (idx as i64) * 2 + 1,
                    run_id: run_id.clone(),
                    kind: "text_delta".into(),
                    data: json!({"text": "x"}),
                    at: 1,
                },
            );
            bus.finish(
                &run_id,
                Some(Event {
                    sequence: (idx as i64) * 2 + 2,
                    run_id: run_id.clone(),
                    kind: "completed".into(),
                    data: json!({}),
                    at: 2,
                }),
            );
        }
        assert!(
            bus.page_if_tracked("run_0", 0, 16).is_none(),
            "oldest completed runs past retention cap must be evicted"
        );
        let latest = format!("run_{}", MAX_RETAINED_COMPLETED_EVENT_RUNS + 4);
        let (events, _) = bus.page_if_tracked(&latest, 0, 16).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(bus.is_active(&latest), Some(false));
    }

    #[tokio::test]
    async fn close_session_clears_unneeded_history_and_terminal_event_is_compact() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        for (id, provider) in [("api-acc", "deepseek"), ("web-acc", "gemini-web")] {
            store
                .put(
                    "local",
                    "account",
                    id,
                    &Account {
                        id: id.into(),
                        provider: provider.into(),
                        state: "ready".into(),
                        identity: None,
                        label: None,
                        browser: None,
                        api_key_env: None,
                        user_field: None,
                        header_names: vec![],
                        credentials_configured: true,
                    },
                )
                .unwrap();
        }

        struct DualBackend {
            last_omit_contract: Mutex<Vec<bool>>,
        }
        impl Backend for DualBackend {
            fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
                let is_api = provider_id == "deepseek";
                Some(crate::provider::ProviderInfo {
                    id: provider_id.into(),
                    name: provider_id.into(),
                    version: "v1".into(),
                    transport: if is_api {
                        ProviderTransport::Api
                    } else {
                        ProviderTransport::Web
                    },
                    kind: if is_api {
                        "openai_compat".into()
                    } else {
                        "web_provider".into()
                    },
                    source: "runtime".into(),
                    endpoint: None,
                    default_model: "default".into(),
                    capabilities: crate::provider::ProviderCapabilities::default(),
                    auth_mode: if is_api {
                        AuthMode::ApiKey
                    } else {
                        AuthMode::Browser
                    },
                    preset: None,
                    context_window: None,
                    warnings: vec![],
                    inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                    allow_anonymous: false,
                    first_byte_timeout_secs: None,
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                self.last_omit_contract
                    .lock()
                    .unwrap()
                    .push(request.omit_tool_contract);
                session.remote_turns += 1;
                if session.transport == ProviderTransport::Web {
                    session.remote_url = Some("https://gemini.google.com/app/test123".into());
                }
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "LARGE_UNIQUE_SECRET_ANSWER_BODY".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 5,
                    model: Some("default".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let backend = Arc::new(DualBackend {
            last_omit_contract: Mutex::new(Vec::new()),
        });
        let service = Service::new(store.clone(), backend.clone()).unwrap();

        // 1. Temporary API session: history is cleared on close_session, and terminal event does not duplicate text.
        let mut temp_api = TurnRequest::text("temp api turn");
        temp_api.account_id = "api-acc".into();
        temp_api.mode = SessionMode::Temporary;
        temp_api.retention = SessionRetention::Retain;
        let run_id = service.submit(temp_api).unwrap();
        let finished = service.wait(&run_id).await.unwrap();
        let temp_sid = finished.result.unwrap().session_id;
        let terminal = store
            .events(&run_id, 0)
            .unwrap()
            .into_iter()
            .find(|e| e.kind == "completed")
            .unwrap();
        assert!(
            !terminal
                .data
                .to_string()
                .contains("LARGE_UNIQUE_SECRET_ANSWER_BODY"),
            "terminal event must not duplicate full result text: {}",
            terminal.data
        );
        assert_eq!(
            terminal.data["text_chars"],
            "LARGE_UNIQUE_SECRET_ANSWER_BODY".len()
        );
        service.close_session(&temp_sid).await.unwrap();
        let temp_after: Session = store.get("local", "session", &temp_sid).unwrap();
        assert_eq!(temp_after.state, SessionState::Closed);
        assert!(temp_after.history.is_empty());

        // 2. Chat API session: history preserved on close_session so can_reopen_closed() stays true.
        let mut chat_api = TurnRequest::text("chat api turn");
        chat_api.account_id = "api-acc".into();
        chat_api.mode = SessionMode::Chat;
        chat_api.retention = SessionRetention::Retain;
        let chat_api_run = service.submit(chat_api).unwrap();
        let chat_api_sid = service
            .wait(&chat_api_run)
            .await
            .unwrap()
            .result
            .unwrap()
            .session_id;
        service.close_session(&chat_api_sid).await.unwrap();
        let chat_api_after: Session = store.get("local", "session", &chat_api_sid).unwrap();
        assert!(!chat_api_after.history.is_empty());
        assert!(chat_api_after.can_reopen_closed());

        // 3. Chat Web session: history cleared on close_session, still reopenable, and reopening omits tool contract.
        let mut chat_web = TurnRequest::text("chat web turn 1");
        chat_web.account_id = "web-acc".into();
        chat_web.mode = SessionMode::Chat;
        chat_web.retention = SessionRetention::Retain;
        let web_run1 = service.submit(chat_web).unwrap();
        let web_sid = service
            .wait(&web_run1)
            .await
            .unwrap()
            .result
            .unwrap()
            .session_id;
        service.close_session(&web_sid).await.unwrap();
        let web_closed: Session = store.get("local", "session", &web_sid).unwrap();
        assert!(web_closed.history.is_empty());
        assert!(web_closed.can_reopen_closed());

        let mut chat_web2 = TurnRequest::text("chat web turn 2");
        chat_web2.account_id = "web-acc".into();
        chat_web2.mode = SessionMode::Chat;
        chat_web2.retention = SessionRetention::Retain;
        chat_web2.session_id = Some(web_sid);
        let web_run2 = service.submit(chat_web2).unwrap();
        assert_eq!(service.wait(&web_run2).await.unwrap().state, "completed");
        assert!(*backend.last_omit_contract.lock().unwrap().last().unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_session_preserves_requested_model_when_upstream_echoes_alias() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "deepseek".into(),
            provider: "deepseek".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: true,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();

        struct AliasEchoApiBackend {
            requested_models: Arc<Mutex<Vec<String>>>,
        }
        impl Backend for AliasEchoApiBackend {
            fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
                Some(crate::provider::ProviderInfo {
                    id: provider_id.into(),
                    name: "DeepSeek".into(),
                    version: "v1".into(),
                    transport: ProviderTransport::Api,
                    kind: "openai_compat".into(),
                    source: "runtime".into(),
                    endpoint: None,
                    default_model: "deepseek-chat".into(),
                    capabilities: crate::provider::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    },
                    auth_mode: AuthMode::ApiKey,
                    preset: Some("deepseek".into()),
                    context_window: None,
                    warnings: vec![],
                    inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                    allow_anonymous: false,
                    first_byte_timeout_secs: None,
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                let resolved = request
                    .model
                    .clone()
                    .or_else(|| session.model.clone())
                    .unwrap_or_else(|| "deepseek-chat".into());
                self.requested_models.lock().unwrap().push(resolved.clone());
                session.transport = ProviderTransport::Api;
                session.model = Some(resolved);
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "ok".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 1,
                    // Upstream SSE echoes a different alias (e.g. deepseek-flash)
                    model: Some("deepseek-flash".into()),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let requested_models = Arc::new(Mutex::new(Vec::new()));
        let service = Service::new(
            store.clone(),
            Arc::new(AliasEchoApiBackend {
                requested_models: Arc::clone(&requested_models),
            }),
        )
        .unwrap();

        // Step 1: default model (`request.model = None`) resolves to `deepseek-chat`.
        let mut req1 = TurnRequest::text("step 1");
        req1.account_id = "deepseek".into();
        req1.mode = SessionMode::Temporary;
        req1.retention = SessionRetention::Retain;
        let run1_id = service.submit_async(req1).await.unwrap();
        let run1 = service.wait(&run1_id).await.unwrap();
        let res1 = run1.result.unwrap();
        assert_eq!(res1.model.as_deref(), Some("deepseek-flash"));
        let sess1: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess1.model.as_deref(), Some("deepseek-chat"));

        // Step 2: continuation with `request.model = None` must still request `deepseek-chat`.
        let mut req2 = TurnRequest::text("step 2");
        req2.account_id = "deepseek".into();
        req2.session_id = Some(res1.session_id.clone());
        req2.mode = SessionMode::Temporary;
        req2.retention = SessionRetention::Retain;
        let run2_id = service.submit_async(req2).await.unwrap();
        let run2 = service.wait(&run2_id).await.unwrap();
        assert_eq!(run2.state, "completed");
        let sess2: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess2.model.as_deref(), Some("deepseek-chat"));

        // Step 3: explicit model override updates `session.model` to the requested model.
        let mut req3 = TurnRequest::text("step 3");
        req3.account_id = "deepseek".into();
        req3.session_id = Some(res1.session_id.clone());
        req3.model = Some("deepseek-reasoner".into());
        req3.mode = SessionMode::Temporary;
        req3.retention = SessionRetention::Retain;
        let run3_id = service.submit_async(req3).await.unwrap();
        let run3 = service.wait(&run3_id).await.unwrap();
        assert_eq!(run3.state, "completed");
        let sess3: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess3.model.as_deref(), Some("deepseek-reasoner"));

        assert_eq!(
            *requested_models.lock().unwrap(),
            vec![
                "deepseek-chat".to_string(),
                "deepseek-chat".to_string(),
                "deepseek-reasoner".to_string(),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn api_session_preserves_normalized_model_and_ignores_gateway_default() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let account = Account {
            id: "gemini-api".into(),
            provider: "gemini-api".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: vec![],
            credentials_configured: true,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();

        struct NormalizingApiBackend;
        impl Backend for NormalizingApiBackend {
            fn provider_info(&self, provider_id: &str) -> Option<crate::provider::ProviderInfo> {
                Some(crate::provider::ProviderInfo {
                    id: provider_id.into(),
                    name: "Gemini API".into(),
                    version: "v1".into(),
                    transport: ProviderTransport::Api,
                    kind: "gemini_api".into(),
                    source: "runtime".into(),
                    endpoint: None,
                    default_model: "gemini-2.5-pro".into(),
                    capabilities: crate::provider::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    },
                    auth_mode: AuthMode::ApiKey,
                    preset: None,
                    context_window: None,
                    warnings: vec![],
                    inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
                    allow_anonymous: false,
                    first_byte_timeout_secs: None,
                })
            }
            fn generate(
                &self,
                _: &Account,
                session: &mut Session,
                request: &TurnRequest,
                _: CancelToken,
                _: Emit<'_>,
            ) -> Result<TurnResult> {
                let raw = request
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
                    .or_else(|| {
                        session
                            .model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty() && !is_gateway_default_model(s))
                    })
                    .unwrap_or("gemini-2.5-pro");
                let normalized = raw.strip_prefix("models/").unwrap_or(raw).to_owned();
                session.transport = ProviderTransport::Api;
                session.model = Some(normalized.clone());
                session.remote_turns += 1;
                Ok(TurnResult {
                    session_id: session.id.clone(),
                    text: "ok".into(),
                    thoughts: vec![],
                    timing: StepTiming::default(),
                    tool_calls: vec![],
                    artifacts: vec![],
                    elapsed_ms: 1,
                    model: Some(normalized),
                    finish_reason: Some("stop".into()),
                    usage: None,
                })
            }
            fn close(&self, _: &Account, _: &Session) -> Result<()> {
                Ok(())
            }
        }

        let service = Service::new(store.clone(), Arc::new(NormalizingApiBackend)).unwrap();

        // Step 1: `volvox-default` must not overwrite the resolved default model.
        let mut req1 = TurnRequest::text("step 1");
        req1.account_id = "gemini-api".into();
        req1.model = Some(GATEWAY_DEFAULT_MODEL.into());
        req1.mode = SessionMode::Temporary;
        req1.retention = SessionRetention::Retain;
        let run1_id = service.submit_async(req1).await.unwrap();
        let res1 = service.wait(&run1_id).await.unwrap().result.unwrap();
        let sess1: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess1.model.as_deref(), Some("gemini-2.5-pro"));

        // Step 2: `models/` prefix must stay normalized even when re-requesting the same model.
        let mut req2 = TurnRequest::text("step 2");
        req2.account_id = "gemini-api".into();
        req2.session_id = Some(res1.session_id.clone());
        req2.model = Some("models/gemini-2.5-pro".into());
        req2.mode = SessionMode::Temporary;
        req2.retention = SessionRetention::Retain;
        let run2_id = service.submit_async(req2).await.unwrap();
        assert_eq!(service.wait(&run2_id).await.unwrap().state, "completed");
        let sess2: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess2.model.as_deref(), Some("gemini-2.5-pro"));

        // Step 3: switching to another prefixed model persists the normalized ID.
        let mut req3 = TurnRequest::text("step 3");
        req3.account_id = "gemini-api".into();
        req3.session_id = Some(res1.session_id.clone());
        req3.model = Some("models/gemini-2.5-flash".into());
        req3.mode = SessionMode::Temporary;
        req3.retention = SessionRetention::Retain;
        let run3_id = service.submit_async(req3).await.unwrap();
        assert_eq!(service.wait(&run3_id).await.unwrap().state, "completed");
        let sess3: Session = store.get("local", "session", &res1.session_id).unwrap();
        assert_eq!(sess3.model.as_deref(), Some("gemini-2.5-flash"));
    }
}
