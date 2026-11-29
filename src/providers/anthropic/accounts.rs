//! Claude accounts the Anthropic passthrough can send requests with.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::auth::{AuthStorage, FileAuthStore};
use crate::paths;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(try_from = "u8")]
pub struct AccountPriority(u8);

const PRIORITY_RANGE_ERROR: &str = "priority must be an integer from 0 to 100";

impl TryFrom<u8> for AccountPriority {
    type Error = &'static str;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        if value <= 100 {
            Ok(Self(value))
        } else {
            Err(PRIORITY_RANGE_ERROR)
        }
    }
}

impl FromStr for AccountPriority {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        value
            .parse::<u8>()
            .map_err(|_| PRIORITY_RANGE_ERROR)?
            .try_into()
    }
}

impl fmt::Display for AccountPriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StoredAnthropicAccount {
    pub name: String,
    pub token: String,
    /// Unix time in milliseconds.
    pub added_at: u64,
    #[serde(default)]
    pub priority: AccountPriority,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct StoredAnthropicAccounts {
    pub accounts: Vec<StoredAnthropicAccount>,
}

pub struct AnthropicAccountStore<S: AuthStorage<StoredAnthropicAccounts>> {
    store: S,
    lock_path: Option<PathBuf>,
}

impl<S: AuthStorage<StoredAnthropicAccounts>> AnthropicAccountStore<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            lock_path: None,
        }
    }

    pub fn load(&self) -> anyhow::Result<StoredAnthropicAccounts> {
        Ok(self.store.load()?.unwrap_or_default())
    }

    /// Returns the number of registered accounts after adding this one.
    pub fn add(&self, name: &str, token: &str) -> anyhow::Result<usize> {
        self.add_with_priority(name, token, AccountPriority::default())
    }

    pub fn add_with_priority(
        &self,
        name: &str,
        token: &str,
        priority: AccountPriority,
    ) -> anyhow::Result<usize> {
        let name = name.trim();
        let token = token.trim();
        if name.is_empty() {
            anyhow::bail!("Claude account name is required");
        }
        if token.is_empty() {
            anyhow::bail!("Claude account token is required");
        }
        self.update(|accounts| {
            if accounts.iter().any(|account| account.name == name) {
                anyhow::bail!("Claude account {name} is already registered");
            }
            accounts.push(StoredAnthropicAccount {
                name: name.to_owned(),
                token: token.to_owned(),
                added_at: now_ms(),
                priority,
            });
            Ok(accounts.len())
        })
    }

    pub fn set_priority(&self, name: &str, priority: AccountPriority) -> anyhow::Result<()> {
        self.update(|accounts| {
            let account = accounts
                .iter_mut()
                .find(|account| account.name == name)
                .with_context(|| format!("Claude account {name} is not registered"))?;
            account.priority = priority;
            Ok(())
        })
    }

    pub fn remove(&self, name: &str) -> anyhow::Result<()> {
        self.update(|accounts| {
            let index = accounts
                .iter()
                .position(|account| account.name == name)
                .with_context(|| format!("Claude account {name} is not registered"))?;
            accounts.remove(index);
            Ok(())
        })
    }

    fn update<T>(
        &self,
        edit: impl FnOnce(&mut Vec<StoredAnthropicAccount>) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        // The registry itself is replaced atomically. Lock a stable sibling across
        // the read and write so concurrent CLI commands keep each other's changes.
        let _guard = self.lock_path.as_deref().map(lock_registry).transpose()?;
        let mut stored = self.load()?;
        let result = edit(&mut stored.accounts)?;
        self.store.save(stored)?;
        Ok(result)
    }

    pub fn path(&self) -> String {
        self.store.path()
    }
}

pub(super) fn registry_path() -> PathBuf {
    paths::config_dir().join("anthropic").join("accounts.json")
}

pub fn file_store() -> AnthropicAccountStore<impl AuthStorage<StoredAnthropicAccounts>> {
    let path = registry_path();
    let file = path.to_string_lossy().into_owned();
    AnthropicAccountStore {
        store: AccountFileStorage(FileAuthStore::new(file.clone(), file)),
        lock_path: Some(path.with_extension("lock")),
    }
}

fn lock_registry(path: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(path.parent().context("Missing Claude registry directory")?)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(path)?;
    lock.lock()?;
    Ok(lock)
}

/// Unlike the shared single-credential store, a malformed registry must not become an
/// empty registry: the next `add` would otherwise overwrite every registered account.
struct AccountFileStorage(FileAuthStore<StoredAnthropicAccounts>);

impl AuthStorage<StoredAnthropicAccounts> for AccountFileStorage {
    fn load(&self) -> anyhow::Result<Option<StoredAnthropicAccounts>> {
        let path = self.0.path();
        let raw = match std::fs::read(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err).with_context(|| format!("Cannot read {path}")),
        };
        serde_json::from_slice(&raw)
            .map(Some)
            .with_context(|| format!("Invalid Claude accounts file: {path}"))
    }

    fn save(&self, value: StoredAnthropicAccounts) -> anyhow::Result<()> {
        self.0.save(value)
    }

    fn clear(&self) -> anyhow::Result<()> {
        self.0.clear()
    }

    fn path(&self) -> String {
        self.0.path()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{InMemoryAuthStore, fixture_store};

    fn memory_store() -> AnthropicAccountStore<InMemoryAuthStore<StoredAnthropicAccounts>> {
        AnthropicAccountStore::new(fixture_store())
    }

    #[test]
    fn add_then_load_returns_trimmed_account() {
        let store = memory_store();

        assert_eq!(store.add(" work ", " sk-ant-oat-work\n").unwrap(), 1);

        let loaded = store.load().unwrap();
        assert_eq!(loaded.accounts.len(), 1);
        assert_eq!(loaded.accounts[0].name, "work");
        assert_eq!(loaded.accounts[0].token, "sk-ant-oat-work");
    }

    #[test]
    fn add_rejects_duplicate_name() {
        let store = memory_store();
        store.add("work", "sk-ant-oat-work").unwrap();

        assert!(store.add("work", "sk-ant-oat-other").is_err());
        assert_eq!(store.load().unwrap().accounts.len(), 1);
    }

    #[test]
    fn add_rejects_empty_token() {
        let store = memory_store();

        assert!(store.add("work", " \n").is_err());
        assert!(store.load().unwrap().accounts.is_empty());
    }

    #[test]
    fn remove_deletes_registered_account() {
        let store = memory_store();
        store.add("work", "sk-ant-oat-work").unwrap();

        store.remove("work").unwrap();

        assert!(store.load().unwrap().accounts.is_empty());
    }

    #[test]
    fn remove_rejects_unknown_name() {
        let store = memory_store();

        assert!(store.remove("missing").is_err());
    }
}
