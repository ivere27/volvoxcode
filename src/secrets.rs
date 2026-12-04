//! Isolated `0600` credential store (`<VOLVOXCODE_HOME>/credentials.json`).
//!
//! Plaintext `api_key` and secret `headers` are stored exclusively here and are
//! never written to SQLite, RPC responses, or logs.

use crate::domain::{AccountCredentialsInput, Result, ServiceError};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AccountSecret {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl fmt::Debug for AccountSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountSecret")
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field(
                "headers",
                &self
                    .headers
                    .keys()
                    .map(|k| (k.as_str(), "[REDACTED]"))
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl AccountSecret {
    pub fn is_empty(&self) -> bool {
        self.api_key.as_deref().is_none_or(|k| k.trim().is_empty()) && self.headers.is_empty()
    }

    pub fn header_names(&self) -> Vec<String> {
        self.headers.keys().cloned().collect()
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SecretFile {
    accounts: BTreeMap<String, AccountSecret>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    secrets: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct SecretStore {
    path: PathBuf,
    lock_path: PathBuf,
}

impl SecretStore {
    pub fn for_home(home: &Path) -> Self {
        Self {
            path: home.join("credentials.json"),
            lock_path: home.join("credentials.lock"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> Result<fs::File> {
        if let Some(parent) = self.lock_path.parent() {
            fs::create_dir_all(parent).map_err(ServiceError::storage)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.lock_path)
            .map_err(ServiceError::storage)?;
        file.lock_exclusive().map_err(ServiceError::storage)?;
        Ok(file)
    }

    fn read_unlocked(&self) -> Result<SecretFile> {
        if !self.path.exists() {
            return Ok(SecretFile::default());
        }
        let raw = fs::read_to_string(&self.path).map_err(ServiceError::storage)?;
        if raw.trim().is_empty() {
            return Ok(SecretFile::default());
        }
        serde_json::from_str(&raw).map_err(ServiceError::storage)
    }

    fn write_unlocked(&self, file: &SecretFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(ServiceError::storage)?;
        }
        let mut bytes = serde_json::to_vec_pretty(file).map_err(ServiceError::storage)?;
        bytes.push(b'\n');
        crate::rpc::private_write(&self.path, &bytes)
    }

    pub fn get_account(&self, account_id: &str) -> Result<Option<AccountSecret>> {
        let _guard = self.lock()?;
        let file = self.read_unlocked()?;
        Ok(file.accounts.get(account_id).cloned())
    }

    pub fn upsert_account(
        &self,
        account_id: &str,
        input: &AccountCredentialsInput,
    ) -> Result<AccountSecret> {
        let _guard = self.lock()?;
        let mut file = self.read_unlocked()?;
        let mut secret = file.accounts.get(account_id).cloned().unwrap_or_default();

        if input.clear_api_key {
            secret.api_key = None;
        } else if let Some(api_key) = &input.api_key {
            let trimmed = api_key.trim();
            if trimmed.is_empty() {
                secret.api_key = None;
            } else {
                secret.api_key = Some(trimmed.to_owned());
            }
        }

        if input.clear_headers {
            secret.headers.clear();
        }
        for (name, value) in &input.headers {
            let key = name.trim();
            if key.is_empty() || key.contains(':') {
                return Err(ServiceError::invalid(
                    "credential header name must not be empty or contain ':'",
                ));
            }
            if key.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
                || value.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
            {
                return Err(ServiceError::invalid(
                    "credential header contains invalid control characters",
                ));
            }
            secret.headers.insert(key.to_owned(), value.clone());
        }

        if secret.is_empty() {
            file.accounts.remove(account_id);
        } else {
            file.accounts.insert(account_id.to_owned(), secret.clone());
        }
        self.write_unlocked(&file)?;
        Ok(secret)
    }

    pub fn delete_account(&self, account_id: &str) -> Result<()> {
        let _guard = self.lock()?;
        let mut file = self.read_unlocked()?;
        if file.accounts.remove(account_id).is_some() {
            self.write_unlocked(&file)?;
        }
        Ok(())
    }

    pub fn get_secret(&self, key: &str) -> Result<Option<String>> {
        let key = key.trim();
        if key.is_empty() {
            return Ok(None);
        }
        let _guard = self.lock()?;
        let file = self.read_unlocked()?;
        Ok(file.secrets.get(key).cloned())
    }

    pub fn set_secret(&self, key: &str, value: &str) -> Result<()> {
        let key = key.trim();
        if key.is_empty() || key.chars().any(|c| c.is_control()) {
            return Err(ServiceError::invalid("secret key must be non-empty"));
        }
        let _guard = self.lock()?;
        let mut file = self.read_unlocked()?;
        file.secrets.insert(key.to_owned(), value.to_owned());
        self.write_unlocked(&file)?;
        Ok(())
    }

    pub fn delete_secret(&self, key: &str) -> Result<()> {
        let _guard = self.lock()?;
        let mut file = self.read_unlocked()?;
        if file.secrets.remove(key.trim()).is_some() {
            self.write_unlocked(&file)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_store_isolates_and_redacts_secrets_with_0600_perms() {
        let dir = tempfile::tempdir().unwrap();
        let store = SecretStore::for_home(dir.path());
        let mut headers = BTreeMap::new();
        headers.insert("X-Custom-Token".into(), "super-secret-header".into());
        let saved = store
            .upsert_account(
                "deepseek",
                &AccountCredentialsInput {
                    api_key: Some("sk-secret-123".into()),
                    headers,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(saved.api_key.as_deref(), Some("sk-secret-123"));
        let debug = format!("{saved:?}");
        assert!(!debug.contains("sk-secret-123"));
        assert!(!debug.contains("super-secret-header"));
        assert!(debug.contains("[REDACTED]"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        store
            .upsert_account(
                "deepseek",
                &AccountCredentialsInput {
                    clear_api_key: true,
                    ..Default::default()
                },
            )
            .unwrap();
        let after_clear = store.get_account("deepseek").unwrap().unwrap();
        assert!(after_clear.api_key.is_none());
        assert_eq!(
            after_clear
                .headers
                .get("X-Custom-Token")
                .map(String::as_str),
            Some("super-secret-header")
        );

        store.delete_account("deepseek").unwrap();
        assert!(store.get_account("deepseek").unwrap().is_none());
    }
}
