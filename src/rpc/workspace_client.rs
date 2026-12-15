//! Presentation adapter for the local daemon's shared workspace service.
use super::{
    client::{Connection, RpcClient, WeakRpcClient},
    codec, pb,
};
use crate::{cli, domain::*};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, Weak},
};

thread_local! {
    static CONNECTION: RefCell<Option<Connection>> = const { RefCell::new(None) };
}

pub fn selected_connection() -> Connection {
    CONNECTION.with(|connection| connection.borrow().clone().unwrap_or(Connection::Local))
}

pub fn with_connection(connection: Connection, action: impl FnOnce() -> Result<()>) -> Result<()> {
    let previous = CONNECTION.with(|slot| slot.replace(Some(connection)));
    struct Restore(Option<Connection>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONNECTION.with(|slot| {
                slot.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(previous);
    action()
}

struct Registered {
    rpc: WeakRpcClient,
    runtime: tokio::runtime::Handle,
}
fn registered() -> &'static Mutex<HashMap<PathBuf, Registered>> {
    static CLIENTS: OnceLock<Mutex<HashMap<PathBuf, Registered>>> = OnceLock::new();
    CLIENTS.get_or_init(Default::default)
}
fn sessions() -> &'static Mutex<HashMap<PathBuf, Weak<Session>>> {
    static SESSIONS: OnceLock<Mutex<HashMap<PathBuf, Weak<Session>>>> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}
fn root_key(root: &Path) -> Result<PathBuf> {
    fs::canonicalize(root).map_err(ServiceError::storage)
}
pub(crate) fn register(
    root: &Path,
    rpc: &RpcClient,
    runtime: tokio::runtime::Handle,
) -> Result<()> {
    let mut clients = registered().lock().map_err(ServiceError::storage)?;
    clients.retain(|_, client| client.rpc.upgrade().is_some());
    clients.insert(
        root_key(root)?,
        Registered {
            rpc: rpc.downgrade(),
            runtime,
        },
    );
    Ok(())
}

struct Session {
    runtime: Option<tokio::runtime::Runtime>,
    rpc: RpcClient,
    connection: Connection,
    closed: Mutex<Option<Result<()>>>,
}
impl Session {
    fn close(&self) -> Result<()> {
        let mut closed = self.closed.lock().map_err(ServiceError::storage)?;
        if let Some(result) = &*closed {
            return result.clone();
        }
        let runtime = self.runtime.as_ref().expect("live session runtime");
        let close = || runtime.block_on(self.rpc.close());
        // Synchronous presentation calls can also be dropped from a foreign
        // Tokio context. Never nest Runtime::block_on on its worker thread.
        let result = if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| scope.spawn(close).join())
                .map_err(|_| ServiceError::invalid("embedded shutdown worker panicked"))?
        } else {
            close()
        };
        *closed = Some(result.clone());
        result
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        let Some(runtime) = self.runtime.take() else {
            return;
        };
        let rpc = self.rpc.clone();
        let same_runtime = tokio::runtime::Handle::try_current()
            .ok()
            .is_some_and(|current| current.id() == runtime.handle().id());
        // Shutdown also joins blocking service workers. They borrow only a
        // Handle/RpcClient, so none can keep this Session alive or join itself.
        let worker = std::thread::spawn(move || {
            let _ = runtime.block_on(rpc.close());
            drop(rpc);
            drop(runtime);
        });
        if !same_runtime {
            let _ = worker.join();
        }
    }
}

#[derive(Clone)]
pub struct Client {
    pub(crate) rpc: RpcClient,
    pub(crate) runtime: tokio::runtime::Handle,
    owner: Option<Arc<Session>>,
}
impl Client {
    pub fn cache(&self, options: crate::store::cache::Options) -> Result<pb::CacheReport> {
        options.validate()?;
        let execute = || {
            self.runtime
                .block_on(self.rpc.manage_cache(pb::CacheRequest {
                    days: options.days,
                    prune: options.prune,
                    dry_run: options.dry_run,
                }))
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|scope| scope.spawn(execute).join())
                .map_err(|_| ServiceError::invalid("cache worker thread panicked"))?
        } else {
            execute()
        }
    }
    fn owned(session: Arc<Session>) -> Self {
        Self {
            rpc: session.rpc.clone(),
            runtime: session.runtime.as_ref().unwrap().handle().clone(),
            owner: Some(session),
        }
    }
    pub fn at(endpoint: &str, token: &str) -> Result<Self> {
        let runtime = tokio::runtime::Runtime::new().map_err(ServiceError::storage)?;
        let rpc = runtime.block_on(RpcClient::network(endpoint, token, None, None))?;
        runtime.block_on(rpc.get_info(pb::Empty {}))?;
        Ok(Self::owned(Arc::new(Session {
            runtime: Some(runtime),
            rpc,
            connection: Connection::Local,
            closed: Mutex::new(None),
        })))
    }
    pub fn connect() -> Result<Self> {
        let root = cli::root();
        fs::create_dir_all(&root).map_err(ServiceError::storage)?;
        let key = root_key(&root)?;
        let connection = selected_connection();
        if let Some(session) = sessions()
            .lock()
            .map_err(ServiceError::storage)?
            .get(&key)
            .and_then(Weak::upgrade)
        {
            if session.connection != connection {
                return Err(ServiceError::invalid("this process already has a different workspace connection; close it before connecting elsewhere"));
            }
            if session
                .closed
                .lock()
                .map_err(ServiceError::storage)?
                .is_some()
            {
                return Err(ServiceError::invalid("this workspace runtime is closing"));
            }
            return Ok(Self::owned(session));
        }
        let runtime = tokio::runtime::Runtime::new().map_err(ServiceError::storage)?;
        let rpc = runtime.block_on(super::local::connect(&connection))?;
        let session = Arc::new(Session {
            runtime: Some(runtime),
            rpc,
            connection,
            closed: Mutex::new(None),
        });
        let mut cached = sessions().lock().map_err(ServiceError::storage)?;
        cached.retain(|_, session| session.strong_count() != 0);
        cached.insert(key, Arc::downgrade(&session));
        Ok(Self::owned(session))
    }
    /// Borrow the calling agent's actual workspace, never ambient CLI settings.
    /// The outer command owns shutdown; internal jobs must not retain its runtime.
    pub fn for_workspace(root: &Path) -> Result<Self> {
        let clients = registered().lock().map_err(ServiceError::storage)?;
        let client = clients
            .get(&root_key(root)?)
            .ok_or_else(|| ServiceError::invalid("workspace runtime is not registered"))?;
        let rpc = client
            .rpc
            .upgrade()
            .ok_or_else(|| ServiceError::invalid("workspace runtime has already stopped"))?;
        Ok(Self {
            rpc,
            runtime: client.runtime.clone(),
            owner: None,
        })
    }
    pub fn close(&self) -> Result<()> {
        if let Some(owner) = &self.owner {
            owner.close()
        } else {
            Err(ServiceError::invalid(
                "only the outer command can close an embedded workspace",
            ))
        }
    }
    pub fn artifact(&self, account: &str, id: &str) -> Result<super::client::ArtifactBytes> {
        self.runtime
            .block_on(self.rpc.get_artifact_bytes(pb::ArtifactRef {
                scope: Some(account.into()),
                id: id.into(),
            }))
    }
    pub fn download_artifact(
        &self,
        account: &str,
        id: &str,
        dest: &Path,
    ) -> Result<pb::ArtifactMeta> {
        self.runtime.block_on(self.rpc.get_artifact_to_file(
            pb::ArtifactRef {
                scope: Some(account.into()),
                id: id.into(),
            },
            dest,
        ))
    }
    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        self.runtime
            .block_on(presentation(&self.rpc, method, path, body))
    }
    pub(crate) fn get_session(&self, id: &str) -> Result<pb::ProviderSession> {
        self.runtime.block_on(
            self.rpc
                .get_provider_session(pb::ProviderSessionRef { id: id.into() }),
        )
    }
    pub(crate) fn create_turn(&self, request: &TurnRequest) -> Result<String> {
        Ok(self
            .runtime
            .block_on(self.rpc.create_turn(codec::request_to(request.clone())))?
            .id)
    }
    pub(crate) fn get_turn(&self, id: &str) -> Result<Run> {
        codec::turn_from(
            self.runtime
                .block_on(self.rpc.get_turn(pb::TurnRef { id: id.into() }))?,
        )
    }
    pub(crate) fn cancel_turn(&self, id: &str) -> Result<()> {
        self.runtime
            .block_on(self.rpc.cancel_turn(pb::TurnRef { id: id.into() }))?;
        Ok(())
    }
    pub fn put_file(&self, account: &str, path: &Path, mime: &str) -> Result<String> {
        // Reject oversized files before starting a streaming upload.
        if fs::metadata(path).map_err(ServiceError::storage)?.len() > crate::input::MAX_FILE_BYTES {
            return Err(ServiceError::invalid(format!(
                "attachment exceeds {MAX_ARTIFACT_LABEL}"
            )));
        }
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let value = self
            .runtime
            .block_on(self.rpc.put_artifact_file(account, path, &name, mime))?;
        Ok(value.id)
    }
    pub fn get_provider(&self, id: &str) -> Result<crate::provider::ProviderInfo> {
        self.runtime.block_on(async {
            Ok(codec::provider_info_from(
                self.rpc
                    .get_provider(pb::ProviderRef { id: id.into() })
                    .await?,
            ))
        })
    }
    pub fn upsert_provider(
        &self,
        req: pb::UpsertProviderRequest,
    ) -> Result<crate::provider::ProviderInfo> {
        self.runtime.block_on(async {
            Ok(codec::provider_info_from(
                self.rpc.upsert_provider(req).await?,
            ))
        })
    }
    pub fn test_provider(&self, req: pb::TestProviderRequest) -> Result<pb::TestProviderResult> {
        self.runtime.block_on(self.rpc.test_provider(req))
    }
    pub fn delete_provider(&self, id: &str, cascade_accounts: bool) -> Result<()> {
        self.runtime.block_on(async {
            self.rpc
                .delete_provider(pb::DeleteProviderRequest {
                    id: id.into(),
                    cascade_accounts,
                })
                .await?;
            Ok(())
        })
    }
    pub fn upsert_account(&self, req: pb::UpsertAccountRequest) -> Result<pb::Account> {
        self.runtime.block_on(self.rpc.upsert_account(req))
    }
    pub fn delete_account(&self, id: &str) -> Result<()> {
        self.runtime.block_on(async {
            self.rpc
                .delete_account(pb::AccountRef {
                    account_id: id.into(),
                })
                .await?;
            Ok(())
        })
    }
    pub fn get_usage(&self) -> Result<pb::Usage> {
        self.runtime.block_on(self.rpc.get_usage(pb::Empty {}))
    }
    pub async fn list_thoughts_async(
        &self,
        filter: &ListThoughtsFilter,
    ) -> Result<(Vec<ThoughtSummaryRecord>, u64)> {
        let resp = self
            .rpc
            .list_thoughts(pb::ListThoughtsRequest {
                session_id: filter.conversation_id.clone(),
                workspace_id: filter.workspace.clone(),
                model: filter.model.clone(),
                query: filter.query.clone(),
                days: filter.days,
                only_outliers: filter.only_outliers,
                limit: filter.limit,
                offset: filter.offset,
            })
            .await?;
        Ok((
            resp.items
                .into_iter()
                .map(codec::thought_summary_from)
                .collect(),
            resp.total,
        ))
    }
    pub fn list_thoughts(
        &self,
        filter: &ListThoughtsFilter,
    ) -> Result<(Vec<ThoughtSummaryRecord>, u64)> {
        self.runtime.block_on(self.list_thoughts_async(filter))
    }
    pub async fn get_thought_async(&self, id: &str) -> Result<ThoughtDetailRecord> {
        let resp = self
            .rpc
            .get_thought(pb::ThoughtRef { id: id.to_owned() })
            .await?;
        codec::thought_detail_from(resp)
    }
    pub fn get_thought(&self, id: &str) -> Result<ThoughtDetailRecord> {
        self.runtime.block_on(self.get_thought_async(id))
    }
    pub async fn thought_stats_async(
        &self,
        workspace: Option<&str>,
        days: Option<u32>,
    ) -> Result<ThoughtStatsRecord> {
        let resp = self
            .rpc
            .get_thought_stats(pb::ThoughtStatsRequest {
                workspace_id: workspace.map(str::to_owned),
                days,
            })
            .await?;
        Ok(codec::thought_stats_from(resp))
    }
    pub fn thought_stats(
        &self,
        workspace: Option<&str>,
        days: Option<u32>,
    ) -> Result<ThoughtStatsRecord> {
        self.runtime
            .block_on(self.thought_stats_async(workspace, days))
    }
    pub async fn prune_thoughts_async(
        &self,
        days: Option<u32>,
        dry_run: bool,
    ) -> Result<PruneThoughtsResultRecord> {
        let resp = self
            .rpc
            .prune_thoughts(pb::PruneThoughtsRequest { days, dry_run })
            .await?;
        Ok(codec::prune_thoughts_result_from(resp))
    }
    pub fn prune_thoughts(
        &self,
        days: Option<u32>,
        dry_run: bool,
    ) -> Result<PruneThoughtsResultRecord> {
        self.runtime
            .block_on(self.prune_thoughts_async(days, dry_run))
    }
    pub fn browser_fetch(
        &self,
        account_id: &str,
        url: &str,
        wait_ms: u32,
        max_chars: u32,
        cancel: &crate::agent::CancelToken,
    ) -> Result<pb::BrowserFetchResponse> {
        let req = pb::BrowserFetchRequest {
            account_id: account_id.into(),
            url: url.into(),
            wait_ms,
            max_chars,
        };
        let exec = || {
            self.runtime.block_on(async {
                tokio::select! {
                    res = self.rpc.browser_fetch(req) => res,
                    _ = cancel.cancelled() => Err(ServiceError::new(ErrorCode::Cancelled, "browser_fetch", "cancelled")),
                }
            })
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|s| s.spawn(exec).join())
                .map_err(|_| ServiceError::invalid("browser_fetch worker thread panicked"))?
        } else {
            exec()
        }
    }
    pub fn browser_control(
        &self,
        req: pb::BrowserControlRequest,
        cancel: &crate::agent::CancelToken,
    ) -> Result<pb::BrowserControlResponse> {
        let exec = || {
            self.runtime.block_on(async {
                tokio::select! {
                    res = self.rpc.browser_control(req) => res,
                    _ = cancel.cancelled() => Err(ServiceError::new(ErrorCode::Cancelled, "browser_control", "cancelled")),
                }
            })
        };
        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|s| s.spawn(exec).join())
                .map_err(|_| ServiceError::invalid("browser_control worker thread panicked"))?
        } else {
            exec()
        }
    }
}

/// Options for resolving/creating a session and sending user input via `SessionService`.
pub(crate) struct SessionInputOptions<'a> {
    pub workspace_id: Option<&'a str>,
    pub workspace_path: &'a Path,
    pub session_id: Option<&'a str>,
    pub task: &'a str,
    pub artifacts: Vec<String>,
    pub model_override: Option<pb::ModelSelection>,
    pub profile_id: Option<&'a str>,
    pub temporary: bool,
    pub policy_override: Option<pb::ExecutionPolicy>,
    pub channel_id: &'a str,
}

/// Converts CLI/TUI `AgentRequest` policy override into a `pb::ExecutionPolicy` override.
pub(crate) fn execution_policy_from_agent_request(
    req: &AgentRequest,
) -> Option<pb::ExecutionPolicy> {
    if req.chat_only {
        return None;
    }
    if req.policy_override.is_none() && !req.no_shell {
        return None;
    }
    let mut pol = req
        .policy_override
        .clone()
        .unwrap_or_else(crate::agent::sandbox::ExecutionPolicy::default_coding);
    if req.no_shell {
        pol.capabilities
            .enabled_packs
            .retain(|p| p != crate::core::model::PACK_SHELL);
    }
    Some(pol.to_proto())
}

/// Resolves a target workspace ID from an explicit override, local path, or remote fallback.
pub(crate) async fn resolve_target_workspace_id(
    rpc: &RpcClient,
    workspace_id: Option<&str>,
    workspace_path: &Path,
    create_if_missing: bool,
) -> Result<Option<String>> {
    if let Some(id) = workspace_id.filter(|s| !s.trim().is_empty()) {
        return Ok(Some(id.to_string()));
    }
    match rpc
        .workspace()
        .resolve_local_workspace(pb::ResolveLocalWorkspaceRequest {
            root_path: workspace_path.to_string_lossy().into_owned(),
            create_if_missing,
        })
        .await
    {
        Ok(ws) => Ok(Some(ws.id)),
        Err(e) if e.code == ErrorCode::PermissionDenied => {
            // Remote TLS connections cannot inject local paths via ResolveLocalWorkspace;
            // fall back to the first workspace authorized for this principal.
            let list = rpc
                .workspace()
                .list_workspaces(pb::ListWorkspacesRequest {
                    include_archived: false,
                })
                .await?;
            if let Some(ws) = list.workspaces.into_iter().next() {
                Ok(Some(ws.id))
            } else if create_if_missing {
                Ok(Some(crate::core::model::PERSONAL_WORKSPACE_ID.to_string()))
            } else {
                Ok(None)
            }
        }
        Err(e) if e.code == ErrorCode::NotFound && !create_if_missing => Ok(None),
        Err(e) => Err(e),
    }
}

/// Resolve or create a workspace, ensure a session (applying profile, isolation, and tool policy),
/// and submit input via `SessionService.SendInput`.
pub(crate) async fn send_session_input(
    rpc: &RpcClient,
    opts: SessionInputOptions<'_>,
) -> Result<(String, pb::SendInputResponse)> {
    let sid = match opts.session_id {
        Some(id) if !id.trim().is_empty() => {
            if opts.policy_override.is_some() || opts.profile_id.is_some() {
                let is_chat_without_override =
                    opts.profile_id == Some("chat") && opts.policy_override.is_none();
                let policy_override = if is_chat_without_override {
                    Some(crate::agent::sandbox::ExecutionPolicy::chat().to_proto())
                } else {
                    opts.policy_override.clone()
                };
                rpc.session()
                    .update_session(pb::UpdateSessionRequest {
                        id: id.to_string(),
                        profile_id: opts.profile_id.map(str::to_owned),
                        policy_override,
                        ..Default::default()
                    })
                    .await?;
            }
            id.to_string()
        }
        _ => {
            let ws_id =
                resolve_target_workspace_id(rpc, opts.workspace_id, opts.workspace_path, true)
                    .await?
                    .unwrap_or_else(|| crate::core::model::PERSONAL_WORKSPACE_ID.to_string());
            let ses = rpc
                .session()
                .create_session(pb::CreateSessionRequest {
                    workspace_id: ws_id,
                    title: None,
                    profile_id: opts.profile_id.map(str::to_owned),
                    model: opts.model_override.clone(),
                    isolation: pb::SessionIsolation::SharedDir as i32,
                    policy_override: opts.policy_override,
                    temporary: opts.temporary,
                })
                .await?;
            ses.id
        }
    };
    let mut parts = Vec::new();
    if !opts.task.is_empty() {
        parts.push(pb::ContentPart {
            kind: Some(pb::content_part::Kind::Text(opts.task.to_string())),
        });
    }
    for art_id in opts.artifacts {
        parts.push(pb::ContentPart {
            kind: Some(pb::content_part::Kind::Artifact(pb::ArtifactPart {
                artifact_id: art_id,
                name: String::new(),
                mime: String::new(),
                size: 0,
            })),
        });
    }
    let channel_id = if opts.channel_id.is_empty() {
        "cli:local"
    } else {
        opts.channel_id
    };
    let resp = rpc
        .session()
        .send_input(pb::SendInputRequest {
            session_id: sid.clone(),
            idempotency_key: id("cli"),
            origin: Some(pb::InputOrigin {
                channel_id: channel_id.into(),
                actor_id: "owner".into(),
                actor_name: "Owner".into(),
                external_message_id: None,
            }),
            parts,
            busy_policy: pb::BusyPolicy::Steer as i32,
            model_override: opts.model_override,
        })
        .await?;
    Ok((sid, resp))
}

pub async fn presentation(
    rpc: &RpcClient,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value> {
    use base64::Engine;
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<_> = path.trim_matches('/').split('/').collect();
    let value = body.cloned().unwrap_or(json!({}));
    let after = form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k == "after")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0);
    let account = |id: &str| pb::AccountRef {
        account_id: id.into(),
    };
    match (method, parts.as_slice()) {
        ("GET", ["health"]) => Ok(json!(rpc.get_info(pb::Empty {}).await?)),
        ("GET", ["api", "status"]) => Ok(codec::status_from(rpc.get_status(pb::Empty {}).await?)),
        ("POST", ["api", "shutdown"]) => {
            rpc.shutdown(pb::Empty {}).await?;
            Ok(json!({"stopping":true}))
        }
        ("GET", ["api", "providers"]) => Ok(json!(rpc
            .list_providers(pb::Empty {})
            .await?
            .providers
            .into_iter()
            .map(codec::provider_info_from)
            .collect::<Vec<_>>())),
        ("GET", ["api", "providers", id]) => Ok(json!(codec::provider_info_from(
            rpc.get_provider(pb::ProviderRef { id: (*id).into() })
                .await?
        ))),
        ("POST", ["api", "providers"]) => {
            let manifest: crate::provider::ProviderManifest =
                serde_json::from_value(value).map_err(ServiceError::storage)?;
            let req = pb::UpsertProviderRequest {
                provider: Some(codec::provider_spec_to(manifest)),
                ensure_default_account: false,
                initial_credentials: None,
                set_active: false,
            };
            Ok(json!(codec::provider_info_from(
                rpc.upsert_provider(req).await?
            )))
        }
        ("DELETE", ["api", "providers", id]) => {
            let cascade = form_urlencoded::parse(query.as_bytes())
                .any(|(k, v)| k == "cascade" && (v == "1" || v.eq_ignore_ascii_case("true")))
                || value["cascade_accounts"].as_bool().unwrap_or(false);
            rpc.delete_provider(pb::DeleteProviderRequest {
                id: (*id).into(),
                cascade_accounts: cascade,
            })
            .await?;
            Ok(json!({"deleted": true, "id": id, "cascade_accounts": cascade}))
        }
        ("POST", ["api", "providers", id, "test"]) => Ok(json!(
            rpc.test_provider(pb::TestProviderRequest {
                target: Some(pb::test_provider_request::Target::ProviderId((*id).into())),
                account_id: value["account_id"].as_str().map(str::to_owned),
            })
            .await?
        )),
        ("DELETE", ["api", "accounts", id]) => {
            rpc.delete_account(account(id)).await?;
            Ok(json!({"deleted": true, "account_id": id}))
        }
        ("GET", ["api", "accounts"]) => Ok(json!(rpc.list_accounts(pb::Empty {}).await?.accounts)),
        ("POST", ["api", "accounts", "active"]) => {
            let target = value["account_id"]
                .as_str()
                .ok_or_else(|| ServiceError::invalid("missing account_id"))?;
            Ok(json!(rpc.set_active_account(account(target)).await?))
        }
        ("POST", ["api", "providers", id, "ensure-account"]) => Ok(json!(
            rpc.ensure_provider_account(pb::ProviderRef { id: (*id).into() })
                .await?
        )),
        ("GET", ["api", "accounts", id, "session"]) => Ok(codec::account_session_status_json(
            rpc.get_account_session(account(id)).await?,
        )),
        ("POST", ["api", "accounts", id, "login"]) => {
            rpc.open_login(account(id)).await?;
            Ok(json!({"opened": true}))
        }
        ("POST", ["api", "accounts", id, "view"]) => {
            let raw_mode = value["mode"]
                .as_str()
                .ok_or_else(|| ServiceError::invalid("missing mode ('visible' or 'hidden')"))?;
            let mode = codec::account_view_mode_parse(raw_mode)?;
            Ok(codec::account_session_status_json(
                rpc.set_account_view(pb::SetAccountViewRequest {
                    account_id: (*id).into(),
                    mode,
                })
                .await?,
            ))
        }
        ("POST", ["api", "accounts", id, "attach"]) => Ok(codec::account_session_status_json(
            rpc.attach_browser(pb::AttachBrowserRequest {
                account_id: (*id).into(),
                port: value["port"]
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| ServiceError::invalid("invalid port"))?,
            })
            .await?,
        )),
        ("POST", ["api", "accounts", id, "detach"]) => Ok(codec::account_session_status_json(
            rpc.detach_browser(account(id)).await?,
        )),
        ("GET", ["api", "accounts", id, "models"]) => {
            serde_json::to_value(codec::catalog_from(rpc.get_catalog(account(id)).await?))
                .map_err(ServiceError::storage)
        }
        ("GET", ["api", "accounts", id, "usage"]) => Ok(codec::account_usage_to_json(
            rpc.get_account_usage(account(id)).await?,
        )),
        ("POST", ["api", "accounts", id, "clear-history"]) => {
            Ok(json!(rpc.clear_web_history(account(id)).await?))
        }
        ("GET", ["api", "accounts", id, "clear-history"]) => {
            Ok(json!(rpc.get_web_history_cleanup(account(id)).await?))
        }
        ("POST", ["api", "accounts", id, "refresh"]) => {
            serde_json::to_value(codec::catalog_from(rpc.refresh_catalog(account(id)).await?))
                .map_err(ServiceError::storage)
        }
        ("POST", ["api", "accounts", id, "pause"]) => {
            Ok(json!(rpc.pause_account(account(id)).await?))
        }
        ("POST", ["api", "turns"]) => {
            let request: TurnRequest =
                serde_json::from_value(value).map_err(ServiceError::storage)?;
            Ok(json!(rpc.create_turn(codec::request_to(request)).await?))
        }
        ("GET", ["api", "turns"]) => Ok(json!(
            rpc.list_turns(pb::ListTurnsRequest { limit: 100 })
                .await?
                .turns
        )),
        ("GET", ["api", "turns", id]) => Ok(json!(codec::turn_from(
            rpc.get_turn(pb::TurnRef { id: (*id).into() }).await?
        )?)),
        ("POST", ["api", "turns", id, "cancel"]) => {
            rpc.cancel_turn(pb::TurnRef { id: (*id).into() }).await?;
            Ok(json!({"cancel_requested":true}))
        }
        ("GET", ["api", "events", id]) => {
            let cursor = pb::TurnEventCursor {
                turn_id: (*id).into(),
                after,
            };
            let page = rpc.read_turn_events(cursor).await?;
            Ok(json!(page
                .events
                .into_iter()
                .map(codec::event_from)
                .collect::<Result<Vec<_>>>()?))
        }
        ("GET", ["api", "provider-sessions"]) => Ok(json!(rpc
            .list_provider_sessions(pb::ListProviderSessionsRequest::default())
            .await?
            .sessions
            .into_iter()
            .map(codec::session_json)
            .collect::<Vec<_>>())),
        ("GET", ["api", "provider-sessions", id]) => Ok(codec::session_json(
            rpc.get_provider_session(pb::ProviderSessionRef { id: (*id).into() })
                .await?,
        )),
        ("POST", ["api", "provider-sessions", id, "close"]) => {
            rpc.close_provider_session(pb::ProviderSessionRef { id: (*id).into() })
                .await?;
            Ok(json!({"closed":true}))
        }
        ("POST", ["api", "provider-sessions", id, "media"]) => Ok(
            json!({"artifacts":rpc.recover_media(pb::ProviderSessionRef{id:(*id).into()}).await?.artifacts.into_iter().map(|a|a.id).collect::<Vec<_>>()}),
        ),
        ("POST", ["api", "artifacts"]) => {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(
                    value["data"]
                        .as_str()
                        .ok_or_else(|| ServiceError::invalid("missing artifact data"))?,
                )
                .map_err(ServiceError::storage)?;
            let target_account = match value["account_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
            {
                Some(id) => id.to_owned(),
                None => rpc
                    .get_status(pb::Empty {})
                    .await?
                    .active_account_id
                    .unwrap_or_else(default_account),
            };
            Ok(json!(
                rpc.put_artifact_bytes(
                    &target_account,
                    value["name"].as_str().unwrap_or("upload.bin"),
                    value["mime"].as_str().unwrap_or("application/octet-stream"),
                    bytes,
                )
                .await?
            ))
        }
        ("GET", ["api", "workspaces"]) => Ok(json!(
            rpc.workspace()
                .list_workspaces(pb::ListWorkspacesRequest {
                    include_archived: false
                })
                .await?
                .workspaces
        )),
        ("GET", ["api", "conversations"]) => {
            let mut workspace_id = None;
            let mut limit = 50u32;
            for (k, v) in form_urlencoded::parse(query.as_bytes()) {
                match k.as_ref() {
                    "workspace_id" if !v.is_empty() => workspace_id = Some(v.into_owned()),
                    "limit" => limit = v.parse().unwrap_or(50),
                    _ => {}
                }
            }
            Ok(json!(
                rpc.session()
                    .list_sessions(pb::ListSessionsRequest {
                        workspace_id,
                        include_archived: false,
                        limit,
                        cursor: None,
                    })
                    .await?
                    .sessions
            ))
        }
        ("GET", ["api", "conversations", id]) => Ok(json!(
            rpc.session()
                .get_session(pb::SessionRef { id: (*id).into() })
                .await?
        )),
        ("DELETE", ["api", "conversations", id]) => {
            rpc.session()
                .delete_session(pb::SessionRef { id: (*id).into() })
                .await?;
            Ok(json!({"deleted":true}))
        }
        ("POST", ["api", "knowledge", "query"]) => Ok(json!(
            rpc.query_knowledge(pb::KnowledgeQuery {
                query: value["query"].as_str().unwrap_or("").into(),
                workspace_id: value["workspace_id"].as_str().map(str::to_owned),
                source: value["source"].as_str().map(str::to_owned),
                limit: value["limit"].as_u64().unwrap_or(5).min(50) as u32
            })
            .await?
        )),
        ("GET", ["v1", "models"]) => {
            let status = rpc.get_status(pb::Empty {}).await?;
            let active_id = status.active_account_id.unwrap_or_else(default_account);
            let catalog = rpc.get_catalog(account(&active_id)).await?;
            let provider = if catalog.provider.is_empty() {
                status
                    .accounts
                    .into_iter()
                    .find(|a| a.id == active_id)
                    .map(|a| a.provider)
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(default_provider)
            } else {
                catalog.provider.clone()
            };
            let mut data =
                vec![json!({"id": GATEWAY_DEFAULT_MODEL, "object": "model", "owned_by": provider})];
            data.extend(
                catalog
                    .models
                    .into_iter()
                    .filter(|m| !is_gateway_default_model(&m.mode_id))
                    .map(|m| json!({"id": m.mode_id, "object": "model", "owned_by": provider})),
            );
            Ok(json!({"object":"list","data":data}))
        }
        _ => Err(ServiceError::invalid(format!(
            "unknown local presentation operation: {method} {path}"
        ))),
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;
    use crate::{
        rpc::host::Host,
        service::{Service, WebBackend},
        store::Store,
    };
    use std::time::Duration;

    #[test]
    fn explicit_connection_is_scoped_and_restored_even_after_an_error() {
        let remote = Connection::Grpc {
            endpoint: "https://fixture.invalid:50051".into(),
            token: "synthetic-connection-token".into(),
            ca_file: None,
            server_name: None,
            tls_pin: None,
        };
        assert_eq!(selected_connection(), Connection::Local);
        let result = with_connection(remote.clone(), || {
            assert_eq!(selected_connection(), remote);
            assert_eq!(
                std::thread::spawn(selected_connection).join().unwrap(),
                Connection::Local
            );
            with_connection(Connection::Local, || {
                assert_eq!(selected_connection(), Connection::Local);
                Ok(())
            })?;
            assert_eq!(selected_connection(), remote);
            Err(ServiceError::invalid("fixture command failed"))
        });
        assert!(result.is_err());
        assert_eq!(selected_connection(), Connection::Local);
    }

    #[test]
    fn last_owner_joins_workers_and_releases_lease_while_borrowed_clients_remain() {
        let directory = tempfile::tempdir().unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let host = Host::workspace_with_service(
            Service::new(store.clone(), Arc::new(WebBackend::new(store))).unwrap(),
            None,
            Some(Host::lease(directory.path()).unwrap()),
            None,
        )
        .unwrap();
        let rpc = runtime
            .block_on(async { RpcClient::embedded(host, runtime.handle().clone()).unwrap() });
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(1);
        runtime.spawn_blocking(move || {
            started_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            finished_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let owner = Client::owned(Arc::new(Session {
            runtime: Some(runtime),
            rpc,
            connection: Connection::Local,
            closed: Mutex::new(None),
        }));
        let borrowed = Client::for_workspace(directory.path()).unwrap();
        assert!(borrowed.owner.is_none());
        let (dropped_tx, dropped_rx) = std::sync::mpsc::sync_channel(1);
        let dropping = std::thread::spawn(move || {
            drop(owner);
            dropped_tx.send(()).unwrap();
        });
        assert!(matches!(
            dropped_rx.recv_timeout(Duration::from_millis(25)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        release_tx.send(()).unwrap();
        dropped_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        dropping.join().unwrap();
        drop(Host::lease(directory.path()).unwrap());
        drop(borrowed);
    }
}
