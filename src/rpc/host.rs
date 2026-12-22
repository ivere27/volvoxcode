use super::{
    client::RpcClient, codec, host_sync, pb, stream_chunks_to_sink, ChunkPayload, ChunkStreamSpec,
    ARTIFACT_CHUNK_BYTES, MAX_ARTIFACT, MAX_MESSAGE, MAX_MESSAGE_LABEL,
};
use crate::{
    domain::*, provider::ProviderRegistry, secrets::SecretStore, service::Service, store::Store,
};
use fs2::FileExt;
use futures_util::{Stream, StreamExt};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{fmt::Write as _, fs, io::Read as _, path::Path, sync::Arc};

pub struct ProviderHostState {
    pub providers: Arc<ProviderRegistry>,
    pub(crate) logins: Arc<crate::account::login::Monitors>,
    pub usage_gates:
        std::sync::Mutex<std::collections::HashMap<String, Arc<tokio::sync::Semaphore>>>,
}

impl ProviderHostState {
    fn new(providers: Arc<ProviderRegistry>) -> Self {
        Self {
            providers,
            logins: Arc::new(crate::account::login::Monitors::default()),
            usage_gates: Default::default(),
        }
    }

    fn usage_gate(&self, id: &str) -> Arc<tokio::sync::Semaphore> {
        self.usage_gates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id.into())
            .or_insert_with(|| Arc::new(tokio::sync::Semaphore::new(1)))
            .clone()
    }
}

pub struct WorkspaceHostState {
    pub remote: Option<RpcClient>,
    pub provider_connection: Option<pb::ProviderConnection>,
    pub session_leases: Arc<super::session_leases::WorkspaceLeaseAggregator>,
}

struct FetchedProviderStatus {
    connection: pb::ProviderConnection,
    remote_status: Option<pb::HostStatus>,
}

pub enum HostRole {
    Provider(ProviderHostState),
    Workspace(WorkspaceHostState),
}

pub struct Host {
    pub service: Arc<Service>,
    pub core: Arc<crate::core::VolvoxCore>,
    pub secrets: SecretStore,
    browser_control: Arc<crate::browser_control::BrowserControlRegistry>,
    pub server_id: String,
    pub role: HostRole,
    pub _lease: Option<fs::File>,
    pub(super) cache_cancel: crate::agent::CancelToken,
    connected_clients: std::sync::OnceLock<Arc<std::sync::atomic::AtomicUsize>>,
}
impl Host {
    pub fn provider(root: &Path) -> Result<Arc<Self>> {
        let providers_dir = crate::browser_host::volvoxcode_home().join("providers");
        Self::provider_with_providers_dir(root, Some(&providers_dir))
    }

    pub fn provider_with_providers_dir(
        root: &Path,
        providers_dir: Option<&Path>,
    ) -> Result<Arc<Self>> {
        let store = Store::open(root)?;
        let lease = Self::lease(root)?;
        let providers = ProviderRegistry::with_builtins();
        if let Some(dir) = providers_dir {
            providers.load_providers_dir(dir)?;
        }
        providers.load_persisted_manifests(&store)?;
        let tab_pool = Arc::new(crate::tab_pool::TabPool::new());
        let backend = Arc::new(crate::service::WebBackend::with_providers_and_tab_pool(
            store.clone(),
            providers.clone(),
            Arc::clone(&tab_pool),
        ));
        let service = Service::with_tab_pool(store, backend, tab_pool)?;
        Self::provider_with_service(service, providers, Some(lease))
    }
    pub fn lease(root: &Path) -> Result<fs::File> {
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("host.lock"))
            .map_err(ServiceError::storage)?;
        file.try_lock_exclusive()
            .map_err(|_| ServiceError::invalid(format!(
                "another daemon owns state directory {}; connect with `vxc`, or set VOLVOXCODE_HOME for a separate daemon", root.display()
            )))?;
        Ok(file)
    }
    pub(crate) fn shared_browser_control(
        &self,
    ) -> Arc<crate::browser_control::BrowserControlRegistry> {
        Arc::clone(&self.browser_control)
    }
    pub fn provider_with_service(
        service: Arc<Service>,
        providers: Arc<ProviderRegistry>,
        lease: Option<fs::File>,
    ) -> Result<Arc<Self>> {
        Self::build(
            service,
            HostRole::Provider(ProviderHostState::new(providers)),
            lease,
            None,
        )
    }
    pub fn workspace_with_service(
        service: Arc<Service>,
        remote: Option<RpcClient>,
        lease: Option<fs::File>,
        provider_connection: Option<pb::ProviderConnection>,
    ) -> Result<Arc<Self>> {
        Self::workspace_with_shared_browser_control(
            service,
            remote,
            lease,
            provider_connection,
            None,
        )
    }
    pub(crate) fn workspace_with_shared_browser_control(
        service: Arc<Service>,
        remote: Option<RpcClient>,
        lease: Option<fs::File>,
        provider_connection: Option<pb::ProviderConnection>,
        shared_browser_control: Option<Arc<crate::browser_control::BrowserControlRegistry>>,
    ) -> Result<Arc<Self>> {
        Self::build(
            service,
            HostRole::Workspace(WorkspaceHostState {
                remote,
                provider_connection,
                session_leases: Arc::new(super::session_leases::WorkspaceLeaseAggregator::new()),
            }),
            lease,
            shared_browser_control,
        )
    }
    fn build(
        service: Arc<Service>,
        role: HostRole,
        lease: Option<fs::File>,
        shared_browser_control: Option<Arc<crate::browser_control::BrowserControlRegistry>>,
    ) -> Result<Arc<Self>> {
        if matches!(role, HostRole::Provider(_)) {
            crate::account::login::Monitors::recover(&service.store)?;
        }
        let server_id = match service.store.get::<String>("local", "host", "identity") {
            Ok(id) => id,
            Err(error) if error.code == ErrorCode::NotFound => {
                let id = id("host");
                service.store.put("local", "host", "identity", &id)?;
                id
            }
            Err(error) => return Err(error),
        };
        let secrets = SecretStore::for_home(service.store.root());
        let browser_control = shared_browser_control
            .unwrap_or_else(|| Arc::new(crate::browser_control::BrowserControlRegistry::default()));
        struct HostLeaseBridge {
            leases: Arc<super::session_leases::WorkspaceLeaseAggregator>,
            store: Store,
        }
        impl crate::core::service_backend::ProviderSessionLeaseBridge for HostLeaseBridge {
            fn on_retained_session_changed(&self) {
                self.leases.recompute(&self.store);
            }
            fn register_ephemeral_lease(&self) -> u64 {
                self.leases.register_ephemeral()
            }
            fn set_ephemeral_lease(
                &self,
                lease_id: u64,
                local_provider_session_id: Option<String>,
            ) {
                self.leases.set_ephemeral_provider_session(
                    &self.store,
                    lease_id,
                    local_provider_session_id,
                );
            }
            fn release_ephemeral_lease(&self, lease_id: u64) {
                self.leases
                    .release_ephemeral_provider_session(&self.store, lease_id);
            }
        }
        let lease_bridge: Option<
            Arc<dyn crate::core::service_backend::ProviderSessionLeaseBridge>,
        > = match &role {
            HostRole::Workspace(ws) => Some(Arc::new(HostLeaseBridge {
                leases: Arc::clone(&ws.session_leases),
                store: service.store.clone(),
            })),
            HostRole::Provider(_) => None,
        };
        let backend_factory =
            crate::core::service_backend::service_backend_factory_with_lease_bridge(
                Arc::clone(&service),
                lease_bridge,
            );
        let bridges = Arc::new(crate::core::orchestrator::RuntimeToolBridges {
            service: Arc::clone(&service),
            browser_control: Arc::clone(&browser_control),
            secrets: secrets.clone(),
        });
        let core = crate::core::VolvoxCore::new_with_bridges(
            service.store.clone(),
            backend_factory,
            Some(bridges),
        );
        let host = Arc::new(Self {
            browser_control,
            service,
            core,
            secrets,
            server_id,
            role,
            _lease: lease,
            cache_cancel: crate::agent::CancelToken::new(),
            connected_clients: std::sync::OnceLock::new(),
        });
        host.core.start_background_tasks();
        match &host.role {
            HostRole::Workspace(ws) => {
                host.service.start_chat_cleanup();
                if ws.remote.is_some() {
                    super::session_leases::spawn_provider_lease_sync(&host);
                }
            }
            HostRole::Provider(_) => {
                host.service.start_tab_reaper();
            }
        }
        if host._lease.is_some() {
            host.start_cache_maintenance();
        }
        Ok(host)
    }
    pub fn role_name(&self) -> &'static str {
        match &self.role {
            HostRole::Provider(_) => "provider",
            HostRole::Workspace(_) => "workspace",
        }
    }
    pub fn is_provider(&self) -> bool {
        matches!(self.role, HostRole::Provider(_))
    }
    pub fn is_workspace(&self) -> bool {
        matches!(self.role, HostRole::Workspace(_))
    }
    pub fn remote(&self) -> Option<&RpcClient> {
        self.workspace_state().and_then(|ws| ws.remote.as_ref())
    }
    pub fn provider_state(&self) -> Result<&ProviderHostState> {
        match &self.role {
            HostRole::Provider(state) => Ok(state),
            HostRole::Workspace(_) => Err(ServiceError::invalid(
                "provider-host operation is not supported on a workspace host",
            )),
        }
    }
    pub fn workspace_state(&self) -> Option<&WorkspaceHostState> {
        match &self.role {
            HostRole::Workspace(state) => Some(state),
            HostRole::Provider(_) => None,
        }
    }
    pub(super) fn attach_active_clients(&self, active: Arc<std::sync::atomic::AtomicUsize>) {
        let _ = self.connected_clients.set(active);
    }
    pub(super) fn expected_provider_server_id(&self) -> Option<&str> {
        self.workspace_state()
            .and_then(|ws| ws.provider_connection.as_ref())
            .map(|c| c.server_id.as_str())
    }
    pub fn shutdown(&self) {
        self.cache_cancel.cancel();
        self.core.shutdown();
        if let HostRole::Provider(provider) = &self.role {
            provider.logins.cancel_all(&self.service.store);
        }
        self.browser_control.close_all();
        self.service.begin_shutdown();
    }
    pub fn shutdown_managed_browsers(&self) {
        if !self.is_provider() {
            return;
        }
        let accounts = self
            .service
            .store
            .list::<Account>("local", "account")
            .unwrap_or_default();
        let closed_accounts = crate::browser_host::shutdown_managed_browsers(&accounts);
        for account_id in closed_accounts {
            let _ = crate::account::invalidate_account_sessions(&self.service.store, &account_id);
        }
    }
    pub fn info(&self) -> pb::HostInfo {
        let services = [
            "PlatformService",
            "ProviderService",
            "AccountService",
            "BrowserService",
            "ModelService",
            "CompletionService",
            "ArtifactService",
            "WorkspaceService",
            "SessionService",
            "InteractionService",
            "EventService",
            "TriggerService",
            "ChannelService",
        ];
        pb::HostInfo {
            server_id: self.server_id.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            platform: std::env::consts::OS.into(),
            services: services
                .into_iter()
                .map(|s| format!("volvox.v1.{s}"))
                .collect(),
            max_artifact_bytes: MAX_ARTIFACT as u32,
            max_message_bytes: MAX_MESSAGE as u32,
            role: self.role_name().into(),
        }
    }
    async fn fetch_provider_status(&self) -> Option<FetchedProviderStatus> {
        let ws = self.workspace_state()?;
        let mut status = ws.provider_connection.clone()?;
        status.connected = false;
        let Some(remote) = ws.remote.clone() else {
            status.error = "Provider daemon connection is unavailable".into();
            return Some(FetchedProviderStatus {
                connection: status,
                remote_status: None,
            });
        };
        let timeout_secs = if status.transport == "local" { 5 } else { 4 };
        match tokio::time::timeout(std::time::Duration::from_secs(timeout_secs), async {
            tokio::try_join!(
                remote.get_info(pb::Empty {}),
                remote.get_status(pb::Empty {})
            )
        })
        .await
        {
            Ok(Ok((info, cached)))
                if info.role == "provider"
                    && info.server_id == status.server_id
                    && cached.server_id == status.server_id =>
            {
                Some(FetchedProviderStatus {
                    connection: status,
                    remote_status: Some(cached),
                })
            }
            Ok(Ok(_)) => {
                status.error =
                    "Provider daemon identity changed; reconnect the workspace host".into();
                Some(FetchedProviderStatus {
                    connection: status,
                    remote_status: None,
                })
            }
            Ok(Err(error)) if error.code == ErrorCode::AuthRequired => {
                status.error =
                    "Provider daemon authentication failed; check the connection token".into();
                Some(FetchedProviderStatus {
                    connection: status,
                    remote_status: None,
                })
            }
            Ok(Err(_)) => {
                status.error = "Provider daemon connection failed".into();
                Some(FetchedProviderStatus {
                    connection: status,
                    remote_status: None,
                })
            }
            Err(_) => {
                status.error =
                    format!("Provider daemon did not respond within {timeout_secs} seconds");
                Some(FetchedProviderStatus {
                    connection: status,
                    remote_status: None,
                })
            }
        }
    }

    async fn apply_provider_status(
        &self,
        host_status: &mut pb::HostStatus,
        fetched: Option<FetchedProviderStatus>,
    ) -> Option<pb::ProviderConnection> {
        let FetchedProviderStatus {
            mut connection,
            remote_status,
        } = fetched?;
        let Some(cached) = remote_status else {
            return Some(connection);
        };
        // This only copies the daemon's stored catalog and login state.
        // Polling status never opens Chrome or discovers models.
        let sync = cached.clone();
        match self
            .service
            .store
            .blocking(move |store| host_sync::sync_provider_host_cache(&store, &sync))
            .await
        {
            Ok(()) => {
                host_status.accounts = cached.accounts;
                host_status.active_account_id = cached.active_account_id;
                host_status.providers = cached.providers;
                connection.connected = true;
                connection.connected_clients = cached.runtime.as_ref().map(|r| r.connected_clients);
                connection.error.clear();
            }
            Err(_) => {
                connection.error =
                    "Provider daemon is reachable, but its cached status could not be saved".into();
            }
        }
        Some(connection)
    }
    fn resolve_account_id(&self, raw: &str) -> Result<String> {
        if raw.trim().is_empty() {
            self.service.store.resolve_active_account_id()
        } else {
            Ok(raw.trim().to_owned())
        }
    }
    fn authorize_runtime_rpc(
        &self,
        caller: &crate::core::auth::CallerIdentity,
        path: &str,
        bytes: &[u8],
    ) -> Result<()> {
        if caller.is_admin() {
            return Ok(());
        }
        match path {
            "/volvox.v1.PlatformService/GetInfo"
            | "/volvox.v1.PlatformService/GetStatus"
            | "/volvox.v1.PlatformService/GetUsage"
            | "/volvox.v1.PlatformService/GetSubagentConfig"
            | "/volvox.v1.ProviderService/ListProviders"
            | "/volvox.v1.ProviderService/GetProvider"
            | "/volvox.v1.AccountService/ListAccounts"
            | "/volvox.v1.AccountService/GetAccountSession"
            | "/volvox.v1.AccountService/GetAccountUsage"
            | "/volvox.v1.AccountService/GetWebHistoryCleanup"
            | "/volvox.v1.ModelService/GetCatalog" => Ok(()),
            "/volvox.v1.ArtifactService/GetArtifactMeta" => {
                let req = pb::ArtifactRef::decode(bytes)
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?;
                let scope = match req.scope.as_deref() {
                    Some(s) if !s.trim().is_empty() => s.to_string(),
                    _ => self.service.store.resolve_active_account_id()?,
                };
                caller.require_artifact_scope(&scope, path)
            }
            _ => caller.require_admin(path),
        }
    }
    pub async fn dispatch(self: &Arc<Self>, path: &str, bytes: Vec<u8>) -> Result<Vec<u8>> {
        self.dispatch_as(&crate::core::auth::CallerIdentity::LocalOwner, path, bytes)
            .await
    }
    pub async fn dispatch_as(
        self: &Arc<Self>,
        caller: &crate::core::auth::CallerIdentity,
        path: &str,
        bytes: Vec<u8>,
    ) -> Result<Vec<u8>> {
        if bytes.len() > MAX_MESSAGE {
            return Err(ServiceError::invalid(format!(
                "RPC message exceeds {MAX_MESSAGE_LABEL}"
            )));
        }
        if let Some(handled) = self.dispatch_core(caller, path, &bytes).await? {
            return Ok(handled);
        }
        self.authorize_runtime_rpc(caller, path, &bytes)?;
        macro_rules! decode {
            ($t:ty) => {
                <$t>::decode(bytes.as_slice())
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?
            };
        }
        if let Some(remote) = self.remote() {
            if let Some(value) = host_sync::dispatch_remote(self, remote, path, &bytes).await? {
                return Ok(value);
            }
        }
        match path {
            "/volvox.v1.PlatformService/ManageCache" => Ok(self
                .manage_cache(decode!(pb::CacheRequest))
                .await?
                .encode_to_vec()),
            "/volvox.v1.AccountService/ClearWebHistory" => {
                let provider_state = self.provider_state()?;
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                if provider_state
                    .providers
                    .resolve(&account.provider)?
                    .as_web()
                    .is_none()
                {
                    return Err(ServiceError::new(
                        ErrorCode::UnsupportedCapability,
                        "web_history",
                        format!(
                            "provider '{}' does not support web history cleanup",
                            account.provider
                        ),
                    ));
                }
                let status = self.service.clear_web_history(&account_id)?;
                Ok(codec::web_history_to(status).encode_to_vec())
            }
            "/volvox.v1.AccountService/GetWebHistoryCleanup" => {
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let status = self.service.web_history_cleanup(&account_id)?;
                Ok(codec::web_history_to(status).encode_to_vec())
            }
            "/volvox.v1.CompletionService/CreateTurn" => {
                let request = codec::request_from(decode!(pb::TurnRequest))?;
                Ok(pb::TurnRef {
                    id: self.service.submit_async(request).await?,
                }
                .encode_to_vec())
            }
            "/volvox.v1.CompletionService/CloseProviderSession" => {
                self.service
                    .close_session(&decode!(pb::ProviderSessionRef).id)
                    .await?;
                Ok(pb::Empty {}.encode_to_vec())
            }
            "/volvox.v1.CompletionService/CloseProviderSessions" => {
                let ids = decode!(pb::CloseProviderSessionsRequest).session_ids;
                let (closed, skipped, errors) = self.service.close_sessions(&ids).await;
                Ok(pb::CloseProviderSessionsResult {
                    closed,
                    skipped,
                    errors: errors
                        .into_iter()
                        .map(|(id, err)| (id, codec::error_to(err)))
                        .collect(),
                }
                .encode_to_vec())
            }
            "/volvox.v1.CompletionService/DeleteProviderConversation" => {
                self.service
                    .delete_conversation(&decode!(pb::ProviderSessionRef).id)
                    .await?;
                Ok(pb::Empty {}.encode_to_vec())
            }
            "/volvox.v1.CompletionService/RecoverMedia" => {
                let id = decode!(pb::ProviderSessionRef).id;
                let session: Session = self.service.store.get("local", "session", &id)?;
                let ids = self.service.recover_media(&id).await?;
                let artifacts = ids
                    .into_iter()
                    .map(|id| {
                        self.service
                            .store
                            .get::<Artifact>(&session.account_id, "artifact", &id)
                            .map(codec::artifact_to)
                    })
                    .collect::<Result<_>>()?;
                Ok(pb::ArtifactList { artifacts }.encode_to_vec())
            }
            "/volvox.v1.AccountService/GetAccountUsage" => {
                let provider_state = self.provider_state()?;
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                let provider = provider_state.providers.resolve(&account.provider)?;
                if provider.as_api().is_some() {
                    let host = self.clone();
                    let account_for_task = account_id.clone();
                    return tokio::task::spawn_blocking(move || {
                        let store = &host.service.store;
                        let account: Account = store.get("local", "account", &account_for_task)?;
                        let provider = host
                            .provider_state()?
                            .providers
                            .resolve(&account.provider)?;
                        let api = provider.as_api().ok_or_else(|| {
                            ServiceError::new(
                                ErrorCode::UnsupportedCapability,
                                "usage",
                                format!(
                                    "provider '{}' does not support API quota",
                                    account.provider
                                ),
                            )
                        })?;
                        let ctx = crate::provider::ProviderContext::with_store_and_secrets(
                            store,
                            &host.secrets,
                        );
                        let mut quota =
                            api.fetch_quota(&ctx, &account, crate::agent::CancelToken::new());
                        quota.server_id = host.server_id.clone();
                        let by_provider = store
                            .usage_by_provider()
                            .unwrap_or_default()
                            .into_iter()
                            .map(codec::scoped_usage_to)
                            .collect();
                        let total = store.usage_record().ok().map(codec::usage_to);
                        Ok(pb::AccountUsage {
                            account_id: account.id,
                            provider_id: account.provider,
                            server_id: host.server_id.clone(),
                            quota: Some(pb::account_usage::Quota::Api(codec::api_quota_to(quota))),
                            by_provider,
                            total,
                        }
                        .encode_to_vec())
                    })
                    .await
                    .map_err(ServiceError::storage)?;
                }
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                if provider_state
                    .providers
                    .resolve(&account.provider)?
                    .as_web()
                    .is_none()
                {
                    return Err(ServiceError::new(
                        ErrorCode::UnsupportedCapability,
                        "usage",
                        format!(
                            "provider '{}' does not support usage lookup",
                            account.provider
                        ),
                    ));
                }
                // Usage reads on an idle Worker (or temporary overflow) tab so active chat turns
                // do not block `/usage`. Only block during sign-in, history cleanup, or lifecycle ops.
                let login_active =
                    crate::account::account_login_status(&self.service.store, &account_id)
                        .is_some_and(|v| matches!(v.state.as_str(), "waiting" | "refreshing"));
                let history_active = self.service.web_history_active(&account_id)?;
                if login_active || history_active {
                    return Err(ServiceError::new(
                        ErrorCode::QueueFull,
                        "usage",
                        "account is signing in or cleaning history; wait for it to finish, then try /usage again",
                    ));
                }
                let browser_gate = self.service.browser_manager().gate(&account_id);
                let browser_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    browser_gate.read_owned(),
                )
                .await
                .map_err(|_| {
                    ServiceError::new(
                        ErrorCode::QueueFull,
                        "usage",
                        "browser is busy; wait for the current browser operation to finish, then try /usage again",
                    )
                })?;
                let usage_gate = provider_state.usage_gate(&account_id);
                let usage_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    usage_gate.acquire_owned(),
                )
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .ok_or_else(|| {
                    ServiceError::new(
                        ErrorCode::QueueFull,
                        "usage",
                        "account is busy; wait for the current browser operation to finish, then try /usage again",
                    )
                })?;
                let host = self.clone();
                let path_owned = path.to_owned();
                let account_for_task = account_id.clone();
                let bytes_clone = bytes.clone();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    let _usage_permit = usage_permit;
                    host.account_action(&path_owned, &account_for_task, &bytes_clone)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.BrowserService/BrowserFetch" => {
                let _ = self.provider_state()?;
                let req = decode!(pb::BrowserFetchRequest);
                let account_id = self.resolve_account_id(&req.account_id)?;
                let browser_gate = self.service.browser_manager().gate(&account_id);
                let browser_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    browser_gate.read_owned(),
                )
                .await
                .map_err(|_| {
                    ServiceError::new(ErrorCode::QueueFull, "browser_fetch", "browser is busy")
                })?;
                // Browser fetch uses an isolated ephemeral tab for external pages/search
                // and is decoupled from the chat tab pool and account gate.
                let host = self.clone();
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    host.account_action(&path, &account_id, &bytes)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.BrowserService/BrowserControl" => {
                let _ = self.provider_state()?;
                let req = decode!(pb::BrowserControlRequest);
                let account_id = self.resolve_account_id(&req.account_id)?;
                let browser_gate = self.service.browser_manager().gate(&account_id);
                let browser_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    browser_gate.read_owned(),
                )
                .await
                .map_err(|_| {
                    ServiceError::new(ErrorCode::QueueFull, "browser_control", "browser is busy")
                })?;
                // Stateful browser control runs on dedicated controlled tabs, decoupled from
                // the account_gate and chat tab pool.
                let host = self.clone();
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    host.account_action(&path, &account_id, &bytes)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.ModelService/RefreshCatalog" => {
                let provider_state = self.provider_state()?;
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                let is_web = provider_state
                    .providers
                    .resolve(&account.provider)?
                    .as_web()
                    .is_some();
                if is_web {
                    let _ = provider_state
                        .logins
                        .cancel(&self.service.store, &account_id)?;
                }
                let browser_permit = if is_web {
                    let browser_gate = self.service.browser_manager().gate(&account_id);
                    Some(
                        tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            browser_gate.read_owned(),
                        )
                        .await
                        .map_err(|_| {
                            ServiceError::new(ErrorCode::QueueFull, "account", "browser is busy")
                        })?,
                    )
                } else {
                    None
                };
                let gate = self.service.account_gate(&account_id);
                let permit =
                    tokio::time::timeout(std::time::Duration::from_secs(15), gate.acquire_owned())
                        .await
                        .ok()
                        .and_then(std::result::Result::ok)
                        .ok_or_else(|| {
                            ServiceError::new(ErrorCode::QueueFull, "account", "account is busy")
                        })?;
                let usage_gate = provider_state.usage_gate(&account_id);
                let usage_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    usage_gate.acquire_owned(),
                )
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .ok_or_else(|| {
                    ServiceError::new(
                        ErrorCode::QueueFull,
                        "account",
                        "account is busy checking usage",
                    )
                })?;
                let host = self.clone();
                let path_owned = path.to_owned();
                let account_for_task = account_id.clone();
                let bytes_clone = bytes.clone();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    let _permit = permit;
                    let _usage_permit = usage_permit;
                    host.account_action(&path_owned, &account_for_task, &bytes_clone)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.AccountService/PauseAccount" => {
                let provider_state = self.provider_state()?;
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let gate = self.service.account_gate(&account_id);
                let permit = gate.try_acquire_owned().map_err(|_| {
                    ServiceError::new(ErrorCode::QueueFull, "account", "account is busy")
                })?;
                let usage_gate = provider_state.usage_gate(&account_id);
                let usage_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    usage_gate.acquire_owned(),
                )
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .ok_or_else(|| {
                    ServiceError::new(
                        ErrorCode::QueueFull,
                        "account",
                        "account is busy checking usage",
                    )
                })?;
                let host = self.clone();
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    let _usage_permit = usage_permit;
                    host.account_action(&path, &account_id, &bytes)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.AccountService/SetAccountView" => {
                let provider_state = self.provider_state()?;
                let req = decode!(pb::SetAccountViewRequest);
                let headless = codec::account_view_mode_to_headless(req.mode)?;
                let account_id = self.resolve_account_id(&req.account_id)?;
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                if provider_state
                    .providers
                    .resolve(&account.provider)?
                    .as_web()
                    .is_none()
                {
                    return Err(ServiceError::new(
                        ErrorCode::UnsupportedCapability,
                        "browser",
                        format!(
                            "provider '{}' does not support browser operations",
                            account.provider
                        ),
                    ));
                }
                crate::account::ensure_account_browser(&self.service.store, &account_id)?;
                let browser_gate = self.service.browser_manager().gate(&account_id);

                // Fast path: non-destructive hide/show (minimizing/restoring an already-running
                // GUI Chrome, or hiding when already headless/stopped) only needs a shared read
                // lock so background tasks (RefreshCatalog, chat_cleanup, /usage) and active turns
                // never block `/account hide` or `/account view`.
                if let Ok(read_permit) = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    browser_gate.read_owned(),
                )
                .await
                {
                    let host = self.clone();
                    let account_for_task = account_id.clone();
                    let in_place = tokio::task::spawn_blocking(move || {
                        let _read_permit = read_permit;
                        host.try_set_browser_mode_in_place_action(&account_for_task, headless)
                    })
                    .await
                    .map_err(ServiceError::storage)??;
                    if let Some(encoded) = in_place {
                        return Ok(encoded);
                    }
                }

                // Slow path: Chrome must be launched or restarted; acquire exclusive write lock.
                let browser_permit = match browser_gate.try_write_owned() {
                    Ok(permit) => {
                        let _ = provider_state
                            .logins
                            .cancel(&self.service.store, &account_id)?;
                        permit
                    }
                    Err(_) => {
                        let wait = if provider_state.logins.has_active(&account_id) {
                            let _ = provider_state
                                .logins
                                .cancel(&self.service.store, &account_id)?;
                            std::time::Duration::from_secs(15)
                        } else {
                            std::time::Duration::from_secs(5)
                        };
                        tokio::time::timeout(wait, browser_gate.write_owned())
                            .await
                            .map_err(|_| {
                                ServiceError::new(
                                    ErrorCode::QueueFull,
                                    "browser",
                                    "browser is busy",
                                )
                            })?
                    }
                };
                let host = self.clone();
                let path_owned = path.to_owned();
                let account_for_task = account_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    host.browser_action(&path_owned, &account_for_task, &bytes)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.AccountService/OpenLogin"
            | "/volvox.v1.AccountService/AttachBrowser"
            | "/volvox.v1.AccountService/DetachBrowser" => {
                let provider_state = self.provider_state()?;
                let raw_id = if path.ends_with("/AttachBrowser") {
                    decode!(pb::AttachBrowserRequest).account_id
                } else {
                    decode!(pb::AccountRef).account_id
                };
                let account_id = self.resolve_account_id(&raw_id)?;
                let account: Account = self.service.store.get("local", "account", &account_id)?;
                if provider_state
                    .providers
                    .resolve(&account.provider)?
                    .as_web()
                    .is_none()
                {
                    return Err(ServiceError::new(
                        ErrorCode::UnsupportedCapability,
                        "browser",
                        format!(
                            "provider '{}' does not support browser operations",
                            account.provider
                        ),
                    ));
                }
                crate::account::ensure_account_browser(&self.service.store, &account_id)?;
                let browser_gate = self.service.browser_manager().gate(&account_id);
                let browser_permit = match browser_gate.try_write_owned() {
                    Ok(permit) => {
                        let _ = provider_state
                            .logins
                            .cancel(&self.service.store, &account_id)?;
                        permit
                    }
                    Err(_) if provider_state.logins.has_active(&account_id) => {
                        let _ = provider_state
                            .logins
                            .cancel(&self.service.store, &account_id)?;
                        tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            browser_gate.write_owned(),
                        )
                        .await
                        .map_err(|_| {
                            ServiceError::new(ErrorCode::QueueFull, "browser", "browser is busy")
                        })?
                    }
                    Err(_) => {
                        return Err(ServiceError::new(
                            ErrorCode::QueueFull,
                            "browser",
                            "browser is busy",
                        ));
                    }
                };
                let host = self.clone();
                let path_owned = path.to_owned();
                let account_for_task = account_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _browser_permit = browser_permit;
                    host.browser_action(&path_owned, &account_for_task, &bytes)
                })
                .await
                .map_err(ServiceError::storage)?
            }
            "/volvox.v1.AccountService/DeleteAccount" => {
                let provider_state = self.provider_state()?;
                let req = decode!(pb::AccountRef);
                let account_id = req.account_id.trim().to_owned();
                // Verify account exists before cancelling login monitors or acquiring gates.
                let _: Account = self.service.store.get("local", "account", &account_id)?;
                let account_gate = self.service.account_gate(&account_id);
                let account_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    account_gate.acquire_owned(),
                )
                .await
                .ok()
                .and_then(std::result::Result::ok)
                .ok_or_else(|| {
                    ServiceError::new(ErrorCode::QueueFull, "account", "account is busy")
                })?;
                let _ = provider_state
                    .logins
                    .cancel(&self.service.store, &account_id)?;
                let browser_gate = self.service.browser_manager().gate(&account_id);
                let browser_permit = tokio::time::timeout(
                    std::time::Duration::from_secs(15),
                    browser_gate.write_owned(),
                )
                .await
                .map_err(|_| {
                    ServiceError::new(ErrorCode::QueueFull, "account", "browser is busy")
                })?;
                let host = self.clone();
                let id_for_task = account_id.clone();
                tokio::task::spawn_blocking(move || {
                    let _account_permit = account_permit;
                    let _browser_permit = browser_permit;
                    crate::account::delete_account(&host.service.store, &host.secrets, &id_for_task)
                })
                .await
                .map_err(ServiceError::storage)??;
                self.service.browser_manager().remove(&account_id);
                Ok(pb::Empty {}.encode_to_vec())
            }
            "/volvox.v1.ProviderService/DeleteProvider" => {
                let provider_state = self.provider_state()?;
                let req = decode!(pb::DeleteProviderRequest);
                let linked_accounts = self.service.store.accounts_for_provider(&req.id)?;
                let mut account_permits = Vec::new();
                let mut browser_permits = Vec::new();
                let mut locked_ids = std::collections::HashSet::new();
                if req.cascade_accounts {
                    for acct in &linked_accounts {
                        let acct_gate = self.service.account_gate(&acct.id);
                        let acct_permit = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            acct_gate.acquire_owned(),
                        )
                        .await
                        .ok()
                        .and_then(std::result::Result::ok)
                        .ok_or_else(|| {
                            ServiceError::new(ErrorCode::QueueFull, "provider", "account is busy")
                        })?;
                        let _ = provider_state
                            .logins
                            .cancel(&self.service.store, &acct.id)?;
                        let gate = self.service.browser_manager().gate(&acct.id);
                        let permit = tokio::time::timeout(
                            std::time::Duration::from_secs(15),
                            gate.write_owned(),
                        )
                        .await
                        .map_err(|_| {
                            ServiceError::new(ErrorCode::QueueFull, "provider", "browser is busy")
                        })?;
                        locked_ids.insert(acct.id.clone());
                        account_permits.push(acct_permit);
                        browser_permits.push(permit);
                    }
                }
                let host = self.clone();
                let removed_ids = tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
                    let _account_permits = account_permits;
                    let _browser_permits = browser_permits;
                    let store = &host.service.store;
                    let linked_accounts = store.accounts_for_provider(&req.id)?;
                    if req.cascade_accounts
                        && linked_accounts.iter().any(|acct| !locked_ids.contains(&acct.id))
                    {
                        return Err(ServiceError::new(
                            ErrorCode::QueueFull,
                            "provider",
                            "linked accounts changed while deleting provider; retry",
                        ));
                    }
                    for acct in &linked_accounts {
                        crate::account::ensure_no_active_account_runs(
                            store,
                            &acct.id,
                            "deleting provider",
                        )?;
                    }
                    if !req.cascade_accounts && !linked_accounts.is_empty() {
                        return Err(ServiceError::invalid(format!(
                            "provider '{}' has {} linked account(s); pass cascade_accounts=true (--force) to remove them",
                            req.id,
                            linked_accounts.len()
                        )));
                    }
                    host.provider_state()?.providers.unregister(&req.id)?;
                    store.delete(
                        "local",
                        crate::provider::registry::PROVIDER_STORE_KIND,
                        &req.id,
                    )?;
                    let mut removed = Vec::new();
                    if req.cascade_accounts {
                        for acct in linked_accounts {
                            crate::account::delete_account(store, &host.secrets, &acct.id)?;
                            removed.push(acct.id);
                        }
                    }
                    Ok(removed)
                })
                .await
                .map_err(ServiceError::storage)??;
                for id in removed_ids {
                    self.service.browser_manager().remove(&id);
                }
                Ok(pb::Empty {}.encode_to_vec())
            }
            "/volvox.v1.PlatformService/GetStatus" => {
                let host = self.clone();
                let path = path.to_owned();
                let bytes = bytes.to_vec();
                let local_fut =
                    tokio::task::spawn_blocking(move || host.dispatch_sync(&path, &bytes));
                let (local_res, fetched_provider) =
                    tokio::join!(local_fut, self.fetch_provider_status());
                let response = local_res.map_err(ServiceError::storage)??;
                let mut status =
                    pb::HostStatus::decode(response.as_slice()).map_err(ServiceError::storage)?;
                status.provider_connection = self
                    .apply_provider_status(&mut status, fetched_provider)
                    .await;
                Ok(status.encode_to_vec())
            }
            _ => {
                let host = self.clone();
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || host.dispatch_sync(&path, &bytes))
                    .await
                    .map_err(ServiceError::storage)?
            }
        }
    }
    fn account_action(&self, path: &str, id: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        let store = &self.service.store;
        let provider_state = self.provider_state()?;
        match path {
            "/volvox.v1.AccountService/GetAccountUsage" => {
                let account: Account = store.get("local", "account", id)?;
                let provider = provider_state.providers.resolve(&account.provider)?;
                let mut usage = crate::account::web_usage_with_store_and_tab_pool(
                    Some(store),
                    Some(&self.service.tab_pool),
                    &account,
                    provider.as_ref(),
                    crate::agent::CancelToken::new(),
                )?;
                usage.server_id = self.server_id.clone();
                let by_provider = store
                    .usage_by_provider()
                    .unwrap_or_default()
                    .into_iter()
                    .map(codec::scoped_usage_to)
                    .collect();
                let total = store.usage_record().ok().map(codec::usage_to);
                Ok(pb::AccountUsage {
                    account_id: usage.account_id.clone(),
                    provider_id: account.provider.clone(),
                    server_id: self.server_id.clone(),
                    quota: Some(pb::account_usage::Quota::Web(codec::web_usage_to(usage))),
                    by_provider,
                    total,
                }
                .encode_to_vec())
            }
            "/volvox.v1.BrowserService/BrowserFetch" => {
                let req = pb::BrowserFetchRequest::decode(bytes)
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?;
                let account: Account = store.get("local", "account", id)?;
                let browser = if provider_state
                    .providers
                    .resolve(&account.provider)
                    .is_ok_and(|p| p.as_web().is_some())
                {
                    crate::account::ensure_account_browser(store, &account.id)?
                } else {
                    crate::account::ensure_browser_tools_browser(store)?
                };
                let out = crate::account::browser_fetch(
                    &browser,
                    &req.url,
                    req.wait_ms,
                    req.max_chars as usize,
                    crate::agent::CancelToken::new(),
                )?;
                Ok(pb::BrowserFetchResponse {
                    url: out.url,
                    title: out.title,
                    text: out.text,
                }
                .encode_to_vec())
            }
            "/volvox.v1.BrowserService/BrowserControl" => {
                let req = pb::BrowserControlRequest::decode(bytes)
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?;
                let account: Account = store.get("local", "account", id)?;
                let browser = if provider_state
                    .providers
                    .resolve(&account.provider)
                    .is_ok_and(|p| p.as_web().is_some())
                {
                    crate::account::ensure_account_browser(store, &account.id)?
                } else {
                    crate::account::ensure_browser_tools_browser(store)?
                };
                let mut out = self.browser_control.execute(
                    &browser,
                    &account,
                    &req,
                    crate::agent::CancelToken::new(),
                )?;
                if let Some(shot) = out.page.as_mut().and_then(|page| page.screenshot.as_mut()) {
                    let artifact = store.artifact(
                        &account.id, &format!("{}.png", shot.id), "image/png", &shot.png, "browser",
                    ).map_err(|e| ServiceError::backend(format!("browser action completed, but screenshot storage failed: {e}; observe again before retrying the action"), false))?;
                    shot.artifact_id = artifact.id;
                    shot.png.clear();
                }
                Ok(out.encode_to_vec())
            }
            "/volvox.v1.ModelService/RefreshCatalog" => {
                let mut account: Account = store.get("local", "account", id)?;
                let provider = provider_state.providers.resolve(&account.provider)?;
                let input_lock = self.service.input_lock(id);
                let catalog = crate::account::probe_with_context(
                    store,
                    Some(&self.secrets),
                    Some(&input_lock),
                    Some(&self.service.tab_pool),
                    &mut account,
                    provider.as_ref(),
                )?;
                Ok(codec::catalog_to(id, &self.server_id, catalog).encode_to_vec())
            }
            "/volvox.v1.AccountService/PauseAccount" => {
                let mut account: Account = store.get("local", "account", id)?;
                account.state = "disabled".into();
                store.put("local", "account", id, &account)?;
                Ok(codec::account_to(account).encode_to_vec())
            }
            _ => Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "rpc",
                format!("unknown account action: {path}"),
            )),
        }
    }
    fn try_set_browser_mode_in_place_action(
        &self,
        account_id: &str,
        headless: bool,
    ) -> Result<Option<Vec<u8>>> {
        let store = &self.service.store;
        let provider_state = self.provider_state()?;
        let account: Account = store.get("local", "account", account_id)?;
        let provider = provider_state.providers.resolve(&account.provider)?;
        let Some(mut status) = crate::account::try_set_browser_mode_in_place(
            store,
            account_id,
            headless,
            provider.as_ref(),
        )?
        else {
            return Ok(None);
        };
        let browser = crate::account::ensure_account_browser(store, account_id)?;
        if !headless {
            let fresh: Account = store.get("local", "account", account_id)?;
            if !matches!(fresh.state.as_str(), "ready" | "disabled") {
                provider_state.logins.start(
                    store.clone(),
                    account_id.to_owned(),
                    browser,
                    provider,
                    self.service.browser_manager(),
                    self.service.tab_pool.clone(),
                )?;
                status = crate::account::browser_status(store, account_id)?;
            }
        }
        Ok(Some(
            codec::account_session_status_to(status).encode_to_vec(),
        ))
    }

    fn browser_action(&self, path: &str, account_id: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        let store = &self.service.store;
        let provider_state = self.provider_state()?;
        let account: Account = store.get("local", "account", account_id)?;
        let provider = provider_state.providers.resolve(&account.provider)?;
        match path {
            "/volvox.v1.AccountService/OpenLogin" => {
                crate::account::login(store, account_id, provider.as_ref())?;
                let browser = crate::account::ensure_account_browser(store, account_id)?;
                provider_state.logins.start(
                    store.clone(),
                    account_id.to_owned(),
                    browser,
                    provider,
                    self.service.browser_manager(),
                    self.service.tab_pool.clone(),
                )?;
                Ok(pb::Empty {}.encode_to_vec())
            }
            "/volvox.v1.AccountService/SetAccountView" => {
                let r = pb::SetAccountViewRequest::decode(bytes)
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?;
                let headless = codec::account_view_mode_to_headless(r.mode)?;
                let mut status = crate::account::set_browser_mode(
                    store,
                    account_id,
                    headless,
                    provider.as_ref(),
                )?;
                let browser = crate::account::ensure_account_browser(store, account_id)?;
                if !headless {
                    let fresh: Account = store.get("local", "account", account_id)?;
                    if !matches!(fresh.state.as_str(), "ready" | "disabled") {
                        provider_state.logins.start(
                            store.clone(),
                            account_id.to_owned(),
                            browser,
                            provider,
                            self.service.browser_manager(),
                            self.service.tab_pool.clone(),
                        )?;
                        status = crate::account::browser_status(store, account_id)?;
                    }
                }
                Ok(codec::account_session_status_to(status).encode_to_vec())
            }
            "/volvox.v1.AccountService/AttachBrowser" => {
                let r = pb::AttachBrowserRequest::decode(bytes).map_err(ServiceError::storage)?;
                let port = u16::try_from(r.port).map_err(ServiceError::storage)?;
                let status = crate::account::attach(store, account_id, port)?;
                Ok(codec::account_session_status_to(status).encode_to_vec())
            }
            "/volvox.v1.AccountService/DetachBrowser" => {
                let status = crate::account::detach(store, account_id)?;
                Ok(codec::account_session_status_to(status).encode_to_vec())
            }
            _ => Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "rpc",
                format!("unknown browser action: {path}"),
            )),
        }
    }
    fn dispatch_sync(&self, path: &str, bytes: &[u8]) -> Result<Vec<u8>> {
        let store = &self.service.store;
        macro_rules! decode {
            ($t:ty) => {
                <$t>::decode(bytes)
                    .map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))?
            };
        }
        macro_rules! reply {
            ($value:expr) => {
                Ok($value.encode_to_vec())
            };
        }
        match path {
            "/volvox.v1.PlatformService/GetInfo" => reply!(self.info()),
            "/volvox.v1.PlatformService/GetUsage" => {
                reply!(codec::usage_to(store.usage_record()?))
            }
            "/volvox.v1.PlatformService/GetStatus" => {
                let active_account_id = store.resolve_active_account_id().ok();
                let account_list = store.list::<Account>("local", "account")?;
                let mut db_snapshot = store.status_db_snapshot(self.is_workspace())?;
                // Only provider hosts (or standalone workspace hosts without a provider)
                // own local Chrome CDP instances; connected workspace hosts immediately
                // receive authoritative `browser_active` from the provider host.
                let probe_local_browsers = !self.is_workspace() || self.remote().is_none();
                let accounts = account_list
                    .into_iter()
                    .map(|a| {
                        let catalog = db_snapshot.catalogs.remove(&a.id).unwrap_or_default();
                        let observed = db_snapshot
                            .runtime_selections
                            .remove(&a.id)
                            .unwrap_or_default();
                        let selected_model = observed.model.or_else(|| {
                            catalog
                                .models
                                .iter()
                                .find(|m| m.selected)
                                .map(|m| m.display_name().to_owned())
                        });
                        let active = active_account_id.as_deref() == Some(a.id.as_str());
                        let browser_active = probe_local_browsers
                            && a.browser
                                .as_ref()
                                .is_some_and(crate::browser_host::is_browser_active_fast);
                        let login = db_snapshot
                            .account_logins
                            .remove(&a.id)
                            .flatten()
                            .map(codec::login_status_to);
                        Ok(pb::AccountStatus {
                            id: a.id.clone(),
                            provider: a.provider,
                            state: a.state,
                            identity: a.identity,
                            label: a.label,
                            active,
                            selected_model,
                            browser: a.browser.map(codec::account_browser_to),
                            browser_active,
                            login,
                            catalog: Some(codec::catalog_to(&a.id, &self.server_id, catalog)),
                            api_key_env: a.api_key_env,
                            header_names: a.header_names,
                            credentials_configured: a.credentials_configured,
                        })
                    })
                    .collect::<Result<_>>()?;
                let runtime = self
                    .connected_clients
                    .get()
                    .map(|counter| pb::RuntimeStatus {
                        connected_clients: counter
                            .load(std::sync::atomic::Ordering::Relaxed)
                            .try_into()
                            .unwrap_or(u32::MAX),
                        ..Default::default()
                    });
                let providers = match &self.role {
                    HostRole::Provider(provider) => provider.providers.list(),
                    HostRole::Workspace(_) => {
                        if db_snapshot.cached_providers.is_empty() {
                            self.service.list_providers()
                        } else {
                            db_snapshot.cached_providers
                        }
                    }
                };
                reply!(pb::HostStatus {
                    runtime,
                    active_runs: self.core.orchestrator.active_run_count(),
                    pending_interactions: db_snapshot.pending_interactions,
                    server_id: self.server_id.clone(),
                    usage: Some(codec::usage_to(db_snapshot.usage)),
                    accounts,
                    active_account_id,
                    providers: providers.into_iter().map(codec::provider_info_to).collect(),
                    provider_connection: None,
                    chat_cleanup: Some(codec::chat_cleanup_to(
                        crate::service::cleanup::summarize_payloads(
                            &db_snapshot.chat_cleanup_payloads,
                        )?
                    )),
                    sandbox: Some(crate::agent::sandbox::probe_host_sandbox()),
                })
            }
            "/volvox.v1.PlatformService/Shutdown" => {
                self.shutdown();
                reply!(pb::Empty {})
            }
            "/volvox.v1.ProviderService/ListProviders" => reply!(pb::ProviderList {
                providers: self
                    .provider_state()?
                    .providers
                    .list()
                    .into_iter()
                    .map(codec::provider_info_to)
                    .collect(),
            }),
            "/volvox.v1.ProviderService/GetProvider" => {
                let r = decode!(pb::ProviderRef);
                let provider = self.provider_state()?.providers.resolve(&r.id)?;
                reply!(codec::provider_info_to(provider.info()))
            }
            "/volvox.v1.ProviderService/UpsertProvider" => {
                let provider_state = self.provider_state()?;
                let req = decode!(pb::UpsertProviderRequest);
                let reg = req
                    .provider
                    .ok_or_else(|| ServiceError::invalid("provider config is required"))?;
                let mut manifest = codec::provider_manifest_from(reg);
                if let Ok(prev) = store.get::<crate::provider::ProviderManifest>(
                    "local",
                    crate::provider::registry::PROVIDER_STORE_KIND,
                    &manifest.id,
                ) {
                    if let (Some(api), Some(prev_api)) =
                        (manifest.openai_compat.as_mut(), prev.openai_compat)
                    {
                        let same_preset = api.preset.is_none() || api.preset == prev_api.preset;
                        if api.base_url.trim().is_empty() && same_preset {
                            api.base_url = prev_api.base_url;
                        }
                        if api.preset.is_none() {
                            api.preset = prev_api.preset;
                        }
                        if api.auth_mode == AuthMode::Unspecified {
                            api.auth_mode = prev_api.auth_mode;
                        }
                        if api.default_api_key_env.is_none() && same_preset {
                            api.default_api_key_env = prev_api.default_api_key_env;
                        }
                        if api.api_key_header.is_none() {
                            api.api_key_header = prev_api.api_key_header;
                        }
                        if api.headers.is_empty() && same_preset {
                            api.headers = prev_api.headers;
                        }
                        if api.static_models.is_empty() && same_preset {
                            api.static_models = prev_api.static_models;
                        }
                        if api.wire_api.trim().is_empty() {
                            api.wire_api = prev_api.wire_api;
                        }
                        if api.max_tokens.is_none() {
                            api.max_tokens = prev_api.max_tokens;
                        }
                        if api.context_window.is_none() {
                            api.context_window = prev_api.context_window;
                        }
                        if api.connect_timeout_secs.is_none() {
                            api.connect_timeout_secs = prev_api.connect_timeout_secs;
                        }
                        if api.first_byte_timeout_secs.is_none() && same_preset {
                            api.first_byte_timeout_secs = prev_api.first_byte_timeout_secs;
                        }
                        if api.dialect.is_none() && same_preset {
                            api.dialect = prev_api.dialect;
                        }
                    } else if let (Some(api), Some(prev_api)) =
                        (manifest.anthropic_api.as_mut(), prev.anthropic_api)
                    {
                        if api.base_url.trim().is_empty() {
                            api.base_url = prev_api.base_url;
                        }
                        if api.auth_mode == AuthMode::Unspecified {
                            api.auth_mode = prev_api.auth_mode;
                        }
                        if api.default_api_key_env.is_none() {
                            api.default_api_key_env = prev_api.default_api_key_env;
                        }
                        if api.anthropic_version.is_none() {
                            api.anthropic_version = prev_api.anthropic_version;
                        }
                        if api.headers.is_empty() {
                            api.headers = prev_api.headers;
                        }
                        if api.static_models.is_empty() {
                            api.static_models = prev_api.static_models;
                        }
                        if api.max_tokens.is_none() {
                            api.max_tokens = prev_api.max_tokens;
                        }
                        if api.context_window.is_none() {
                            api.context_window = prev_api.context_window;
                        }
                        if api.connect_timeout_secs.is_none() {
                            api.connect_timeout_secs = prev_api.connect_timeout_secs;
                        }
                        if api.first_byte_timeout_secs.is_none() {
                            api.first_byte_timeout_secs = prev_api.first_byte_timeout_secs;
                        }
                        if api.extra_body_json.is_none() {
                            api.extra_body_json = prev_api.extra_body_json;
                        }
                    } else if let (Some(api), Some(prev_api)) =
                        (manifest.gemini_api.as_mut(), prev.gemini_api)
                    {
                        if api.base_url.trim().is_empty() {
                            api.base_url = prev_api.base_url;
                        }
                        if api.auth_mode == AuthMode::Unspecified {
                            api.auth_mode = prev_api.auth_mode;
                        }
                        if api.default_api_key_env.is_none() {
                            api.default_api_key_env = prev_api.default_api_key_env;
                        }
                        if api.api_key_header.is_none() {
                            api.api_key_header = prev_api.api_key_header;
                        }
                        if api.headers.is_empty() {
                            api.headers = prev_api.headers;
                        }
                        if api.static_models.is_empty() {
                            api.static_models = prev_api.static_models;
                        }
                        if api.max_tokens.is_none() {
                            api.max_tokens = prev_api.max_tokens;
                        }
                        if api.context_window.is_none() {
                            api.context_window = prev_api.context_window;
                        }
                        if api.connect_timeout_secs.is_none() {
                            api.connect_timeout_secs = prev_api.connect_timeout_secs;
                        }
                        if api.first_byte_timeout_secs.is_none() {
                            api.first_byte_timeout_secs = prev_api.first_byte_timeout_secs;
                        }
                        if api.extra_body_json.is_none() {
                            api.extra_body_json = prev_api.extra_body_json;
                        }
                    }
                }
                let info = provider_state.providers.upsert_manifest_with_persist(
                    manifest.clone(),
                    |m| {
                        store.put(
                            "local",
                            crate::provider::registry::PROVIDER_STORE_KIND,
                            &m.id,
                            m,
                        )
                    },
                )?;
                if req.ensure_default_account || req.initial_credentials.is_some() || req.set_active
                {
                    let creds = req.initial_credentials.map(codec::account_credentials_from);
                    let api_key_env = creds.as_ref().and_then(|c| c.api_key_env.clone());
                    let user_field = creds.as_ref().and_then(|c| c.user_field.clone());
                    let existing_id = store
                        .accounts_for_provider(&manifest.id)?
                        .into_iter()
                        .next()
                        .map(|a| a.id);
                    crate::account::upsert_account(
                        store,
                        &self.secrets,
                        &provider_state.providers,
                        &manifest.id,
                        existing_id.as_deref(),
                        None,
                        None,
                        api_key_env.as_deref(),
                        user_field.as_deref(),
                        creds,
                        req.set_active,
                    )?;
                }
                reply!(codec::provider_info_to(info))
            }
            "/volvox.v1.ProviderService/TestProvider" => {
                let provider_state = self.provider_state()?;
                let req = decode!(pb::TestProviderRequest);
                let mut inline_secret: Option<crate::secrets::AccountSecret> = None;
                let (provider, account): (std::sync::Arc<dyn crate::provider::Provider>, Account) =
                    match req.target {
                        Some(pb::test_provider_request::Target::ProviderId(id)) => {
                            let provider = provider_state.providers.resolve(&id)?;
                            let account = if let Some(aid) = req.account_id.as_deref() {
                                store.get("local", "account", aid)?
                            } else {
                                store
                                    .accounts_for_provider(&id)?
                                    .into_iter()
                                    .next()
                                    .unwrap_or_else(|| Account {
                                        id: id.clone(),
                                        provider: id.clone(),
                                        state: "ready".into(),
                                        identity: None,
                                        label: None,
                                        browser: None,
                                        api_key_env: None,
                                        user_field: None,
                                        header_names: Vec::new(),
                                        credentials_configured: false,
                                    })
                            };
                            (provider, account)
                        }
                        Some(pb::test_provider_request::Target::Candidate(candidate)) => {
                            let reg = candidate.provider.ok_or_else(|| {
                                ServiceError::invalid("candidate provider required")
                            })?;
                            let manifest = codec::provider_manifest_from(reg);
                            let provider =
                            crate::provider::registry::ProviderRegistry::build_manifest_provider(
                                manifest.clone(),
                            )?;
                            let mut account = Account {
                                id: manifest.id.clone(),
                                provider: manifest.id.clone(),
                                state: "ready".into(),
                                identity: None,
                                label: None,
                                browser: None,
                                api_key_env: None,
                                user_field: None,
                                header_names: Vec::new(),
                                credentials_configured: false,
                            };
                            if let Some(creds) = candidate.initial_credentials {
                                let input = codec::account_credentials_from(creds);
                                account.api_key_env = input.api_key_env.clone();
                                account.user_field = input.user_field.clone();
                                let api_key = input
                                    .api_key
                                    .map(|s| s.trim().to_owned())
                                    .filter(|s| !s.is_empty());
                                let mut headers = std::collections::BTreeMap::new();
                                for (k, v) in input.headers {
                                    let key = k.trim();
                                    if key.is_empty()
                                        || key.contains(['\r', '\n', ':', '\0'])
                                        || v.contains(['\r', '\n', '\0'])
                                    {
                                        return Err(ServiceError::invalid(format!(
                                            "invalid credential header '{key}'"
                                        )));
                                    }
                                    headers.insert(key.to_owned(), v);
                                }
                                account.header_names = headers.keys().cloned().collect();
                                account.credentials_configured =
                                    api_key.is_some() || !headers.is_empty();
                                inline_secret =
                                    Some(crate::secrets::AccountSecret { api_key, headers });
                            }
                            (provider, account)
                        }
                        None => {
                            return Err(ServiceError::invalid("test target is required"));
                        }
                    };
                let ctx = match inline_secret.as_ref() {
                    Some(secret) => crate::provider::ProviderContext::with_inline_secret(
                        store,
                        &self.secrets,
                        secret,
                    )
                    .with_tab_pool(&self.service.tab_pool),
                    None => crate::provider::ProviderContext::with_store_and_secrets(
                        store,
                        &self.secrets,
                    )
                    .with_tab_pool(&self.service.tab_pool),
                };
                let start = std::time::Instant::now();
                let outcome = if let Some(api) = provider.as_api() {
                    api.test_connection(&ctx, &account, crate::agent::CancelToken::new())
                } else {
                    provider
                        .discover_models(&ctx, &account, crate::agent::CancelToken::new())
                        .map(|catalog| crate::provider::TestProviderReport {
                            ok: true,
                            latency_ms: start.elapsed().as_millis() as u64,
                            discovered_models: catalog
                                .models
                                .into_iter()
                                .map(|m| m.mode_id)
                                .collect(),
                            detail: "ok".into(),
                        })
                };
                let result = match outcome {
                    Ok(report) => pb::TestProviderResult {
                        ok: report.ok,
                        latency_ms: report.latency_ms,
                        discovered_models: report.discovered_models,
                        detail: report.detail,
                        error: None,
                    },
                    Err(err) => pb::TestProviderResult {
                        ok: false,
                        latency_ms: start.elapsed().as_millis() as u64,
                        discovered_models: Vec::new(),
                        detail: err.message.clone(),
                        error: Some(codec::error_to(err)),
                    },
                };
                reply!(result)
            }
            "/volvox.v1.AccountService/ListAccounts" => reply!(pb::AccountList {
                accounts: store
                    .list::<Account>("local", "account")?
                    .into_iter()
                    .map(codec::account_to)
                    .collect()
            }),
            "/volvox.v1.AccountService/EnsureProviderAccount" => {
                let provider_state = self.provider_state()?;
                let r = decode!(pb::ProviderRef);
                let account = crate::account::ensure_provider_account(
                    store,
                    &provider_state.providers,
                    &r.id,
                )?;
                reply!(codec::account_to(account))
            }
            "/volvox.v1.AccountService/UpsertAccount" => {
                let provider_state = self.provider_state()?;
                let r = decode!(pb::UpsertAccountRequest);
                let creds = r.credentials.map(codec::account_credentials_from);
                let api_key_env = creds.as_ref().and_then(|c| c.api_key_env.clone());
                let user_field = creds.as_ref().and_then(|c| c.user_field.clone());
                let account = crate::account::upsert_account(
                    store,
                    &self.secrets,
                    &provider_state.providers,
                    &r.provider,
                    r.id.as_deref(),
                    r.label.as_deref(),
                    r.identity.as_deref(),
                    api_key_env.as_deref(),
                    user_field.as_deref(),
                    creds,
                    r.set_active,
                )?;
                reply!(codec::account_to(account))
            }
            "/volvox.v1.AccountService/SetActiveAccount" => {
                let r = decode!(pb::AccountRef);
                let account = store.resolve_account_query(&r.account_id, None)?;
                store.set_active_account_id(&account.id)?;
                reply!(codec::account_to(account))
            }
            "/volvox.v1.AccountService/GetAccountSession" => {
                let account_id = self.resolve_account_id(&decode!(pb::AccountRef).account_id)?;
                let status = crate::account::browser_status(store, &account_id)?;
                reply!(codec::account_session_status_to(status))
            }
            "/volvox.v1.ModelService/GetCatalog" => {
                let raw_id = decode!(pb::AccountRef).account_id;
                let (id, record) = match self.resolve_account_id(&raw_id) {
                    Ok(id) => {
                        let record = store.model_catalog_record(&id)?;
                        (id, record)
                    }
                    Err(err) if raw_id.trim().is_empty() && err.code == ErrorCode::NotFound => {
                        (String::new(), ModelCatalogRecord::default())
                    }
                    Err(err) => return Err(err),
                };
                reply!(codec::catalog_to(&id, &self.server_id, record))
            }
            "/volvox.v1.CompletionService/GetTurn" => reply!(codec::turn_to(
                self.service.snapshot(&decode!(pb::TurnRef).id)?
            )),
            "/volvox.v1.CompletionService/ListTurns" => {
                let limit = decode!(pb::ListTurnsRequest).limit;
                let turns = store
                    .summary_records()?
                    .into_iter()
                    .take(if limit == 0 {
                        100
                    } else {
                        limit.min(100) as usize
                    })
                    .map(codec::turn_summary_to)
                    .collect();
                reply!(pb::TurnList { turns })
            }
            "/volvox.v1.CompletionService/CancelTurn" => {
                self.service.cancel(&decode!(pb::TurnRef).id)?;
                reply!(pb::Empty {})
            }
            "/volvox.v1.CompletionService/ReadTurnEvents" => {
                let r = decode!(pb::TurnEventCursor);
                self.service.snapshot(&r.turn_id)?;
                reply!(pb::TurnEventPage {
                    events: self
                        .service
                        .read_events(&r.turn_id, r.after)?
                        .into_iter()
                        .map(codec::event_to)
                        .collect()
                })
            }
            "/volvox.v1.CompletionService/GetProviderSession" => {
                let id = decode!(pb::ProviderSessionRef).id;
                reply!(codec::session_to(
                    store.get::<Session>("local", "session", &id)?
                ))
            }
            "/volvox.v1.CompletionService/ListProviderSessions" => {
                let req = decode!(pb::ListProviderSessionsRequest);
                let mode = codec::session_mode_filter(req.mode)?;
                let state = codec::session_state_filter(req.state)?;
                reply!(pb::ProviderSessionList {
                    sessions: store
                        .list::<Session>("local", "session")?
                        .into_iter()
                        .filter(|s| {
                            req.account_id
                                .as_deref()
                                .is_none_or(|account| s.account_id == account)
                                && mode.is_none_or(|expected| s.mode == expected)
                                && state.is_none_or(|expected| s.state == expected)
                        })
                        .map(codec::session_to)
                        .collect()
                })
            }
            "/volvox.v1.ArtifactService/GetArtifactMeta" => {
                let r = decode!(pb::ArtifactRef);
                let scope = match r.scope.as_deref() {
                    Some(s) if !s.trim().is_empty() => s.to_string(),
                    _ => store.resolve_active_account_id()?,
                };
                reply!(codec::artifact_to(
                    store.get::<Artifact>(&scope, "artifact", &r.id)?
                ))
            }
            _ => Err(ServiceError::new(
                ErrorCode::UnsupportedCapability,
                "rpc",
                format!("unknown RPC method: {path}"),
            )),
        }
    }
    pub async fn put_artifact_stream(
        self: &Arc<Self>,
        stream: impl Stream<Item = Result<pb::PutArtifactChunk>> + Send,
    ) -> Result<pb::ArtifactMeta> {
        self.put_artifact_stream_as(&crate::core::auth::CallerIdentity::LocalOwner, stream)
            .await
    }

    pub async fn hold_provider_sessions(
        self: &Arc<Self>,
        stream: impl Stream<Item = Result<pb::ProviderSessionLease>> + Send,
    ) -> Result<pb::Empty> {
        self.hold_provider_sessions_as(&crate::core::auth::CallerIdentity::LocalOwner, stream)
            .await
    }

    pub async fn hold_provider_sessions_as(
        self: &Arc<Self>,
        caller: &crate::core::auth::CallerIdentity,
        stream: impl Stream<Item = Result<pb::ProviderSessionLease>> + Send,
    ) -> Result<pb::Empty> {
        caller.require_admin("/volvox.v1.CompletionService/HoldProviderSessions")?;
        struct ProviderLeaseGuard {
            pool: Arc<crate::tab_pool::TabPool>,
            lease_id: crate::tab_pool::LeaseId,
        }
        impl Drop for ProviderLeaseGuard {
            fn drop(&mut self) {
                self.pool.drop_client_lease(self.lease_id);
            }
        }
        let lease_id = self.service.tab_pool.register_client_lease();
        let _guard = ProviderLeaseGuard {
            pool: Arc::clone(&self.service.tab_pool),
            lease_id,
        };
        let cancel = self.cache_cancel.clone();
        tokio::pin!(stream);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                maybe_item = stream.next() => {
                    let Some(item) = maybe_item else {
                        break;
                    };
                    let update = item?;
                    self.service
                        .tab_pool
                        .update_client_lease(lease_id, update.provider_session_ids);
                }
            }
        }
        Ok(pb::Empty {})
    }

    pub async fn put_artifact_stream_as(
        self: &Arc<Self>,
        caller: &crate::core::auth::CallerIdentity,
        stream: impl Stream<Item = Result<pb::PutArtifactChunk>> + Send,
    ) -> Result<pb::ArtifactMeta> {
        tokio::pin!(stream);
        let first = stream
            .next()
            .await
            .ok_or_else(|| ServiceError::invalid("missing artifact metadata chunk"))??;
        let Some(pb::put_artifact_chunk::Payload::Header(meta)) = first.payload else {
            return Err(ServiceError::invalid(
                "first upload chunk must contain artifact metadata",
            ));
        };
        if !is_valid_artifact_name(&meta.name) {
            return Err(ServiceError::invalid("invalid artifact name"));
        }
        if meta.size > MAX_ARTIFACT as u64 {
            return Err(ServiceError::invalid(format!(
                "artifact exceeds {MAX_ARTIFACT_LABEL}"
            )));
        }
        if !is_valid_sha256_hex(&meta.sha256) {
            return Err(ServiceError::invalid("invalid artifact SHA-256"));
        }
        let store = self.service.store.clone();
        let meta_scope = meta.scope.clone();
        let resolved_scope = if meta_scope.trim().is_empty() {
            store.blocking(|s| s.resolve_active_account_id()).await?
        } else {
            meta_scope
        };
        caller.require_artifact_scope(&resolved_scope, "/volvox.v1.ArtifactService/PutArtifact")?;
        let meta_name = meta.name.clone();
        let meta_mime = meta.mime.clone();
        let meta_sha256 = meta.sha256.clone();
        let meta_origin = if meta.origin.trim().is_empty() {
            "user_upload".to_string()
        } else {
            meta.origin.clone()
        };
        let expected_size = meta.size;
        let writer = store
            .blocking(move |s| {
                s.artifact_writer(
                    &resolved_scope,
                    &meta_name,
                    &meta_mime,
                    Some(expected_size),
                    Some(&meta_sha256),
                    &meta_origin,
                )
            })
            .await?;

        let saved = stream_chunks_to_sink(
            stream,
            writer,
            ChunkStreamSpec {
                expected_size,
                max_chunk_bytes: Some(MAX_MESSAGE),
                duplicate_meta_msg: "duplicate artifact metadata chunk",
                empty_chunk_msg: "empty artifact upload chunk",
                empty_data_msg: "empty artifact upload data chunk",
                chunk_limit_msg: format!("RPC chunk exceeds {MAX_MESSAGE_LABEL}").into(),
                overflow_msg: "artifact byte count exceeds declared size",
                size_mismatch_msg: "artifact size mismatch",
                aborted_msg: "artifact upload aborted",
            },
            |chunk| match chunk.payload {
                Some(pb::put_artifact_chunk::Payload::Header(_)) => ChunkPayload::Meta,
                Some(pb::put_artifact_chunk::Payload::Data(data)) => ChunkPayload::Data(data),
                None => ChunkPayload::Empty,
            },
        )
        .await?;
        Ok(codec::artifact_to(saved))
    }

    pub async fn get_artifact_stream(
        self: &Arc<Self>,
        req: pb::ArtifactRef,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::GetArtifactChunk>>> {
        self.get_artifact_stream_as(&crate::core::auth::CallerIdentity::LocalOwner, req)
            .await
    }

    pub async fn get_artifact_stream_as(
        self: &Arc<Self>,
        caller: &crate::core::auth::CallerIdentity,
        req: pb::ArtifactRef,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::GetArtifactChunk>>> {
        let store = self.service.store.clone();
        let scope = match req.scope.as_deref() {
            Some(sc) if !sc.trim().is_empty() => sc.to_string(),
            _ => store.blocking(|s| s.resolve_active_account_id()).await?,
        };
        caller.require_artifact_scope(&scope, "/volvox.v1.ArtifactService/GetArtifact")?;
        let req_id = req.id;
        let (art, mut file) = store
            .blocking(move |s| s.open_artifact(&scope, &req_id))
            .await?;
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(Ok(pb::GetArtifactChunk {
            payload: Some(pb::get_artifact_chunk::Payload::Meta(codec::artifact_to(
                art.clone(),
            ))),
        }))
        .map_err(|_| ServiceError::storage("artifact response channel closed"))?;
        tokio::task::spawn_blocking(move || {
            let mut hasher = Sha256::new();
            let mut total = 0u64;
            let mut buf = vec![0u8; ARTIFACT_CHUNK_BYTES];
            loop {
                if tx.is_closed() {
                    return;
                }
                let n = match file.read(&mut buf) {
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        let _ = tx.blocking_send(Err(ServiceError::storage(e)));
                        return;
                    }
                };
                if n == 0 {
                    if total != art.size {
                        let _ = tx.blocking_send(Err(ServiceError::new(
                            ErrorCode::StorageFailure,
                            "blob",
                            "artifact integrity check failed",
                        )));
                        return;
                    }
                    let mut actual_hash = String::with_capacity(64);
                    for byte in hasher.finalize() {
                        let _ = write!(&mut actual_hash, "{byte:02x}");
                    }
                    if actual_hash != art.hash {
                        let _ = tx.blocking_send(Err(ServiceError::new(
                            ErrorCode::StorageFailure,
                            "blob",
                            "artifact integrity check failed",
                        )));
                    }
                    return;
                }
                hasher.update(&buf[..n]);
                let Some(next) = total.checked_add(n as u64) else {
                    let _ = tx.blocking_send(Err(ServiceError::new(
                        ErrorCode::StorageFailure,
                        "blob",
                        "artifact integrity check failed",
                    )));
                    return;
                };
                total = next;
                if total > art.size {
                    let _ = tx.blocking_send(Err(ServiceError::new(
                        ErrorCode::StorageFailure,
                        "blob",
                        "artifact integrity check failed",
                    )));
                    return;
                }
                if total == art.size {
                    // Verify no trailing bytes and full digest before releasing the final chunk.
                    let mut extra = [0u8; 1];
                    let trailing = loop {
                        match file.read(&mut extra) {
                            Ok(m) => break Ok(m),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Err(e) => break Err(e),
                        }
                    };
                    match trailing {
                        Ok(0) => {
                            let mut actual_hash = String::with_capacity(64);
                            for byte in hasher.finalize() {
                                let _ = write!(&mut actual_hash, "{byte:02x}");
                            }
                            if actual_hash != art.hash {
                                let _ = tx.blocking_send(Err(ServiceError::new(
                                    ErrorCode::StorageFailure,
                                    "blob",
                                    "artifact integrity check failed",
                                )));
                                return;
                            }
                            let _ = tx.blocking_send(Ok(pb::GetArtifactChunk {
                                payload: Some(pb::get_artifact_chunk::Payload::Data(
                                    buf[..n].to_vec(),
                                )),
                            }));
                            return;
                        }
                        Ok(_) => {
                            let _ = tx.blocking_send(Err(ServiceError::new(
                                ErrorCode::StorageFailure,
                                "blob",
                                "artifact integrity check failed",
                            )));
                            return;
                        }
                        Err(e) => {
                            let _ = tx.blocking_send(Err(ServiceError::storage(e)));
                            return;
                        }
                    }
                }
                if tx
                    .blocking_send(Ok(pb::GetArtifactChunk {
                        payload: Some(pb::get_artifact_chunk::Payload::Data(buf[..n].to_vec())),
                    }))
                    .is_err()
                {
                    return;
                }
            }
        });
        Ok(rx)
    }

    pub async fn watch_turn_events(
        self: &Arc<Self>,
        cursor: pb::TurnEventCursor,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::TurnEvent>>> {
        self.watch_turn_events_as(&crate::core::auth::CallerIdentity::LocalOwner, cursor)
            .await
    }

    pub async fn watch_turn_events_as(
        self: &Arc<Self>,
        caller: &crate::core::auth::CallerIdentity,
        cursor: pb::TurnEventCursor,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<pb::TurnEvent>>> {
        caller.require_admin("/volvox.v1.CompletionService/WatchTurnEvents")?;
        self.read_run(&cursor.turn_id).await?;
        let (tx, rx) = tokio::sync::mpsc::channel(32);
        let service = self.service.clone();
        tokio::spawn(async move {
            let mut after = cursor.after;
            let mut sub = service.subscribe_run(&cursor.turn_id);
            loop {
                if tx.is_closed() {
                    break;
                }
                sub.mark_seen();
                if !forward_remaining_events(&service, &cursor.turn_id, &mut after, &tx).await {
                    break;
                }
                if service.is_run_active_fast(&cursor.turn_id) != Some(true) {
                    match service.snapshot_async(&cursor.turn_id).await {
                        Ok(run) if !run.is_active() => {
                            let _ = forward_remaining_events(
                                &service,
                                &cursor.turn_id,
                                &mut after,
                                &tx,
                            )
                            .await;
                            break;
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e)).await;
                            break;
                        }
                        _ => {}
                    }
                }
                tokio::select! {
                    _ = tx.closed() => break,
                    _ = sub.wait() => {}
                }
            }
        });
        Ok(rx)
    }
    async fn read_run(&self, id: &str) -> Result<Run> {
        self.service.snapshot_async(id).await
    }
}

async fn forward_remaining_events(
    service: &crate::service::Service,
    run_id: &str,
    after: &mut i64,
    tx: &tokio::sync::mpsc::Sender<Result<pb::TurnEvent>>,
) -> bool {
    loop {
        match service.next_event_page(run_id, after).await {
            Ok((events, has_more)) => {
                for event in events {
                    if tx.send(Ok(codec::event_to(event))).await.is_err() {
                        return false;
                    }
                }
                if !has_more {
                    return true;
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e)).await;
                return false;
            }
        }
    }
}
impl Drop for Host {
    fn drop(&mut self) {
        if let HostRole::Provider(provider) = &self.role {
            provider.logins.cancel_all(&self.service.store);
        }
    }
}
