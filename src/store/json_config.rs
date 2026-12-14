//! Human-readable JSON configuration files stored alongside `state.sqlite3`.
//!
//! Configuration objects (accounts, providers, UI settings, model selection,
//! and active account) live in plain pretty-printed JSON files so users can
//! inspect, edit, and back them up directly without touching SQLite:
//!
//! - `<root>/accounts.json`  — Web/API account definitions (`("local", "account")`)
//! - `<root>/providers.json` — Registered provider manifests (`("local", "provider_manifest")`)
//! - `<root>/settings.json`  — UI settings, per-account model selection, and active account
//!
//! All writes acquire a cross-process file lock and replace the target file
//! atomically (`tmp` -> `sync_all` -> `rename`) with `0o600` permissions on Unix.

use crate::domain::{ErrorCode, Result, ServiceError};
use fs2::FileExt;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const LOCK_FILE: &str = ".config.lock";
const ACCOUNTS_FILE: &str = "accounts.json";
const PROVIDERS_FILE: &str = "providers.json";
const SETTINGS_FILE: &str = "settings.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfigTarget {
    /// `<root>/accounts.json`: `{ "<account_id>": Account }`
    Account,
    /// `<root>/providers.json`: `{ "<provider_id>": ProviderManifest }`
    Provider,
    /// `<root>/settings.json`: `{ "settings": { "<key>": Value } }`
    UiSetting,
    /// `<root>/settings.json`: `{ "model_selection": { "<account>": ModelPreference } }`
    ModelSelection,
    /// `<root>/settings.json`: `{ "active_account": Option<String> }`
    ActiveAccount,
    /// `<root>/settings.json`: `{ "subagent_routes": SubagentRoutesConfig }`
    SubagentRoutes,
}

pub(crate) fn route(scope: &str, kind: &str, key: &str) -> Option<ConfigTarget> {
    match (scope, kind, key) {
        ("local", "account", _) => Some(ConfigTarget::Account),
        ("local", "provider_manifest", _) => Some(ConfigTarget::Provider),
        ("ui", "settings", _) => Some(ConfigTarget::UiSetting),
        ("ui", "model_selection", _) => Some(ConfigTarget::ModelSelection),
        ("local", "runtime", "active_account") => Some(ConfigTarget::ActiveAccount),
        ("local", "runtime", "subagent_routes") => Some(ConfigTarget::SubagentRoutes),
        _ => None,
    }
}

pub(crate) fn route_list(scope: &str, kind: &str) -> Option<ConfigTarget> {
    match (scope, kind) {
        ("local", "account") => Some(ConfigTarget::Account),
        ("local", "provider_manifest") => Some(ConfigTarget::Provider),
        ("ui", "settings") => Some(ConfigTarget::UiSetting),
        ("ui", "model_selection") => Some(ConfigTarget::ModelSelection),
        _ => None,
    }
}

fn lock_file(root: &Path, exclusive: bool) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(root.join(LOCK_FILE))
        .map_err(ServiceError::storage)?;
    if exclusive {
        file.lock_exclusive().map_err(ServiceError::storage)?;
    } else {
        file.lock_shared().map_err(ServiceError::storage)?;
    }
    Ok(file)
}

fn target_file(root: &Path, target: ConfigTarget) -> PathBuf {
    match target {
        ConfigTarget::Account => root.join(ACCOUNTS_FILE),
        ConfigTarget::Provider => root.join(PROVIDERS_FILE),
        ConfigTarget::UiSetting
        | ConfigTarget::ModelSelection
        | ConfigTarget::ActiveAccount
        | ConfigTarget::SubagentRoutes => root.join(SETTINGS_FILE),
    }
}

fn section_name(target: ConfigTarget) -> Option<&'static str> {
    match target {
        ConfigTarget::UiSetting => Some("settings"),
        ConfigTarget::ModelSelection => Some("model_selection"),
        _ => None,
    }
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>> {
    match fs::read_to_string(path) {
        Ok(text) => {
            if text.trim().is_empty() {
                return Ok(Map::new());
            }
            let value: Value = serde_json::from_str(&text)
                .map_err(|err| ServiceError::storage(format!("{}: {err}", path.display())))?;
            match value {
                Value::Object(map) => Ok(map),
                _ => Err(ServiceError::storage(format!(
                    "{} must contain a JSON object",
                    path.display()
                ))),
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(err) => Err(ServiceError::storage(err)),
    }
}

/// Sort top-level keys (and nested section keys in `settings.json`) so human
/// diffs remain deterministic even when `serde_json`'s `preserve_order` feature
/// is enabled across the workspace. Struct field order inside individual
/// `Account` / `ProviderManifest` entries is preserved for readability.
fn sort_object_keys(map: &Map<String, Value>) -> Map<String, Value> {
    let sorted: BTreeMap<&String, &Value> = map.iter().collect();
    sorted
        .into_iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn normalize_document_order(target: ConfigTarget, doc: &Map<String, Value>) -> Map<String, Value> {
    let mut sorted = sort_object_keys(doc);
    if matches!(
        target,
        ConfigTarget::UiSetting
            | ConfigTarget::ModelSelection
            | ConfigTarget::ActiveAccount
            | ConfigTarget::SubagentRoutes
    ) {
        for section in ["settings", "model_selection"] {
            if let Some(Value::Object(inner)) = sorted.get_mut(section) {
                *inner = sort_object_keys(inner);
            }
        }
    }
    sorted
}

fn write_json_object_atomic(
    path: &Path,
    target: ConfigTarget,
    map: &Map<String, Value>,
) -> Result<()> {
    let normalized = normalize_document_order(target, map);
    let mut rendered = serde_json::to_string_pretty(&normalized).map_err(ServiceError::storage)?;
    rendered.push('\n');

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.json");
    let tmp_path = parent.join(format!(
        ".{file_name}.tmp-{}",
        uuid::Uuid::new_v4().simple()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(rendered.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(ServiceError::storage(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ServiceError::storage(err));
    }
    Ok(())
}

/// Normalize an Account JSON value before writing to `accounts.json`.
///
/// For managed Web accounts whose `browser.user_data_dir` matches the standard
/// `<VOLVOXCODE_HOME>/profiles/<account_id>` path, omit `user_data_dir` on disk
/// so moving `VOLVOXCODE_HOME` or copying `accounts.json` to another machine
/// never leaves stale hardcoded absolute paths behind.
fn prepare_account_for_disk(account_id: &str, mut value: Value) -> Value {
    if let Some(browser) = value.get_mut("browser").and_then(Value::as_object_mut) {
        let managed = browser
            .get("managed")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if managed {
            if let Some(dir_str) = browser.get("user_data_dir").and_then(Value::as_str) {
                let default_dir = crate::browser_host::account_profile_dir(account_id);
                let normalized =
                    crate::domain::strip_windows_verbatim_prefix(PathBuf::from(dir_str));
                if dir_str.is_empty() || normalized == default_dir {
                    browser.remove("user_data_dir");
                }
            }
        }
    }
    value
}

/// Hydrate an Account JSON value after reading from `accounts.json`.
///
/// Treats the map key `account_id` as the single source of truth: fills in a
/// missing/empty `"id"` field (for hand-edited entries) and dynamically resolves
/// `<VOLVOXCODE_HOME>/profiles/<account_id>` for managed Web accounts whose
/// `browser.user_data_dir` was omitted.
fn hydrate_account_from_disk(account_id: &str, mut value: Value) -> Value {
    if let Some(obj) = value.as_object_mut() {
        let missing_id = obj
            .get("id")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());
        if missing_id {
            obj.insert("id".into(), Value::String(account_id.to_owned()));
        }
        if let Some(browser) = obj.get_mut("browser").and_then(Value::as_object_mut) {
            let managed = browser
                .get("managed")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let missing_dir = browser
                .get("user_data_dir")
                .and_then(Value::as_str)
                .is_none_or(|s| s.is_empty());
            if managed && missing_dir {
                let default_dir = crate::browser_host::account_profile_dir(account_id);
                browser.insert(
                    "user_data_dir".into(),
                    Value::String(default_dir.to_string_lossy().into_owned()),
                );
            }
        }
    }
    value
}

fn read_entry(doc: &Map<String, Value>, target: ConfigTarget, key: &str) -> Option<Value> {
    match target {
        ConfigTarget::Account => doc
            .get(key)
            .cloned()
            .map(|v| hydrate_account_from_disk(key, v)),
        ConfigTarget::Provider => doc.get(key).cloned(),
        ConfigTarget::ActiveAccount => doc.get("active_account").cloned(),
        ConfigTarget::SubagentRoutes => doc.get("subagent_routes").cloned(),
        ConfigTarget::UiSetting | ConfigTarget::ModelSelection => {
            let section = section_name(target).unwrap();
            doc.get(section)
                .and_then(Value::as_object)
                .and_then(|map| map.get(key))
                .cloned()
        }
    }
}

fn write_entry(doc: &mut Map<String, Value>, target: ConfigTarget, key: &str, encoded: Value) {
    match target {
        ConfigTarget::Account => {
            doc.insert(key.to_owned(), prepare_account_for_disk(key, encoded));
        }
        ConfigTarget::Provider => {
            doc.insert(key.to_owned(), encoded);
        }
        ConfigTarget::ActiveAccount => {
            if encoded.is_null() {
                doc.remove("active_account");
            } else {
                doc.insert("active_account".into(), encoded);
            }
        }
        ConfigTarget::SubagentRoutes => {
            if encoded.is_null() {
                doc.remove("subagent_routes");
            } else {
                doc.insert("subagent_routes".into(), encoded);
            }
        }
        ConfigTarget::UiSetting | ConfigTarget::ModelSelection => {
            let section = section_name(target).unwrap();
            let entry = doc
                .entry(section.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if !entry.is_object() {
                *entry = Value::Object(Map::new());
            }
            if let Some(map) = entry.as_object_mut() {
                map.insert(key.to_owned(), encoded);
            }
        }
    }
}

pub(crate) fn put<T: Serialize>(
    root: &Path,
    target: ConfigTarget,
    key: &str,
    value: &T,
) -> Result<()> {
    let _lock = lock_file(root, true)?;
    let path = target_file(root, target);
    let mut doc = read_json_object(&path)?;
    let encoded = serde_json::to_value(value).map_err(ServiceError::storage)?;
    write_entry(&mut doc, target, key, encoded);
    write_json_object_atomic(&path, target, &doc)
}

pub(crate) fn get<T: DeserializeOwned>(
    root: &Path,
    target: ConfigTarget,
    kind: &str,
    key: &str,
) -> Result<T> {
    let _lock = lock_file(root, false)?;
    let path = target_file(root, target);
    let doc = read_json_object(&path)?;
    let value = read_entry(&doc, target, key).ok_or_else(|| {
        ServiceError::new(ErrorCode::NotFound, "store", format!("{kind} not found"))
    })?;
    serde_json::from_value(value).map_err(ServiceError::storage)
}

pub(crate) fn list<T: DeserializeOwned>(root: &Path, target: ConfigTarget) -> Result<Vec<T>> {
    let _lock = lock_file(root, false)?;
    let path = target_file(root, target);
    let doc = read_json_object(&path)?;

    let entries: BTreeMap<String, Value> = match target {
        ConfigTarget::Account => doc
            .into_iter()
            .map(|(k, v)| {
                let hydrated = hydrate_account_from_disk(&k, v);
                (k, hydrated)
            })
            .collect(),
        ConfigTarget::Provider => doc.into_iter().collect(),
        ConfigTarget::UiSetting | ConfigTarget::ModelSelection => {
            let section = section_name(target).unwrap();
            doc.get(section)
                .and_then(Value::as_object)
                .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
                .unwrap_or_default()
        }
        ConfigTarget::ActiveAccount | ConfigTarget::SubagentRoutes => BTreeMap::new(),
    };

    entries
        .into_values()
        .map(|v| serde_json::from_value(v).map_err(ServiceError::storage))
        .collect()
}

pub(crate) fn delete(root: &Path, target: ConfigTarget, key: &str) -> Result<bool> {
    let _lock = lock_file(root, true)?;
    let path = target_file(root, target);
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = read_json_object(&path)?;

    let removed = match target {
        ConfigTarget::Account | ConfigTarget::Provider => doc.remove(key).is_some(),
        ConfigTarget::ActiveAccount => doc.remove("active_account").is_some(),
        ConfigTarget::SubagentRoutes => doc.remove("subagent_routes").is_some(),
        ConfigTarget::UiSetting | ConfigTarget::ModelSelection => {
            let section = section_name(target).unwrap();
            doc.get_mut(section)
                .and_then(Value::as_object_mut)
                .and_then(|map| map.remove(key))
                .is_some()
        }
    };

    if removed {
        write_json_object_atomic(&path, target, &doc)?;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{Account, AccountBrowser};
    use crate::store::Store;

    fn sample_managed_account(id: &str, port: u16) -> Account {
        Account {
            id: id.into(),
            provider: "gemini-web".into(),
            state: "ready".into(),
            identity: Some(format!("{id}@example.com")),
            label: Some(id.into()),
            browser: Some(AccountBrowser::managed(id, port)),
            credentials_configured: false,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
        }
    }

    #[test]
    fn config_objects_live_in_json_files_and_not_in_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        let acct = sample_managed_account("work", 9222);
        store.put("local", "account", &acct.id, &acct).unwrap();
        store.set_active_account_id("work").unwrap();
        store.put("ui", "settings", "theme", &"nord").unwrap();

        let accounts_raw = fs::read_to_string(dir.path().join(ACCOUNTS_FILE)).unwrap();
        let settings_raw = fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(accounts_raw.contains("\"work\""));
        assert!(settings_raw.contains("\"nord\""));
        assert!(settings_raw.contains("\"active_account\": \"work\""));

        // Managed default profile path is NOT hardcoded in accounts.json,
        // yet resolves dynamically to `<VOLVOXCODE_HOME>/profiles/work` on read.
        assert!(
            !accounts_raw.contains("user_data_dir"),
            "managed account should omit default user_data_dir on disk:\n{accounts_raw}"
        );
        let loaded: Account = store.get("local", "account", "work").unwrap();
        assert_eq!(
            loaded.browser.unwrap().user_data_dir,
            crate::browser_host::account_profile_dir("work")
        );

        // External (unmanaged) accounts keep their custom user_data_dir on disk.
        let ext = Account {
            id: "ext".into(),
            provider: "gemini-web".into(),
            state: "ready".into(),
            identity: None,
            label: None,
            browser: Some(AccountBrowser::external(
                9333,
                PathBuf::from("/custom/chrome/profile"),
                Some("Profile 2".into()),
            )),
            credentials_configured: false,
            api_key_env: None,
            user_field: None,
            header_names: Vec::new(),
        };
        store.put("local", "account", &ext.id, &ext).unwrap();
        let accounts_raw2 = fs::read_to_string(dir.path().join(ACCOUNTS_FILE)).unwrap();
        assert!(accounts_raw2.contains("/custom/chrome/profile"));
        let loaded_ext: Account = store.get("local", "account", "ext").unwrap();
        assert_eq!(
            loaded_ext.browser.unwrap().user_data_dir,
            PathBuf::from("/custom/chrome/profile")
        );

        // External edits to settings.json are picked up immediately on next read.
        let edited = settings_raw.replace("\"nord\"", "\"dracula\"");
        fs::write(dir.path().join(SETTINGS_FILE), edited).unwrap();
        let theme: String = store.get("ui", "settings", "theme").unwrap();
        assert_eq!(theme, "dracula");

        // None of these config objects were inserted into SQLite `objects`.
        let conn = rusqlite::Connection::open(dir.path().join("state.sqlite3")).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM objects WHERE kind IN ('account', 'provider_manifest', 'settings', 'model_selection')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn list_sorting_nested_settings_order_delete_and_update_immediate_work() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        // Insert accounts out of order; list() returns sorted by key.
        store
            .put(
                "local",
                "account",
                "zeta",
                &sample_managed_account("zeta", 9223),
            )
            .unwrap();
        store
            .put(
                "local",
                "account",
                "alpha",
                &sample_managed_account("alpha", 9222),
            )
            .unwrap();
        let accounts: Vec<Account> = store.list("local", "account").unwrap();
        let ids: Vec<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, vec!["alpha", "zeta"]);

        // Provider manifests persist in providers.json and support delete.
        let prov = serde_json::json!({"id": "custom", "kind": "api"});
        store
            .put("local", "provider_manifest", "custom", &prov)
            .unwrap();
        assert_eq!(
            store
                .get::<Value>("local", "provider_manifest", "custom")
                .unwrap(),
            prov
        );
        assert!(store
            .delete("local", "provider_manifest", "custom")
            .unwrap());
        assert!(!store
            .delete("local", "provider_manifest", "custom")
            .unwrap());

        // Settings & model_selection nested keys are sorted deterministically on disk.
        store.put("ui", "settings", "zebra", &true).unwrap();
        store.put("ui", "settings", "alpha", &false).unwrap();
        store
            .put(
                "ui",
                "model_selection",
                "zeta",
                &serde_json::json!({"model": "m2"}),
            )
            .unwrap();
        store
            .put(
                "ui",
                "model_selection",
                "alpha",
                &serde_json::json!({"model": "m1"}),
            )
            .unwrap();
        let settings_raw = fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(
            settings_raw.find("\"alpha\": false").unwrap()
                < settings_raw.find("\"zebra\": true").unwrap()
        );
        assert!(settings_raw.find("\"m1\"").unwrap() < settings_raw.find("\"m2\"").unwrap());

        // ActiveAccount(None) removes the active_account key.
        store.set_active_account_id("alpha").unwrap();
        assert_eq!(store.active_account_id().unwrap().as_deref(), Some("alpha"));
        store
            .put::<Option<String>>("local", "runtime", "active_account", &None)
            .unwrap();
        assert_eq!(store.active_account_id().unwrap(), None);
        let settings_after = fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        assert!(!settings_after.contains("active_account"));

        // Nested delete & overwrite work cleanly.
        assert!(store.delete("ui", "settings", "zebra").unwrap());
        assert!(!store.delete("ui", "settings", "zebra").unwrap());
        store.put("ui", "settings", "counter", &7u32).unwrap();
        assert_eq!(store.get::<u32>("ui", "settings", "counter").unwrap(), 7);
        store.put("ui", "settings", "counter", &10u32).unwrap();
        assert_eq!(store.get::<u32>("ui", "settings", "counter").unwrap(), 10);
    }

    #[test]
    fn hand_edited_accounts_and_malformed_json_errors_are_clear() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        // Hand-edited account omitting both "id" and managed "user_data_dir".
        fs::write(
            dir.path().join(ACCOUNTS_FILE),
            r#"{
  "manual": {
    "provider": "gemini-web",
    "state": "ready",
    "browser": { "port": 9225, "managed": true }
  }
}"#,
        )
        .unwrap();
        let manual: Account = store.get("local", "account", "manual").unwrap();
        assert_eq!(manual.id, "manual");
        assert_eq!(
            manual.browser.unwrap().user_data_dir,
            crate::browser_host::account_profile_dir("manual")
        );

        // Empty file is treated as an empty map (NotFound on get).
        fs::write(dir.path().join(SETTINGS_FILE), "   \n").unwrap();
        let err = store.get::<String>("ui", "settings", "theme").unwrap_err();
        assert_eq!(err.code, ErrorCode::NotFound);

        // Malformed JSON and non-object JSON include the file path in the error.
        fs::write(dir.path().join(SETTINGS_FILE), "{ bad json").unwrap();
        let parse_err = store.get::<String>("ui", "settings", "theme").unwrap_err();
        assert!(
            parse_err.message.contains(SETTINGS_FILE),
            "parse error should name the file: {}",
            parse_err.message
        );

        fs::write(dir.path().join(SETTINGS_FILE), "[]").unwrap();
        let non_obj_err = store.get::<String>("ui", "settings", "theme").unwrap_err();
        assert!(
            non_obj_err.message.contains(SETTINGS_FILE),
            "non-object error should name the file: {}",
            non_obj_err.message
        );
    }

    #[test]
    fn subagent_routes_persist_load_default_and_delete_in_settings_json() {
        use crate::store::{SubagentRouteEntry, SubagentRoutesConfig};
        use crate::tools::SubagentMode;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();

        // Default when unset: all inherit, fallback_to_parent = true.
        let initial = store.get_subagent_routes().unwrap();
        assert_eq!(initial, SubagentRoutesConfig::default());
        assert!(initial.fallback_to_parent);
        assert!(initial.for_mode(SubagentMode::Explore).is_none());

        // Save per-mode routes and verify settings.json structure + reload.
        let mut cfg = SubagentRoutesConfig {
            fallback_to_parent: false,
            routes: BTreeMap::new(),
        };
        cfg.set_mode(
            SubagentMode::Explore,
            Some(SubagentRouteEntry {
                account_id: "gemini-work".into(),
                model: Some("gemini-2.5-flash".into()),
                thinking: Some("low".into()),
            }),
        );
        cfg.set_mode(
            SubagentMode::Review,
            Some(SubagentRouteEntry {
                account_id: "claude-api".into(),
                model: Some("claude-opus-4-6".into()),
                thinking: Some("high".into()),
            }),
        );
        cfg.set_mode(
            SubagentMode::Edit,
            Some(SubagentRouteEntry {
                account_id: "claude-api".into(),
                model: Some("claude-sonnet-4-6".into()),
                thinking: Some("medium".into()),
            }),
        );
        let saved = store.set_subagent_routes(&cfg).unwrap();
        assert_eq!(saved, cfg);
        assert_eq!(store.get_subagent_routes().unwrap(), cfg);

        let raw = fs::read_to_string(dir.path().join(SETTINGS_FILE)).unwrap();
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed["subagent_routes"]["routes"]["explore"]["account_id"],
            "gemini-work"
        );
        assert_eq!(
            parsed["subagent_routes"]["routes"]["review"]["model"],
            "claude-opus-4-6"
        );
        assert!(parsed["subagent_routes"]["routes"]["verify"].is_null());
        assert_eq!(parsed["subagent_routes"]["fallback_to_parent"], false);

        // Hand-edited settings.json omitting fallback_to_parent defaults to true.
        fs::write(
            dir.path().join(SETTINGS_FILE),
            r#"{"subagent_routes":{"routes":{"explore":{"account_id":"fast-acct"}}}}"#,
        )
        .unwrap();
        let reloaded = store.get_subagent_routes().unwrap();
        assert!(reloaded.fallback_to_parent);
        assert_eq!(
            reloaded
                .for_mode(SubagentMode::Explore)
                .map(|e| e.account_id.as_str()),
            Some("fast-acct")
        );

        // Delete removes the subagent_routes key cleanly and restores default.
        assert!(store.delete_subagent_routes().unwrap());
        assert!(!store.delete_subagent_routes().unwrap());
        assert_eq!(
            store.get_subagent_routes().unwrap(),
            SubagentRoutesConfig::default()
        );
    }
}
