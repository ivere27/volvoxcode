use crate::{
    browser_host as browser,
    domain::*,
    provider::{
        suggest_account_id, validate_provider_id, Provider, ProviderContext, ProviderRegistry,
    },
    secrets::SecretStore,
    store::Store,
};
use std::time::Duration;
pub(crate) mod login;
pub(crate) const MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const WEB_USAGE_TIMEOUT: Duration = Duration::from_secs(120);
pub(crate) const WEB_USAGE_DOM_GRACE: Duration = Duration::from_secs(15);
pub(crate) const BROWSER_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

pub(crate) fn browser_tool_tab(
    browser_cfg: &AccountBrowser,
) -> Result<(
    u16,
    browser::TargetInfo,
    Option<browser::BrowserContextGuard>,
)> {
    browser_tool_tab_with_lease(browser_cfg, None)
}

pub(crate) fn browser_tool_tab_with_lease(
    browser_cfg: &AccountBrowser,
    lease_key: Option<&str>,
) -> Result<(
    u16,
    browser::TargetInfo,
    Option<browser::BrowserContextGuard>,
)> {
    let port = if crate::web::allow_private_env() {
        let opts = browser::LaunchOptions::headless_browser(browser_cfg, "about:blank");
        browser::ensure_browser(&opts)
            .map_err(|e| ServiceError::backend(e, false))?
            .port
    } else {
        browser_cfg.effective_port()
    };
    browser::create_browser_tool_tab_with_lease(port, lease_key)
        .map_err(|e| ServiceError::backend(e, false))
}

/// Render an external page in an isolated browser without touching provider chats.
pub fn browser_fetch(
    browser_cfg: &AccountBrowser,
    url: &str,
    wait_ms: u32,
    max_chars: usize,
    cancel: crate::agent::CancelToken,
) -> Result<crate::gemini::BrowserFetchOutput> {
    cancel
        .check()
        .map_err(|e| ServiceError::backend(e, false))?;
    crate::web::validate_http_url(url, crate::web::allow_private_env()).map_err(|e| {
        let mut error = ServiceError::invalid(e);
        error.stage = "browser_fetch".into();
        error
    })?;
    let (port, target, _context) = browser_tool_tab(browser_cfg)?;
    let _close = browser::CloseTabGuard::new(port, target.id.clone());
    crate::gemini::fetch_page(
        port,
        target,
        url,
        wait_ms,
        max_chars,
        cancel,
        std::time::Instant::now() + BROWSER_FETCH_TIMEOUT,
    )
    .map_err(|message| {
        let mut error = ServiceError::backend(message, false);
        error.stage = "browser_fetch".into();
        error
    })
}

/// Read the account's own usage page without creating a model turn or updating
/// its model catalog.
pub fn web_usage(
    browser_cfg: &AccountBrowser,
    account: &Account,
    provider: &dyn Provider,
    cancel: crate::agent::CancelToken,
) -> Result<WebUsageReport> {
    let Some(web) = provider.as_web() else {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "usage",
            format!(
                "provider '{}' does not support web usage",
                provider.info().id
            ),
        ));
    };
    web.read_usage(&ProviderContext::stateless(), browser_cfg, account, cancel)
}

/// Delegate web usage inspection to the account's configured provider.
pub fn web_usage_with_store(
    store: Option<&Store>,
    account: &Account,
    provider: &dyn Provider,
    cancel: crate::agent::CancelToken,
) -> Result<WebUsageReport> {
    web_usage_with_store_and_tab_pool(store, None, account, provider, cancel)
}

pub fn web_usage_with_store_and_tab_pool(
    store: Option<&Store>,
    tab_pool: Option<&std::sync::Arc<crate::tab_pool::TabPool>>,
    account: &Account,
    provider: &dyn Provider,
    cancel: crate::agent::CancelToken,
) -> Result<WebUsageReport> {
    let Some(web) = provider.as_web() else {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "usage",
            format!(
                "provider '{}' does not support web usage",
                provider.info().id
            ),
        ));
    };
    let ctx = match store {
        Some(store) => ProviderContext::with_store(store).with_opt_tab_pool(tab_pool),
        None => ProviderContext::stateless().with_opt_tab_pool(tab_pool),
    };
    let browser_cfg = ctx.browser_for_account(account)?;
    web.read_usage(&ctx, &browser_cfg, account, cancel)
}

pub fn account_login_status(store: &Store, account_id: &str) -> Option<LoginStatus> {
    store
        .get::<Option<LoginStatus>>("local", "account_login", account_id)
        .ok()
        .flatten()
}

fn port_allocation_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn allocate_cdp_port_locked(store: &Store, exclude_account_id: Option<&str>) -> Result<u16> {
    let mut used: std::collections::HashSet<u16> = store
        .list::<Account>("local", "account")?
        .into_iter()
        .filter(|a| exclude_account_id.is_none_or(|ex| a.id != ex))
        .filter_map(|a| a.browser.map(|b| b.port))
        .filter(|&p| p > 0)
        .collect();
    if let Ok(tools_browser) = store.get::<AccountBrowser>("local", "runtime", "browser_tools") {
        if exclude_account_id != Some("browser-tools") && tools_browser.port > 0 {
            used.insert(tools_browser.port);
        }
    }
    let start = browser::DEFAULT_CDP_PORT;
    let end = start.saturating_add(500);
    for port in start..=end {
        if used.contains(&port) {
            continue;
        }
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    Err(ServiceError::invalid(
        "no free CDP port available for managed browser profile",
    ))
}

/// Allocate a unique managed CDP port for a Web Account, starting at `DEFAULT_CDP_PORT` (9222).
/// Skips ports already assigned in `store` and ports currently bound on loopback.
pub fn allocate_cdp_port(store: &Store, exclude_account_id: Option<&str>) -> Result<u16> {
    let _guard = port_allocation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    allocate_cdp_port_locked(store, exclude_account_id)
}

/// Lazily ensures the shared `browser-tools` managed profile (used when API accounts invoke
/// private-network `BrowserFetch` / `BrowserControl`) has a stable persisted CDP port.
pub fn ensure_browser_tools_browser(store: &Store) -> Result<AccountBrowser> {
    let _guard = port_allocation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Ok(mut existing) = store.get::<AccountBrowser>("local", "runtime", "browser_tools") {
        if existing.port > 0 {
            return Ok(existing);
        }
        existing.port = allocate_cdp_port_locked(store, Some("browser-tools"))?;
        store.put("local", "runtime", "browser_tools", &existing)?;
        return Ok(existing);
    }
    let port = allocate_cdp_port_locked(store, Some("browser-tools"))?;
    let browser = AccountBrowser::managed("browser-tools", port);
    store.put("local", "runtime", "browser_tools", &browser)?;
    Ok(browser)
}

/// Lazily ensures a Web Account has an `AccountBrowser` configuration with a dedicated port
/// persisted on its `Account` record.
pub fn ensure_account_browser(store: &Store, account_id: &str) -> Result<AccountBrowser> {
    let _guard = port_allocation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut account: Account = store.get("local", "account", account_id)?;
    if let Some(mut browser) = account.browser.clone() {
        if browser.port > 0 {
            return Ok(browser);
        }
        browser.port = allocate_cdp_port_locked(store, Some(&account.id))?;
        account.browser = Some(browser.clone());
        store.put("local", "account", &account.id, &account)?;
        return Ok(browser);
    }
    let port = allocate_cdp_port_locked(store, Some(&account.id))?;
    let browser = AccountBrowser::managed(&account.id, port);
    account.browser = Some(browser.clone());
    store.put("local", "account", &account.id, &account)?;
    Ok(browser)
}

/// Verify the 1-profile = 1-login invariant.
///
/// - If `account.identity` is `None` and `observed` is `Some(email)`, binds `account.identity`
///   permanently to the normalized email (and sets `label` if absent).
/// - If `account.identity` is `Some(bound)` and `observed` is `Some(obs)` with `obs != bound`,
///   immediately fails with `ErrorCode::AuthRequired`.
pub fn verify_single_identity(
    store: Option<&Store>,
    account: &Account,
    observed: Option<&str>,
) -> Result<()> {
    let Some(obs) = observed.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let obs_norm = obs.to_ascii_lowercase();
    if let Some(bound) = account
        .identity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !obs_norm.eq_ignore_ascii_case(bound) {
            return Err(ServiceError::new(
                ErrorCode::AuthRequired,
                "identity",
                format!(
                    "Profile '{}' is bound to '{}', but Chrome is signed in as '{}'. Sign back in as '{}' or create a separate account.",
                    account.id, bound, obs_norm, bound
                ),
            ));
        }
        return Ok(());
    }
    if let Some(store) = store {
        if let Ok(mut persisted) = store.get::<Account>("local", "account", &account.id) {
            if persisted.identity.is_none() {
                persisted.identity = Some(obs_norm.clone());
                if persisted.label.is_none() {
                    persisted.label = Some(obs_norm);
                }
                let _ = store.put("local", "account", &persisted.id, &persisted);
            }
        }
    }
    Ok(())
}

/// Idempotently ensures a registered provider has at least one `Account` record in the store.
/// Does NOT launch Chrome.
pub fn ensure_provider_account(
    store: &Store,
    providers: &ProviderRegistry,
    provider_id: &str,
) -> Result<Account> {
    let provider_id = if provider_id.trim().is_empty() {
        default_provider()
    } else {
        provider_id.trim().to_owned()
    };
    let provider = providers.resolve(&provider_id)?;
    let provider_accounts = store.accounts_for_provider(&provider_id)?;
    if !provider_accounts.is_empty() {
        let active_id = store.active_account_id()?;
        let chosen = active_id
            .as_deref()
            .and_then(|aid| provider_accounts.iter().find(|a| a.id == aid))
            .or_else(|| provider_accounts.iter().find(|a| a.state == "ready"))
            .unwrap_or(&provider_accounts[0])
            .clone();
        if active_id.is_none() {
            let _ = store.set_active_account_id(&chosen.id);
        }
        return Ok(chosen);
    }
    let all_accounts = store.list::<Account>("local", "account")?;
    let existing_ids: Vec<&str> = all_accounts.iter().map(|a| a.id.as_str()).collect();
    let new_id = suggest_account_id(&provider_id, &existing_ids);
    let initial_state = if provider
        .as_api()
        .is_some_and(|api| api.auth_mode() == AuthMode::Optional)
    {
        "ready"
    } else {
        "auth_required"
    };
    let _port_guard = provider.as_web().map(|_| {
        port_allocation_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    });
    let browser = if provider.as_web().is_some() {
        let port = allocate_cdp_port_locked(store, Some(&new_id))?;
        Some(AccountBrowser::managed(&new_id, port))
    } else {
        None
    };
    let account = Account {
        id: new_id,
        provider: provider_id,
        state: initial_state.into(),
        identity: None,
        label: None,
        browser,
        api_key_env: None,
        user_field: None,
        header_names: Vec::new(),
        credentials_configured: false,
    };
    store.put("local", "account", &account.id, &account)?;
    drop(_port_guard);
    if store.active_account_id()?.is_none() {
        store.set_active_account_id(&account.id)?;
    }
    Ok(account)
}

pub fn probe(
    store: &Store,
    secrets: Option<&SecretStore>,
    account: &mut Account,
    provider: &dyn Provider,
) -> Result<ModelCatalogRecord> {
    probe_with_input_lock(store, secrets, None, account, provider)
}

pub fn probe_with_input_lock(
    store: &Store,
    secrets: Option<&SecretStore>,
    input_lock: Option<&std::sync::Arc<std::sync::Mutex<()>>>,
    account: &mut Account,
    provider: &dyn Provider,
) -> Result<ModelCatalogRecord> {
    probe_with_context(store, secrets, input_lock, None, account, provider)
}

pub fn probe_with_context(
    store: &Store,
    secrets: Option<&SecretStore>,
    input_lock: Option<&std::sync::Arc<std::sync::Mutex<()>>>,
    tab_pool: Option<&std::sync::Arc<crate::tab_pool::TabPool>>,
    account: &mut Account,
    provider: &dyn Provider,
) -> Result<ModelCatalogRecord> {
    let ctx = match (secrets, input_lock) {
        (Some(secrets), Some(lock)) => ProviderContext::with_all(store, secrets, lock),
        (Some(secrets), None) => ProviderContext::with_store_and_secrets(store, secrets),
        (None, Some(lock)) => ProviderContext::with_store_and_input_lock(store, lock),
        (None, None) => ProviderContext::with_store(store),
    }
    .with_opt_tab_pool(tab_pool);
    let result = provider.discover_models(&ctx, account, crate::agent::CancelToken::new());
    persist_probe(store, account, provider.info().transport, &result)?;
    result
}

pub(crate) fn persist_probe(
    store: &Store,
    account: &mut Account,
    transport: ProviderTransport,
    result: &Result<ModelCatalogRecord>,
) -> Result<()> {
    if let Ok(capabilities) = result {
        store.put(&account.id, "catalog", "models", capabilities)?;
        store.put(&account.id, "capability", "current", capabilities)?;
    }
    // Reload the latest persisted account so fields written during discovery
    // (identity/label from verify_single_identity or browser from ensure_account_browser)
    // are never clobbered by a stale snapshot.
    if let Ok(fresh) = store.get::<Account>("local", "account", &account.id) {
        *account = fresh;
    }
    account.state = match &result {
        Ok(_) => "ready".into(),
        Err(e) if e.code == ErrorCode::AuthRequired => "auth_required".into(),
        Err(e) if e.code == ErrorCode::VerificationRequired => "awaiting_human".into(),
        Err(_) if transport == ProviderTransport::Api => {
            if account.state == "ready" || account.state == "auth_required" {
                account.state.clone()
            } else {
                "ready".into()
            }
        }
        Err(_) => "adapter_error".into(),
    };
    store.put("local", "account", &account.id, account)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_account(
    store: &Store,
    secrets: &SecretStore,
    providers: &ProviderRegistry,
    provider_id: &str,
    account_id: Option<&str>,
    label: Option<&str>,
    identity: Option<&str>,
    api_key_env: Option<&str>,
    user_field: Option<&str>,
    credentials: Option<AccountCredentialsInput>,
    set_active: bool,
) -> Result<Account> {
    let provider_id = if provider_id.trim().is_empty() {
        default_provider()
    } else {
        provider_id.trim().to_owned()
    };
    let provider = providers.resolve(&provider_id)?;
    let is_web = provider.as_web().is_some();
    let existing_accounts = store.list::<Account>("local", "account")?;
    let initial_state = if provider.info().allow_anonymous {
        "ready"
    } else {
        "auth_required"
    };
    let mut account = if let Some(id) = account_id.map(str::trim).filter(|s| !s.is_empty()) {
        validate_provider_id(id)?;
        match existing_accounts.iter().find(|a| a.id == id) {
            Some(existing) => {
                if existing.provider != provider_id {
                    return Err(ServiceError::invalid(format!(
                        "account '{}' belongs to provider '{}', not '{}'",
                        existing.id, existing.provider, provider_id
                    )));
                }
                existing.clone()
            }
            None => Account {
                id: id.to_owned(),
                provider: provider_id.clone(),
                state: initial_state.into(),
                identity: None,
                label: None,
                browser: None,
                api_key_env: None,
                user_field: None,
                header_names: Vec::new(),
                credentials_configured: false,
            },
        }
    } else {
        let existing_ids: Vec<&str> = existing_accounts.iter().map(|a| a.id.as_str()).collect();
        let new_id = suggest_account_id(&provider_id, &existing_ids);
        Account {
            id: new_id,
            provider: provider_id.clone(),
            state: initial_state.into(),
            identity: None,
            label: None,
            browser: None,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        }
    };

    let _port_guard = (is_web && account.browser.is_none()).then(|| {
        port_allocation_lock()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    });
    if is_web && account.browser.is_none() {
        let port = allocate_cdp_port_locked(store, Some(&account.id))?;
        account.browser = Some(AccountBrowser::managed(&account.id, port));
    }

    if let Some(v) = label {
        let trimmed = v.trim();
        account.label = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(v) = identity {
        let trimmed = v.trim();
        account.identity = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(v) = api_key_env {
        let trimmed = v.trim();
        account.api_key_env = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(v) = user_field {
        let trimmed = v.trim();
        account.user_field = (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }

    if let Some(creds) = credentials {
        if let Some(v) = creds.api_key_env.as_deref() {
            let trimmed = v.trim();
            account.api_key_env = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        if let Some(v) = creds.user_field.as_deref() {
            let trimmed = v.trim();
            account.user_field = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        }
        let touches_secrets = creds.api_key.is_some()
            || !creds.headers.is_empty()
            || creds.clear_api_key
            || creds.clear_headers;
        if touches_secrets {
            let saved = secrets.upsert_account(&account.id, &creds)?;
            account.header_names = saved.header_names();
            account.credentials_configured = !saved.is_empty();
        }
    }

    if let Some(api) = provider.as_api() {
        if account.state != "disabled" {
            let usable = crate::provider::api::has_usable_credentials(
                Some(secrets),
                &account,
                api.auth_mode(),
                api.default_api_key_env(),
            );
            account.state = if usable { "ready" } else { "auth_required" }.into();
        }
    }

    store.put("local", "account", &account.id, &account)?;
    if set_active || store.active_account_id()?.is_none() {
        store.set_active_account_id(&account.id)?;
    }
    Ok(account)
}

pub fn delete_account(store: &Store, secrets: &SecretStore, account_id: &str) -> Result<()> {
    let account_id = account_id.trim();
    if account_id.is_empty() {
        return Err(ServiceError::invalid("account_id is required"));
    }
    let account: Account = store.get("local", "account", account_id)?;
    if store.list::<Run>("local", "run")?.iter().any(|r| {
        r.request.account_id == account_id
            && ["queued", "preparing", "submitted", "running"].contains(&r.state.as_str())
    }) {
        return Err(ServiceError::invalid(format!(
            "cancel active runs for account '{account_id}' before deleting it"
        )));
    }
    if let Some(browser_cfg) = account.browser.as_ref() {
        if browser_cfg.is_managed()
            && browser::validate_managed_profile(&browser_cfg.user_data_dir).is_ok()
        {
            let port = browser_cfg.effective_port();
            if let Some(meta) = browser::inspect_running_cdp(port) {
                if meta.matches_browser(browser_cfg) {
                    let _ = browser::close_browser_port(port);
                    browser::wait_for_profile_unlock(
                        &browser_cfg.user_data_dir,
                        Duration::from_secs(5),
                    );
                }
            }
            if browser_cfg.user_data_dir.exists() {
                let _ = std::fs::remove_dir_all(&browser_cfg.user_data_dir);
            }
        }
    }
    let _ = invalidate_account_sessions(store, account_id);
    secrets.delete_account(account_id)?;
    let _ = store.delete("local", "account_login", account_id);
    let _ = store.delete("local", "web_history_cleanup", account_id);
    let _ = store.delete(account_id, "catalog", "models");
    let _ = store.delete(account_id, "capability", "current");
    let _ = store.delete(account_id, "runtime", "selection");
    let _ = store.delete(account_id, "runtime", "system_tab");
    let _ = store.delete(account_id, "runtime", "tab_pool");
    store.delete("local", "account", account_id)?;
    if store.active_account_id()?.as_deref() == Some(account_id) {
        let remaining = store.list::<Account>("local", "account")?;
        if let Some(next) = remaining
            .iter()
            .find(|a| a.state == "ready")
            .or_else(|| remaining.first())
        {
            store.set_active_account_id(&next.id)?;
        } else {
            store.delete("local", "runtime", "active_account")?;
        }
    }
    Ok(())
}

pub fn browser_status(store: &Store, account_id: &str) -> Result<BrowserStatusRecord> {
    let account: Account = store.get("local", "account", account_id)?;
    let browser_cfg = match account.browser.clone() {
        Some(browser) => browser,
        None => ensure_account_browser(store, &account.id)?,
    };
    let port = browser_cfg.effective_port();
    let version = browser::fetch_version(port).ok();
    let running = version
        .as_ref()
        .and_then(|_| browser::inspect_running_cdp(port));
    let profile_matches = running
        .as_ref()
        .map(|meta| meta.matches_browser(&browser_cfg));
    let active_in_browser = profile_matches == Some(true);
    let capability: ModelCatalogRecord = store
        .get(&account.id, "capability", "current")
        .unwrap_or_default();
    let owned = store
        .list::<Session>("local", "session")?
        .iter()
        .filter(|s| s.account_id == account.id && !s.is_inactive())
        .count() as u64;
    Ok(BrowserStatusRecord {
        account_id: account.id.clone(),
        provider_id: account.provider.clone(),
        active_in_browser,
        connected: version.is_some() && active_in_browser,
        endpoint: format!("http://127.0.0.1:{port}"),
        browser: if active_in_browser {
            version.map(|v| v.browser)
        } else {
            None
        },
        user_data_dir: browser_cfg.user_data_dir,
        profile_directory: browser_cfg.profile_directory,
        profile_matches,
        headless: if active_in_browser {
            running.map(|m| m.is_hidden_or_headless())
        } else {
            None
        },
        owned_sessions: owned,
        last_verified_sign_in: capability.signed_in,
        checked_at: capability.checked_at,
        login: account_login_status(store, &account.id),
    })
}

pub fn attach(store: &Store, account_id: &str, port: u16) -> Result<BrowserStatusRecord> {
    let mut account: Account = store.get("local", "account", account_id)?;
    if port == 0
        || store
            .list::<Account>("local", "account")?
            .iter()
            .any(|a| a.id != account_id && a.browser.as_ref().is_some_and(|b| b.port == port))
    {
        return Err(ServiceError::invalid(
            "CDP port is zero or already assigned to another account",
        ));
    }
    if store
        .list::<Session>("local", "session")?
        .iter()
        .any(|s| s.account_id == account_id && !s.is_inactive())
    {
        return Err(ServiceError::invalid(
            "close owned sessions before attaching another browser",
        ));
    }
    let running = browser::inspect_running_cdp(port).ok_or_else(|| {
        ServiceError::invalid("cannot verify a running Chrome profile on this port")
    })?;
    if browser::validate_managed_profile(std::path::Path::new(&running.user_data_dir)).is_ok() {
        return Err(ServiceError::invalid(
            "cannot externally attach a managed volvoxcode Chrome profile; use managed mode instead",
        ));
    }
    if let Some(prev) = account.browser.as_ref().filter(|b| b.is_managed()) {
        let _ = close_account_managed_browser(store, account_id, prev);
    }
    account.browser = Some(AccountBrowser::external(
        port,
        crate::domain::canonicalize_clean(std::path::Path::new(&running.user_data_dir))
            .map_err(ServiceError::storage)?,
        Some(running.profile_dir),
    ));
    // Switching to an external browser profile unbinds the prior profile's identity so
    // the first verification binds to whoever is signed into the attached profile.
    account.identity = None;
    account.state = "auth_required".into();
    store.put("local", "account", &account.id, &account)?;
    store.put(
        &account.id,
        "catalog",
        "models",
        &ModelCatalogRecord::default(),
    )?;
    store.put(
        &account.id,
        "capability",
        "current",
        &ModelCatalogRecord::default(),
    )?;
    store.put(
        &account.id,
        "runtime",
        "selection",
        &RuntimeSelection::default(),
    )?;
    invalidate_account_sessions(store, &account.id)?;
    browser_status(store, account_id)
}

pub fn detach(store: &Store, account_id: &str) -> Result<BrowserStatusRecord> {
    let _port_guard = port_allocation_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut account: Account = store.get("local", "account", account_id)?;
    ensure_no_active_account_runs(store, account_id, "detaching browser")?;
    let port = allocate_cdp_port_locked(store, Some(account_id))?;
    account.browser = Some(AccountBrowser::managed(&account.id, port));
    // Reverting to a fresh managed profile unbinds the external profile's identity.
    account.identity = None;
    account.state = "auth_required".into();
    store.put("local", "account", &account.id, &account)?;
    drop(_port_guard);
    store.put(
        &account.id,
        "catalog",
        "models",
        &ModelCatalogRecord::default(),
    )?;
    store.put(
        &account.id,
        "capability",
        "current",
        &ModelCatalogRecord::default(),
    )?;
    store.put(
        &account.id,
        "runtime",
        "selection",
        &RuntimeSelection::default(),
    )?;
    invalidate_account_sessions(store, &account.id)?;
    browser_status(store, account_id)
}

pub(crate) fn ensure_no_active_account_runs(
    store: &Store,
    account_id: &str,
    action: &str,
) -> Result<()> {
    if store.list::<Run>("local", "run")?.iter().any(|r| {
        r.request.account_id == account_id
            && ["queued", "preparing", "submitted", "running"].contains(&r.state.as_str())
    }) {
        return Err(ServiceError::invalid(format!(
            "cancel active runs for account '{account_id}' before {action}"
        )));
    }
    Ok(())
}

pub(crate) fn invalidate_account_sessions(store: &Store, id: &str) -> Result<()> {
    for mut session in store.list::<Session>("local", "session")? {
        if session.account_id != id {
            continue;
        }
        if !session.is_inactive() {
            let resumable_chat = session.state == SessionState::Ready
                && session.mode == SessionMode::Chat
                && (session.remote_url.is_some() || session.remote_session_id.is_some());
            session.state = if resumable_chat {
                SessionState::Closed
            } else {
                SessionState::Invalidated
            };
            session.target_id = None;
            store.put("local", "session", &session.id, &session)?;
        }
    }
    let _ = crate::tab_pool::save_state(store, id, &crate::tab_pool::TabPoolState::default());
    Ok(())
}

/// Close this account's own managed Chrome instance (if running on its dedicated port)
/// and detach its sessions. Never touches other accounts' Chrome instances.
pub(crate) fn close_account_managed_browser(
    store: &Store,
    account_id: &str,
    browser_cfg: &AccountBrowser,
) -> Result<()> {
    let port = browser_cfg.effective_port();
    if !browser::is_port_alive(port) {
        return Ok(());
    }
    let meta = browser::inspect_running_cdp(port).ok_or_else(|| {
        ServiceError::invalid(format!(
            "cannot verify ownership of the running Chrome instance on CDP port {port}"
        ))
    })?;
    if !meta.matches_browser(browser_cfg) {
        return Err(ServiceError::invalid(format!(
            "CDP port {port} is currently in use by another browser process"
        )));
    }
    let running_dir = std::path::Path::new(&meta.user_data_dir);
    browser::validate_managed_profile(running_dir).map_err(ServiceError::invalid)?;
    browser::close_browser_port(port).map_err(ServiceError::invalid)?;
    browser::wait_for_profile_unlock(running_dir, Duration::from_secs(5));
    let _ = invalidate_account_sessions(store, account_id);
    Ok(())
}

/// Fast-path non-destructive window visibility toggle for a managed browser.
///
/// Returns `Ok(Some(status))` when the requested mode can be satisfied without closing or
/// launching Chrome (e.g., minimizing/restoring an already-running GUI browser, or hiding
/// when Chrome is already headless or stopped). Safe to call under a shared
/// `browser_gate.read_owned()` lock alongside background tasks or active turns.
/// Returns `Ok(None)` when Chrome must be launched or restarted under an exclusive write lock.
pub fn try_set_browser_mode_in_place(
    store: &Store,
    account_id: &str,
    headless: bool,
    provider: &dyn Provider,
) -> Result<Option<BrowserStatusRecord>> {
    let info = provider.info();
    if provider.as_web().is_none() || !info.capabilities.browser_auth {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "browser",
            format!("provider '{}' does not use a managed browser", info.id),
        ));
    }
    let browser_cfg = ensure_account_browser(store, account_id)?;
    if !browser_cfg.is_managed() {
        return Err(ServiceError::invalid(
            "cannot change headless/visible mode of an externally attached Chrome instance; detach first",
        ));
    }
    browser::validate_managed_profile(&browser_cfg.user_data_dir).map_err(ServiceError::invalid)?;
    let port = browser_cfg.effective_port();
    if browser::is_port_alive(port) {
        let meta = browser::inspect_running_cdp(port)
            .ok_or_else(|| ServiceError::invalid("cannot verify browser ownership"))?;
        if !meta.matches_browser(&browser_cfg) {
            return Err(ServiceError::invalid(format!(
                "CDP port {port} is currently in use by another browser process"
            )));
        }
        if !meta.headless {
            if headless {
                if browser::set_browser_window_visible(port, false).is_ok() {
                    let mut status = browser_status(store, account_id)?;
                    status.headless = Some(true);
                    return Ok(Some(status));
                }
            } else {
                let _ = browser::set_browser_window_visible(port, true);
                return Ok(Some(browser_status(store, account_id)?));
            }
        } else if headless {
            return Ok(Some(browser_status(store, account_id)?));
        }
    } else if headless {
        return Ok(Some(browser_status(store, account_id)?));
    }
    Ok(None)
}

pub fn set_browser_mode(
    store: &Store,
    account_id: &str,
    headless: bool,
    provider: &dyn Provider,
) -> Result<BrowserStatusRecord> {
    let info = provider.info();
    let Some(web) = provider.as_web() else {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "browser",
            format!("provider '{}' does not use a managed browser", info.id),
        ));
    };
    if !info.capabilities.browser_auth {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "browser",
            format!("provider '{}' does not use a managed browser", info.id),
        ));
    }
    let browser_cfg = ensure_account_browser(store, account_id)?;
    if !browser_cfg.is_managed() {
        return Err(ServiceError::invalid(
            "cannot change headless/visible mode of an externally attached Chrome instance; detach first",
        ));
    }
    browser::validate_managed_profile(&browser_cfg.user_data_dir).map_err(ServiceError::invalid)?;
    let port = browser_cfg.effective_port();
    if browser::is_port_alive(port) {
        let meta = browser::inspect_running_cdp(port)
            .ok_or_else(|| ServiceError::invalid("cannot verify browser ownership"))?;
        if !meta.matches_browser(&browser_cfg) {
            return Err(ServiceError::invalid(format!(
                "CDP port {port} is currently in use by another browser process"
            )));
        }
        if !meta.headless {
            if headless {
                // Keep the GUI browser process and all open tabs (including Temp tabs) alive
                // by minimizing the window instead of restarting Chrome in headless mode.
                if browser::set_browser_window_visible(port, false).is_ok() {
                    let mut status = browser_status(store, account_id)?;
                    status.headless = Some(true);
                    return Ok(status);
                }
            } else {
                let _ = browser::set_browser_window_visible(port, true);
                return browser_status(store, account_id);
            }
        } else if headless {
            return browser_status(store, account_id);
        }
        ensure_no_active_account_runs(store, account_id, "switching browser mode")?;
        browser::close_browser_port(port).map_err(ServiceError::invalid)?;
        browser::wait_for_profile_unlock(&browser_cfg.user_data_dir, Duration::from_secs(5));
        invalidate_account_sessions(store, account_id)?;
    } else {
        ensure_no_active_account_runs(store, account_id, "switching browser mode")?;
        invalidate_account_sessions(store, account_id)?;
        if headless {
            return browser_status(store, account_id);
        }
    }
    let launch_url = web.default_login_url().unwrap_or("about:blank");
    let opts = browser::LaunchOptions::for_browser(&browser_cfg, headless, launch_url);
    browser::launch_browser(&opts).map_err(|e| ServiceError::backend(e, false))?;
    browser_status(store, account_id)
}

pub fn login(store: &Store, account_id: &str, provider: &dyn Provider) -> Result<()> {
    let info = provider.info();
    let Some(web) = provider.as_web() else {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "login",
            format!("provider '{}' does not use browser sign-in", info.id),
        ));
    };
    if !info.capabilities.browser_auth {
        return Err(ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "login",
            format!("provider '{}' does not use browser sign-in", info.id),
        ));
    }
    let login_url = web.default_login_url().ok_or_else(|| {
        ServiceError::new(
            ErrorCode::UnsupportedCapability,
            "login",
            format!("provider '{}' has no configured login entry_url", info.id),
        )
    })?;
    let browser_cfg = ensure_account_browser(store, account_id)?;
    if !browser_cfg.is_managed() {
        return Err(ServiceError::invalid(
            "cannot open managed login window for an externally attached Chrome instance; detach first",
        ));
    }
    ensure_no_active_account_runs(store, account_id, "opening login")?;
    browser::validate_managed_profile(&browser_cfg.user_data_dir).map_err(ServiceError::invalid)?;
    close_account_managed_browser(store, account_id, &browser_cfg)?;
    invalidate_account_sessions(store, account_id)?;
    let mut account: Account = store.get("local", "account", account_id)?;
    if account.state != "disabled" {
        account.state = "awaiting_human".into();
        store.put("local", "account", &account.id, &account)?;
    }
    let opts = browser::LaunchOptions::for_browser(&browser_cfg, false, login_url);
    browser::launch_browser(&opts).map_err(|e| ServiceError::backend(e, false))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::GeminiWebProvider;

    #[test]
    fn browser_mode_helpers_reject_external_profile_and_invalidate_account_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let acct = Account {
            id: "gemini".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: Some("alice@example.com".into()),
            label: Some("alice@example.com".into()),
            browser: Some(AccountBrowser::external(
                59999,
                dir.path().join("external-profile"),
                None,
            )),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        let sibling = Account {
            id: "gemini-bob".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: Some("bob@example.com".into()),
            label: Some("bob@example.com".into()),
            browser: Some(AccountBrowser::managed("gemini-bob", 9223)),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store.put("local", "account", &acct.id, &acct).unwrap();
        store
            .put("local", "account", &sibling.id, &sibling)
            .unwrap();

        let make_session =
            |sid: &str, account_id: &str, state: SessionState, target: Option<&str>| Session {
                id: sid.into(),
                provider: default_provider(),
                account_id: account_id.into(),
                transport: ProviderTransport::Web,
                mode: SessionMode::Chat,
                target_id: target.map(str::to_string),
                remote_url: None,
                remote_session_id: None,
                history: vec![],
                state,
                model: None,
                thinking: None,
                tool_digest: String::new(),
                remote_turns: 0,
                last_used: 1,
                reuse_scope: None,
            };
        store
            .put(
                "local",
                "session",
                "s-ready",
                &make_session("s-ready", "gemini", SessionState::Ready, Some("t1")),
            )
            .unwrap();
        store
            .put(
                "local",
                "session",
                "s-sibling",
                &make_session("s-sibling", "gemini-bob", SessionState::Ready, Some("t5")),
            )
            .unwrap();

        let mut resumable_chat = make_session(
            "s-chat-resumable",
            "gemini",
            SessionState::Ready,
            Some("t-chat"),
        );
        resumable_chat.remote_url = Some("https://gemini.google.com/app/123".into());
        resumable_chat.remote_turns = 1;
        store
            .put("local", "session", "s-chat-resumable", &resumable_chat)
            .unwrap();

        let mut temp_session =
            make_session("s-temp", "gemini", SessionState::Ready, Some("t-temp"));
        temp_session.mode = SessionMode::Temporary;
        temp_session.remote_url = Some("https://gemini.google.com/app".into());
        store
            .put("local", "session", "s-temp", &temp_session)
            .unwrap();

        // Externally attached profile must be rejected by set_browser_mode.
        let err =
            set_browser_mode(&store, "gemini", true, &GeminiWebProvider::default()).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest);

        // Account invalidation clears only this account's sessions and preserves sibling's sessions.
        invalidate_account_sessions(&store, "gemini").unwrap();
        let ready: Session = store.get("local", "session", "s-ready").unwrap();
        assert_eq!(ready.state, SessionState::Invalidated);
        assert!(ready.target_id.is_none());
        let chat_resumable: Session = store.get("local", "session", "s-chat-resumable").unwrap();
        assert_eq!(chat_resumable.state, SessionState::Closed);
        assert!(chat_resumable.target_id.is_none());
        assert_eq!(
            chat_resumable.remote_url.as_deref(),
            Some("https://gemini.google.com/app/123")
        );
        let temp: Session = store.get("local", "session", "s-temp").unwrap();
        assert_eq!(temp.state, SessionState::Invalidated);
        assert!(temp.target_id.is_none());
        let sibling_sess: Session = store.get("local", "session", "s-sibling").unwrap();
        assert_eq!(sibling_sess.state, SessionState::Ready);
        assert_eq!(sibling_sess.target_id.as_deref(), Some("t5"));
    }

    #[test]
    fn verify_single_identity_binds_first_login_and_blocks_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let acct = Account {
            id: "work".into(),
            provider: default_provider(),
            state: "awaiting_human".into(),
            identity: None,
            label: None,
            browser: Some(AccountBrowser::managed("work", 9222)),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store.put("local", "account", &acct.id, &acct).unwrap();

        // First login binds identity and label.
        verify_single_identity(Some(&store), &acct, Some("Alice@Example.org")).unwrap();
        let bound: Account = store.get("local", "account", "work").unwrap();
        assert_eq!(bound.identity.as_deref(), Some("alice@example.org"));
        assert_eq!(bound.label.as_deref(), Some("alice@example.org"));

        // Matching email passes.
        verify_single_identity(Some(&store), &bound, Some("alice@example.org")).unwrap();

        // Different email fails immediately with AuthRequired.
        let err =
            verify_single_identity(Some(&store), &bound, Some("other@example.com")).unwrap_err();
        assert_eq!(err.code, ErrorCode::AuthRequired);
        assert!(err.message.contains("alice@example.org"));
        assert!(err.message.contains("other@example.com"));
    }

    #[test]
    fn delete_account_does_not_remove_external_profile_dir() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let secrets = SecretStore::for_home(dir.path());
        let external_dir = dir.path().join("external-chrome");
        std::fs::create_dir_all(&external_dir).unwrap();
        let acct = Account {
            id: "ext-acct".into(),
            provider: default_provider(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: Some(AccountBrowser::external(
                9299,
                external_dir.clone(),
                Some("Default".into()),
            )),
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
            credentials_configured: false,
        };
        store.put("local", "account", &acct.id, &acct).unwrap();
        delete_account(&store, &secrets, "ext-acct").unwrap();
        assert!(external_dir.exists());
        assert!(store
            .get::<Account>("local", "account", "ext-acct")
            .is_err());
    }

    #[test]
    fn managed_web_accounts_allocate_distinct_ports_and_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let secrets = SecretStore::for_home(dir.path());
        let providers = ProviderRegistry::with_builtins();

        let work = upsert_account(
            &store,
            &secrets,
            &providers,
            "gemini-web",
            Some("work"),
            Some("Work Gmail"),
            None,
            None,
            None,
            None,
            true,
        )
        .unwrap();
        let personal = upsert_account(
            &store,
            &secrets,
            &providers,
            "gemini-web",
            Some("personal"),
            Some("Personal Gmail"),
            None,
            None,
            None,
            None,
            false,
        )
        .unwrap();

        let b_work = work.browser.as_ref().expect("work managed browser");
        let b_personal = personal.browser.as_ref().expect("personal managed browser");
        assert!(b_work.is_managed());
        assert!(b_personal.is_managed());
        assert_ne!(b_work.port, b_personal.port);
        assert!(b_work.port >= browser::DEFAULT_CDP_PORT);
        assert!(b_personal.port >= browser::DEFAULT_CDP_PORT);
        assert_ne!(b_work.user_data_dir, b_personal.user_data_dir);
        assert!(b_work.user_data_dir.ends_with("profiles/work"));
        assert!(b_personal.user_data_dir.ends_with("profiles/personal"));

        // Re-ensuring preserves the existing allocated port.
        let ensured = ensure_account_browser(&store, "work").unwrap();
        assert_eq!(ensured.port, b_work.port);
        assert_eq!(ensured.user_data_dir, b_work.user_data_dir);
    }
}
