//! Named, file-backed Codex logins. The registry holds references, never OAuth tokens.
mod listing;
mod usage;

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::auth::token_store::{CodexCliAuthStore, StoredAuth, codex_auth_file};
use crate::auth::{AuthStorage, write_atomically};
use crate::paths;
use crate::providers::account_common::{AccountPriority, lock_registry};

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// Sign in with Codex in a separate home, or link an existing login
    Add {
        name: String,
        /// Use the current Codex CLI auth.json in place
        #[arg(long, conflicts_with_all = ["home", "device_auth"])]
        current: bool,
        /// Link an existing CODEX_HOME directory in place
        #[arg(long, conflicts_with = "device_auth")]
        home: Option<PathBuf>,
        /// Request a device code for a new login
        #[arg(long)]
        device_auth: bool,
        /// Startup priority from 0 to 100. Higher values are preferred.
        #[arg(long, default_value_t)]
        priority: AccountPriority,
    },
    /// Set startup priority for a registered account (0 to 100)
    SetPriority {
        name: String,
        priority: AccountPriority,
    },
    /// Show accounts, weekly usage and reset times
    List {
        /// Sort by name, status, priority, available_at, 7d or added_at
        #[arg(value_name = "COLUMN:asc|desc")]
        sort: Option<listing::Sort>,
    },
    /// Read weekly Codex usage for each login and show the updated list
    Update,
    /// Unregister a login. Linked Codex homes are preserved.
    Remove { name: String },
}

#[derive(Serialize, Deserialize, Default)]
struct Registry {
    accounts: Vec<Account>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Account {
    name: String,
    id: String,
    /// Only user-managed homes are stored as paths. Managed homes use a random ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linked_home: Option<PathBuf>,
    identity: String,
    added_at: u64,
    #[serde(default)]
    priority: AccountPriority,
}

fn root() -> PathBuf {
    paths::config_dir().join("codex")
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn registry() -> Result<Registry> {
    let path = root().join("accounts.json");
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Registry::default()),
        Err(err) => return Err(err.into()),
    };
    let stored: Registry = serde_json::from_slice(&bytes).context("Invalid Codex accounts file")?;
    let mut names = std::collections::HashSet::new();
    let mut ids = std::collections::HashSet::new();
    for account in &stored.accounts {
        validate_name(&account.name)?;
        ensure!(
            Uuid::try_parse(&account.id).is_ok()
                && ids.insert(&account.id)
                && names.insert(&account.name),
            "Invalid or duplicate Codex account registration"
        );
    }
    Ok(stored)
}

fn edit<T>(mutate: impl FnOnce(&mut Vec<Account>) -> Result<T>) -> Result<T> {
    let _guard = lock_registry(&root().join("accounts.lock"))?;
    let mut stored = registry()?;
    let result = mutate(&mut stored.accounts)?;
    write_atomically(&root().join("accounts.json").to_string_lossy(), &stored)?;
    Ok(result)
}

fn validate_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "Choose a nonempty Codex account name without control characters"
    );
    Ok(())
}

pub(super) fn fingerprint(auth: &StoredAuth) -> Result<String> {
    let id = auth
        .account_id
        .as_deref()
        .filter(|id| !id.is_empty())
        .context("A ChatGPT account ID is required")?;
    // Workspace IDs can be shared by multiple members. Include the stable user
    // subject when supplied, never the access token that changes at refresh.
    let claims = super::auth::jwt::decode_jwt_payload(&auth.access)
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let subject = claims
        .as_ref()
        .and_then(|v| v["sub"].as_str())
        .unwrap_or_default();
    Ok(format!("{:x}", Sha256::digest(format!("{id}\0{subject}"))))
}

fn login_identity(home: &Path) -> Result<String> {
    let auth = CodexCliAuthStore::new(home.join("auth.json"))
        .load()?
        .context("No file-backed Codex login. Run codex login with file storage.")?;
    fingerprint(&auth)
}

impl Account {
    fn home(&self) -> PathBuf {
        self.linked_home
            .clone()
            .unwrap_or_else(|| root().join("accounts").join(&self.id))
    }

    fn state_file(&self, ext: &str) -> PathBuf {
        paths::state_dir()
            .join("codex")
            .join("accounts")
            .join(format!("{}.{ext}", self.id))
    }

    fn check_login(&self) -> Result<()> {
        ensure!(
            login_identity(&self.home())? == self.identity,
            "The linked Codex login changed. Register it under the correct name."
        );
        Ok(())
    }

    fn active(&self) -> bool {
        File::open(self.state_file("active"))
            .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
    }
}

fn create_home(home: &Path) -> Result<()> {
    fs::create_dir_all(home.parent().context("Missing Codex accounts directory")?)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(home)?;
    Ok(())
}

fn add(
    name: String,
    priority: AccountPriority,
    linked_home: Option<PathBuf>,
    device: bool,
) -> Result<()> {
    let name = name.trim().to_owned();
    validate_name(&name)?;
    let check_name = |accounts: &[Account]| {
        ensure!(
            !accounts.iter().any(|a| a.name == name),
            "Codex account {name} is already registered"
        );
        Ok(())
    };
    check_name(&registry()?.accounts)?;
    let id = Uuid::new_v4().to_string();
    let managed = root().join("accounts").join(&id);
    let linked_home = linked_home.map(fs::canonicalize).transpose()?;
    let home = linked_home.as_deref().unwrap_or(&managed);
    if linked_home.is_none() {
        create_home(home)?;
    }
    // Do not hold the registry lock while waiting for interactive authorization.
    let result = (|| {
        if linked_home.is_none() {
            let mut cmd = std::process::Command::new("codex");
            cmd.env("CODEX_HOME", home).args([
                "login",
                "-c",
                r#"cli_auth_credentials_store="file""#,
            ]);
            if device {
                cmd.arg("--device-auth");
            }
            ensure!(
                cmd.status().context("Cannot start codex login")?.success(),
                "Codex login did not complete"
            );
        }
        let identity = login_identity(home)?;
        edit(|accounts| {
            check_name(accounts)?;
            ensure!(
                !accounts
                    .iter()
                    .any(|a| a.identity == identity || a.home() == home),
                "This Codex login is already registered"
            );
            accounts.push(Account {
                name: name.clone(),
                id,
                linked_home: linked_home.clone(),
                identity,
                priority,
                added_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
            });
            Ok(())
        })
    })();
    if result.is_err() && linked_home.is_none() {
        // Only this invocation's newly allocated directory is eligible for cleanup.
        let _ = fs::remove_dir_all(&managed);
    }
    result?;
    println!("Codex account registered");
    Ok(())
}

impl AccountsCommand {
    pub fn run(self) -> Result<()> {
        match self {
            Self::Add {
                name,
                priority,
                current,
                home,
                device_auth,
            } => {
                let home = if current {
                    let file = codex_auth_file();
                    ensure!(
                        file.file_name().is_some_and(|s| s == "auth.json"),
                        "Link a Codex home containing auth.json"
                    );
                    Some(
                        file.parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or(Path::new("."))
                            .to_owned(),
                    )
                } else {
                    home
                };
                add(name, priority, home, device_auth)
            }
            Self::SetPriority { name, priority } => {
                edit(|accounts| {
                    let entry = accounts
                        .iter_mut()
                        .find(|a| a.name == name)
                        .with_context(|| format!("Codex account {name} is not registered"))?;
                    entry.priority = priority;
                    Ok(())
                })?;
                println!("Set priority for {name} to {priority}");
                Ok(())
            }
            Self::Remove { name } => {
                let account = edit(|accounts| {
                    let index = accounts
                        .iter()
                        .position(|a| a.name == name)
                        .with_context(|| format!("Codex account {name} is not registered"))?;
                    ensure!(
                        !accounts[index].active(),
                        "Codex account {name} is in use. Stop its listener before removing it."
                    );
                    Ok(accounts.remove(index))
                })?;
                if account.linked_home.is_none() {
                    let home = account.home();
                    if home.exists() {
                        fs::remove_dir_all(home)?;
                    }
                }
                for ext in ["json", "active"] {
                    if let Err(err) = fs::remove_file(account.state_file(ext))
                        && err.kind() != std::io::ErrorKind::NotFound
                    {
                        return Err(err.into());
                    }
                }
                println!("Removed account {name}");
                Ok(())
            }
            Self::List { sort } => listing::list(registry()?.accounts, sort, &[]),
            Self::Update => {
                let accounts = registry()?.accounts;
                let mut failed = Vec::new();
                if !accounts.is_empty() {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    for account in &accounts {
                        // Keep login names and underlying authentication/RPC errors out of stderr.
                        if runtime.block_on(usage::refresh(account)).is_err() {
                            failed.push(account.id.clone());
                        }
                    }
                }
                listing::list(accounts, None, &failed)?;
                ensure!(
                    failed.is_empty(),
                    "Some Codex usage updates failed. Check the marked logins and Codex CLI availability."
                );
                Ok(())
            }
        }
    }
}

struct Selected {
    account: Account,
    _lease: File,
}
static SELECTED: OnceLock<Selected> = OnceLock::new();

/// Select once before constructing any provider clients. All routes, including
/// search and compaction, then share exactly the same credential file.
pub fn select_for_listener(requested: Option<&str>) -> Result<()> {
    if requested.is_none()
        && (std::env::var_os("CCP_CODEX_AUTH_FILE").is_some()
            || !root().join("accounts.json").try_exists()?)
    {
        return Ok(());
    }
    let _guard = lock_registry(&root().join("accounts.lock"))?;
    let accounts = registry()?.accounts;
    let account = if let Some(name) = requested {
        accounts
            .into_iter()
            .find(|a| a.name == name)
            .with_context(|| format!("Codex account {name} is not registered"))?
    } else if accounts.is_empty() {
        return Ok(());
    } else {
        listing::preferred(accounts)?
    };
    account.check_login()?;
    let path = account.state_file("active");
    fs::create_dir_all(path.parent().context("Missing Codex state directory")?)?;
    let lease = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    lease.lock_shared()?;
    SELECTED
        .set(Selected {
            account,
            _lease: lease,
        })
        .map_err(|_| anyhow::anyhow!("A Codex login is already selected"))
}

pub(super) fn selected_login() -> Option<(PathBuf, String)> {
    SELECTED.get().map(|s| {
        (
            s.account.home().join("auth.json"),
            s.account.identity.clone(),
        )
    })
}

pub(super) fn observe_limits(event: &serde_json::Value) {
    if let Some(selected) = SELECTED.get() {
        usage::observe(&selected.account, event);
    }
}
