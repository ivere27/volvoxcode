use super::{client::RpcClient, codec, host::Host, pb};
use crate::{domain::*, store::Store};
use prost::Message;

fn decode_proto<T: Message + Default>(bytes: &[u8]) -> Result<T> {
    T::decode(bytes).map_err(|e| ServiceError::invalid(format!("invalid protobuf: {e}")))
}

pub(super) async fn dispatch_remote(
    host: &Host,
    remote: &RpcClient,
    path: &str,
    bytes: &[u8],
) -> Result<Option<Vec<u8>>> {
    let value = match path {
        "/volvox.v1.ProviderService/ListProviders" => {
            let list = remote
                .list_providers(decode_proto::<pb::Empty>(bytes)?)
                .await?;
            sync_provider_cache(&host.service.store, &list.providers);
            Some(list.encode_to_vec())
        }
        "/volvox.v1.ProviderService/GetProvider" => {
            let info = remote
                .get_provider(decode_proto::<pb::ProviderRef>(bytes)?)
                .await?;
            let decoded = codec::provider_info_from(info.clone());
            let _ = host.service.store.put(
                "local",
                super::relay::PROVIDER_CACHE_KIND,
                &decoded.id,
                &decoded,
            );
            Some(info.encode_to_vec())
        }
        "/volvox.v1.ProviderService/UpsertProvider" => {
            let req = decode_proto::<pb::UpsertProviderRequest>(bytes)?;
            let sync_accounts =
                req.ensure_default_account || req.initial_credentials.is_some() || req.set_active;
            let info = remote.upsert_provider(req).await?;
            let decoded = codec::provider_info_from(info.clone());
            let _ = host.service.store.put(
                "local",
                super::relay::PROVIDER_CACHE_KIND,
                &decoded.id,
                &decoded,
            );
            if sync_accounts {
                if let Ok(status) = remote.get_status(pb::Empty {}).await {
                    let _ = sync_provider_host_cache(&host.service.store, &status);
                }
            }
            Some(info.encode_to_vec())
        }
        "/volvox.v1.ProviderService/TestProvider" => Some(
            remote
                .test_provider(decode_proto::<pb::TestProviderRequest>(bytes)?)
                .await?
                .encode_to_vec(),
        ),
        "/volvox.v1.ProviderService/DeleteProvider" => {
            let req = decode_proto::<pb::DeleteProviderRequest>(bytes)?;
            let value = remote.delete_provider(req.clone()).await?;
            let _ = host
                .service
                .store
                .delete("local", super::relay::PROVIDER_CACHE_KIND, &req.id);
            if req.cascade_accounts {
                if let Ok(accounts) = host.service.store.accounts_for_provider(&req.id) {
                    for acct in accounts {
                        let _ = host.service.store.delete("local", "account", &acct.id);
                    }
                }
                if let Ok(status) = remote.get_status(pb::Empty {}).await {
                    let _ = sync_provider_host_cache(&host.service.store, &status);
                }
            }
            Some(value.encode_to_vec())
        }
        "/volvox.v1.AccountService/UpsertAccount" => {
            let req = decode_proto::<pb::UpsertAccountRequest>(bytes)?;
            let set_active = req.set_active;
            let a = remote.upsert_account(req).await?;
            host.service
                .store
                .put("local", "account", &a.id, &codec::account_from(a.clone())?)?;
            if set_active {
                let _ = host.service.store.set_active_account_id(&a.id);
            }
            if let Ok(status) = remote.get_status(pb::Empty {}).await {
                let _ = sync_provider_host_cache(&host.service.store, &status);
            }
            Some(a.encode_to_vec())
        }
        "/volvox.v1.AccountService/DeleteAccount" => {
            let req = decode_proto::<pb::AccountRef>(bytes)?;
            let value = remote.delete_account(req.clone()).await?;
            let _ = host
                .service
                .store
                .delete("local", "account", &req.account_id);
            if let Ok(status) = remote.get_status(pb::Empty {}).await {
                let _ = sync_provider_host_cache(&host.service.store, &status);
            }
            Some(value.encode_to_vec())
        }
        "/volvox.v1.AccountService/ListAccounts" => {
            let value = remote
                .list_accounts(decode_proto::<pb::Empty>(bytes)?)
                .await?;
            let incoming_ids: std::collections::HashSet<&str> =
                value.accounts.iter().map(|a| a.id.as_str()).collect();
            for existing in host.service.store.list::<Account>("local", "account")? {
                if !incoming_ids.contains(existing.id.as_str()) {
                    let _ = host.service.store.delete("local", "account", &existing.id);
                }
            }
            for a in &value.accounts {
                host.service.store.put(
                    "local",
                    "account",
                    &a.id,
                    &codec::account_from(a.clone())?,
                )?;
            }
            Some(value.encode_to_vec())
        }
        "/volvox.v1.AccountService/EnsureProviderAccount" => {
            let a = remote
                .ensure_provider_account(decode_proto::<pb::ProviderRef>(bytes)?)
                .await?;
            host.service
                .store
                .put("local", "account", &a.id, &codec::account_from(a.clone())?)?;
            if let Ok(status) = remote.get_status(pb::Empty {}).await {
                let _ = sync_provider_host_cache(&host.service.store, &status);
            }
            Some(a.encode_to_vec())
        }
        "/volvox.v1.AccountService/SetActiveAccount" => {
            let a = remote
                .set_active_account(decode_proto::<pb::AccountRef>(bytes)?)
                .await?;
            let provider_id = a.provider.clone();
            host.service
                .store
                .put("local", "account", &a.id, &codec::account_from(a.clone())?)?;
            host.service.store.set_active_account_id(&a.id)?;
            if host.service.provider_info(&provider_id).is_none() {
                if let Ok(status) = remote.get_status(pb::Empty {}).await {
                    let _ = sync_provider_host_cache(&host.service.store, &status);
                }
            }
            Some(a.encode_to_vec())
        }
        "/volvox.v1.AccountService/AttachBrowser" => {
            let r = decode_proto::<pb::AttachBrowserRequest>(bytes)?;
            let value = remote.attach_browser(r.clone()).await?;
            let resolved_account = if value.account_id.is_empty() {
                r.account_id.as_str()
            } else {
                value.account_id.as_str()
            };
            if !resolved_account.is_empty() {
                let _ = host.service.store.put(
                    resolved_account,
                    "catalog",
                    "models",
                    &ModelCatalogRecord::default(),
                );
            }
            if let Ok(status) = remote.get_status(pb::Empty {}).await {
                let _ = sync_provider_host_cache(&host.service.store, &status);
            }
            Some(value.encode_to_vec())
        }
        "/volvox.v1.AccountService/DetachBrowser" => {
            let r = decode_proto::<pb::AccountRef>(bytes)?;
            let value = remote.detach_browser(r.clone()).await?;
            let resolved_account = if value.account_id.is_empty() {
                r.account_id.as_str()
            } else {
                value.account_id.as_str()
            };
            if !resolved_account.is_empty() {
                let _ = host.service.store.put(
                    resolved_account,
                    "catalog",
                    "models",
                    &ModelCatalogRecord::default(),
                );
            }
            if let Ok(status) = remote.get_status(pb::Empty {}).await {
                let _ = sync_provider_host_cache(&host.service.store, &status);
            }
            Some(value.encode_to_vec())
        }
        "/volvox.v1.AccountService/OpenLogin" => Some(
            remote
                .open_login(decode_proto::<pb::AccountRef>(bytes)?)
                .await?
                .encode_to_vec(),
        ),
        "/volvox.v1.AccountService/SetAccountView" => Some(
            remote
                .set_account_view(decode_proto::<pb::SetAccountViewRequest>(bytes)?)
                .await?
                .encode_to_vec(),
        ),
        "/volvox.v1.AccountService/PauseAccount" => {
            let a = remote
                .pause_account(decode_proto::<pb::AccountRef>(bytes)?)
                .await?;
            host.service
                .store
                .put("local", "account", &a.id, &codec::account_from(a.clone())?)?;
            Some(a.encode_to_vec())
        }
        "/volvox.v1.AccountService/GetAccountSession" => Some(
            remote
                .get_account_session(decode_proto::<pb::AccountRef>(bytes)?)
                .await?
                .encode_to_vec(),
        ),
        "/volvox.v1.AccountService/GetAccountUsage" => {
            let mut usage = remote
                .get_account_usage(decode_proto::<pb::AccountRef>(bytes)?)
                .await?;
            let store = host.service.store.clone();
            let (by_provider, total) = store
                .blocking(|s| {
                    Ok((
                        s.usage_by_provider().unwrap_or_default(),
                        s.usage_record().ok(),
                    ))
                })
                .await?;
            usage.by_provider = by_provider
                .into_iter()
                .map(codec::scoped_usage_to)
                .collect();
            usage.total = total.map(codec::usage_to);
            Some(usage.encode_to_vec())
        }
        "/volvox.v1.BrowserService/BrowserFetch" => Some(
            remote
                .browser_fetch(decode_proto::<pb::BrowserFetchRequest>(bytes)?)
                .await?
                .encode_to_vec(),
        ),
        "/volvox.v1.BrowserService/BrowserControl" => {
            let request = decode_proto::<pb::BrowserControlRequest>(bytes)?;
            let account = if request.account_id.is_empty() {
                host.service
                    .store
                    .resolve_active_account_id()
                    .unwrap_or_else(|_| default_account())
            } else {
                request.account_id.clone()
            };
            let mut response = remote.browser_control(request).await?;
            if let Some(shot) = response
                .page
                .as_mut()
                .and_then(|page| page.screenshot.as_mut())
            {
                // Artifact IDs belong to their host's store. Import the pixels before
                // returning an ID that the workspace can attach to the next model turn.
                shot.artifact_id = super::relay::download_artifact(
                    remote,
                    &host.service.store,
                    &account,
                    &shot.artifact_id,
                )
                .await
                .map_err(|mut error| {
                    error.message = format!(
                        "browser action completed, but screenshot transfer failed: {}; observe again before retrying the action",
                        error.message
                    );
                    error.retry = "never".into();
                    error
                })?;
                shot.png.clear();
            }
            Some(response.encode_to_vec())
        }
        "/volvox.v1.AccountService/ClearWebHistory"
        | "/volvox.v1.AccountService/GetWebHistoryCleanup" => Some(
            dispatch_clear_web_history(
                host,
                remote,
                path.ends_with("/ClearWebHistory"),
                decode_proto::<pb::AccountRef>(bytes)?,
            )
            .await?,
        ),
        "/volvox.v1.ModelService/RefreshCatalog" => {
            let catalog = remote
                .refresh_catalog(decode_proto::<pb::AccountRef>(bytes)?)
                .await?;
            let record = codec::catalog_from(catalog.clone());
            host.service
                .store
                .put(&catalog.account_id, "catalog", "models", &record)?;
            let mut a: Account = host
                .service
                .store
                .get("local", "account", &catalog.account_id)?;
            a.state = "ready".into();
            host.service.store.put("local", "account", &a.id, &a)?;
            Some(catalog.encode_to_vec())
        }
        _ => None,
    };
    Ok(value)
}

async fn dispatch_clear_web_history(
    host: &Host,
    remote: &RpcClient,
    starting: bool,
    request: pb::AccountRef,
) -> Result<Vec<u8>> {
    let local_cutoff = now_ms();
    if starting {
        host.service.ensure_no_active_agents(&request.account_id)?;
    }
    let info = remote.get_info(pb::Empty {}).await?;
    if info.role != "provider"
        || host
            .expected_provider_server_id()
            .is_some_and(|expected| expected != info.server_id)
    {
        return Err(ServiceError::invalid(
            "provider daemon identity changed; reconnect before clearing web history",
        ));
    }
    let status = if starting {
        remote.clear_web_history(request).await?
    } else {
        remote.get_web_history_cleanup(request).await?
    };
    let scope_id = format!("{}:{}", info.server_id, status.account_id);
    if starting {
        host.service.store.put(
            "local",
            "web_history_scope",
            &scope_id,
            &WebHistoryScope {
                started_at: status.started_at,
                local_cutoff,
            },
        )?;
    }
    if status.state == "completed"
        || status.deleted > 0 && matches!(status.state.as_str(), "failed" | "interrupted")
    {
        let scope =
            match host
                .service
                .store
                .get::<WebHistoryScope>("local", "web_history_scope", &scope_id)
            {
                Ok(scope) => Some(scope),
                Err(error) if error.code == ErrorCode::NotFound => None,
                Err(error) => return Err(error),
            };
        if let Some(scope) = scope.filter(|scope| scope.started_at == status.started_at) {
            if status.state == "completed" {
                host.service.mark_web_history_deleted(
                    &status.account_id,
                    None,
                    Some((&info.server_id, scope.local_cutoff)),
                )?;
            } else {
                // Invalidate cache reuse without claiming
                // that every session was actually deleted.
                host.service.invalidate_web_history_sessions(
                    &status.account_id,
                    &info.server_id,
                    scope.local_cutoff,
                )?;
            }
        }
        // A different workspace may have started this batch.
        // Exact remote IDs avoid guessing a local clock cutoff
        // from an old terminal status on startup.
        let deleted = remote
            .list_provider_sessions(pb::ListProviderSessionsRequest {
                account_id: Some(status.account_id.clone()),
                mode: pb::ProviderSessionMode::Unspecified as i32,
                state: pb::ProviderSessionState::Deleted as i32,
            })
            .await?
            .sessions
            .into_iter()
            .filter(|session| {
                session.account_id == status.account_id
                    && session.state == pb::ProviderSessionState::Deleted as i32
            })
            .map(|session| session.id)
            .collect::<std::collections::HashSet<_>>();
        for mut session in host.service.store.list::<Session>("local", "session")? {
            if session.account_id != status.account_id
                || !session
                    .remote_session_id
                    .as_ref()
                    .is_some_and(|id| deleted.contains(id))
            {
                continue;
            }
            let record =
                match host
                    .service
                    .store
                    .get::<RemoteTurnRef>(&session.id, "remote", "turn")
                {
                    Ok(record) => record,
                    Err(error) if error.code == ErrorCode::NotFound => continue,
                    Err(error) => return Err(error),
                };
            if record.server_id == info.server_id {
                session.state = SessionState::Deleted;
                host.service
                    .store
                    .put("local", "session", &session.id, &session)?;
            }
        }
    }
    let state = codec::web_history_from(&status);
    host.service
        .store
        .put("local", "web_history_cleanup", &status.account_id, &state)?;
    Ok(status.encode_to_vec())
}

pub(super) fn sync_provider_cache(store: &Store, providers: &[pb::ProviderInfo]) {
    let existing: std::collections::HashMap<String, crate::provider::ProviderInfo> = store
        .list::<crate::provider::ProviderInfo>("local", super::relay::PROVIDER_CACHE_KIND)
        .unwrap_or_default()
        .into_iter()
        .map(|info| (info.id.clone(), info))
        .collect();
    sync_provider_cache_with_existing(store, providers, &existing);
}

fn sync_provider_cache_with_existing(
    store: &Store,
    providers: &[pb::ProviderInfo],
    existing: &std::collections::HashMap<String, crate::provider::ProviderInfo>,
) {
    let incoming_ids: std::collections::HashSet<&str> =
        providers.iter().map(|p| p.id.as_str()).collect();
    for id in existing.keys() {
        if !incoming_ids.contains(id.as_str()) {
            let _ = store.delete("local", super::relay::PROVIDER_CACHE_KIND, id);
        }
    }
    for p in providers {
        let info = codec::provider_info_from(p.clone());
        if existing.get(&info.id) != Some(&info) {
            let _ = store.put("local", super::relay::PROVIDER_CACHE_KIND, &info.id, &info);
        }
    }
}

pub(super) fn sync_provider_host_cache(store: &Store, status: &pb::HostStatus) -> Result<()> {
    let db_snapshot = store.provider_sync_db_snapshot()?;
    sync_provider_cache_with_existing(store, &status.providers, &db_snapshot.providers);
    let incoming_ids: std::collections::HashSet<&str> =
        status.accounts.iter().map(|a| a.id.as_str()).collect();
    let existing_accounts: std::collections::HashMap<String, Account> = store
        .list::<Account>("local", "account")?
        .into_iter()
        .map(|a| (a.id.clone(), a))
        .collect();
    for id in existing_accounts.keys() {
        if !incoming_ids.contains(id.as_str()) {
            let _ = store.delete("local", "account", id);
        }
    }
    for account in &status.accounts {
        let existing_account = existing_accounts.get(&account.id);
        let browser = account
            .browser
            .clone()
            .map(codec::account_browser_from)
            .transpose()?;
        let incoming = Account {
            id: account.id.clone(),
            provider: if account.provider.is_empty() {
                default_provider()
            } else {
                account.provider.clone()
            },
            state: account.state.clone(),
            identity: account.identity.clone().filter(|s| !s.trim().is_empty()),
            label: account.label.clone().filter(|s| !s.trim().is_empty()),
            browser,
            api_key_env: account.api_key_env.clone().filter(|s| !s.trim().is_empty()),
            user_field: existing_account.and_then(|existing| existing.user_field.clone()),
            header_names: account.header_names.clone(),
            credentials_configured: account.credentials_configured,
        };
        if existing_account != Some(&incoming) {
            store.put("local", "account", &account.id, &incoming)?;
        }
        if let Some(catalog) = &account.catalog {
            let record = codec::catalog_from(catalog.clone());
            let existing_catalog = db_snapshot.catalogs.get(&account.id);
            if existing_catalog.map_or(record != ModelCatalogRecord::default(), |c| *c != record) {
                store.put(&account.id, "catalog", "models", &record)?;
            }
        }
        let login = account.login.clone().map(codec::login_status_from);
        let saved = db_snapshot
            .account_logins
            .get(&incoming.id)
            .and_then(|v| v.clone());
        if saved != login {
            store.put("local", "account_login", &incoming.id, &login)?;
        }
    }
    if let Some(active) = status
        .active_account_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        if incoming_ids.contains(active) && store.active_account_id()?.as_deref() != Some(active) {
            store.set_active_account_id(active)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod login_cache_tests {
    use super::*;

    #[test]
    fn remote_login_catalog_is_cached_without_rewriting_unchanged_values() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let browser = AccountBrowser {
            port: crate::browser_host::DEFAULT_CDP_PORT,
            user_data_dir: directory.path().join("profiles/fixture"),
            profile_directory: None,
            managed: true,
            driver: BrowserDriverMode::Cdp,
        };
        let account = Account {
            id: "fixture".into(),
            provider: default_provider(),
            state: "awaiting_human".into(),
            identity: Some("alice@example.com".into()),
            label: Some("alice@example.com".into()),
            browser: Some(browser.clone()),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store
            .put("local", "account", &account.id, &account)
            .unwrap();
        let catalog = ModelCatalogRecord {
            models: vec![ModelOption {
                label: "fixture model".into(),
                mode_id: "fixture".into(),
                ..Default::default()
            }],
            checked_at: Some(123),
            ..Default::default()
        };
        let status = pb::HostStatus {
            server_id: "browser-fixture".into(),
            active_account_id: Some(account.id.clone()),
            accounts: vec![pb::AccountStatus {
                id: account.id.clone(),
                provider: account.provider.clone(),
                state: "ready".into(),
                identity: account.identity.clone(),
                label: account.label.clone(),
                browser: Some(codec::account_browser_to(browser)),
                browser_active: true,
                active: true,
                selected_model: None,
                catalog: Some(codec::catalog_to(&account.id, "browser-fixture", catalog)),
                login: Some(pb::LoginStatus {
                    state: "ready".into(),
                    error: String::new(),
                }),
                ..Default::default()
            }],
            ..Default::default()
        };
        sync_provider_host_cache(&store, &status).unwrap();
        assert_eq!(
            store
                .get::<Account>("local", "account", &account.id)
                .unwrap()
                .state,
            "ready"
        );
        assert_eq!(
            store.model_catalog_record(&account.id).unwrap().models[0].label,
            "fixture model"
        );
        assert_eq!(
            crate::account::account_login_status(&store, &account.id)
                .unwrap()
                .state,
            "ready"
        );
        assert_eq!(
            store.active_account_id().unwrap().as_deref(),
            Some(account.id.as_str())
        );
        let before = store.total_changes();
        sync_provider_host_cache(&store, &status).unwrap();
        assert_eq!(store.total_changes(), before);
        let mut cleared = status;
        cleared.accounts[0].login = None;
        sync_provider_host_cache(&store, &cleared).unwrap();
        assert!(crate::account::account_login_status(&store, &account.id).is_none());
    }

    #[test]
    fn sync_provider_host_cache_unconditionally_prunes_stale_providers() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let stale = crate::provider::ProviderInfo {
            id: "stale-api".into(),
            name: "Stale API".into(),
            version: "v1".into(),
            transport: ProviderTransport::Api,
            kind: "openai_compat".into(),
            source: "runtime".into(),
            endpoint: None,
            default_model: "stale-1".into(),
            capabilities: crate::provider::ProviderCapabilities::default(),
            auth_mode: AuthMode::ApiKey,
            preset: None,
            context_window: None,
            warnings: vec![],
            inline_prompt_chars: crate::provider::DEFAULT_INLINE_PROMPT_CHARS,
            allow_anonymous: false,
            first_byte_timeout_secs: Some(30),
        };
        store
            .put(
                "local",
                super::super::relay::PROVIDER_CACHE_KIND,
                &stale.id,
                &stale,
            )
            .unwrap();

        // Syncing an authoritative status with an empty providers list must prune stale entries.
        let empty_status = pb::HostStatus {
            server_id: "srv-1".into(),
            providers: Vec::new(),
            accounts: Vec::new(),
            ..Default::default()
        };
        sync_provider_host_cache(&store, &empty_status).unwrap();
        assert!(store
            .get::<crate::provider::ProviderInfo>(
                "local",
                super::super::relay::PROVIDER_CACHE_KIND,
                "stale-api",
            )
            .is_err());
    }

    #[tokio::test]
    async fn set_active_account_syncs_missing_provider_into_workspace_cache() {
        let prov_dir = tempfile::tempdir().unwrap();
        let prov_empty = prov_dir.path().join("providers");
        let provider_host = super::super::host::Host::provider_with_providers_dir(
            prov_dir.path(),
            Some(&prov_empty),
        )
        .unwrap();

        let ws_dir = tempfile::tempdir().unwrap();
        let ws_host = super::super::relay::workspace_with_provider(
            ws_dir.path(),
            super::super::client::Connection::Local,
            Some(std::sync::Arc::clone(&provider_host)),
        )
        .await
        .unwrap();

        // Another client adds a new API provider + account directly on the Provider Host.
        let prov_client = RpcClient::embedded(
            std::sync::Arc::clone(&provider_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        prov_client
            .upsert_provider(pb::UpsertProviderRequest {
                provider: Some(pb::ProviderSpec {
                    id: "late-api".into(),
                    name: "Late API".into(),
                    version: "v1".into(),
                    default_model: Some("late-model".into()),
                    capabilities: Some(pb::ProviderCapabilities {
                        native_tools: true,
                        streaming: true,
                        ..Default::default()
                    }),
                    config: Some(pb::provider_spec::Config::OpenaiCompat(
                        pb::OpenAiCompatConfig {
                            base_url: "http://127.0.0.1:9/v1".into(),
                            auth_mode: pb::AuthMode::ApiKey as i32,
                            ..Default::default()
                        },
                    )),
                }),
                ensure_default_account: true,
                initial_credentials: Some(pb::AccountCredentials {
                    api_key: Some("sk-late".into()),
                    ..Default::default()
                }),
                set_active: false,
            })
            .await
            .unwrap();

        assert!(
            ws_host.service.provider_info("late-api").is_none(),
            "workspace cache should not yet know about out-of-band provider"
        );

        let ws_client = RpcClient::embedded(
            std::sync::Arc::clone(&ws_host),
            tokio::runtime::Handle::current(),
        )
        .unwrap();
        ws_client
            .set_active_account(pb::AccountRef {
                account_id: "late-api".into(),
            })
            .await
            .unwrap();

        let synced = ws_host
            .service
            .provider_info("late-api")
            .expect("SetActiveAccount must backfill missing provider into workspace cache");
        assert_eq!(synced.transport, ProviderTransport::Api);
        assert!(synced.capabilities.native_tools);

        ws_client.close().await.unwrap();
        ws_host.shutdown();
        prov_client.close().await.unwrap();
        provider_host.shutdown();
    }
}
