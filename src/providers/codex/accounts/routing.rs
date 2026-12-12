//! One listener-wide choice, with one immutable login per upstream attempt.
use std::fs::{self, File};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{Account, listing, lock_registry, registry, root, usage};
use crate::providers::codex::{
    auth::token_store::{CodexCliAuthStore, CodexTokenStore},
    client::{CodexError, CodexHttpClient},
    events::{self, CodexEventFailure, CodexFailureKind, CodexLimitWindow},
};

pub(crate) struct Login {
    account: Account,
    client: OnceLock<Arc<CodexHttpClient>>,
    // An older request may still be streaming after another selects a new login.
    _lease: File,
}

impl Login {
    fn open(account: Account) -> Result<Arc<Self>> {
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
        Ok(Arc::new(Self {
            account,
            client: OnceLock::new(),
            _lease: lease,
        }))
    }

    pub(crate) fn id(&self) -> &str {
        &self.account.id
    }

    pub(crate) fn client(&self) -> &Arc<CodexHttpClient> {
        self.client.get_or_init(|| {
            let store = CodexCliAuthStore::registered(
                self.account.home().join("auth.json"),
                self.account.identity.clone(),
            );
            Arc::new(CodexHttpClient::with_store(CodexTokenStore::new(store)))
        })
    }

    /// A quota event alone never retries a turn. Only an explicit rejection can.
    pub(crate) fn observe(&self, event: &Value, failure: Option<&CodexEventFailure>) -> bool {
        if event["type"] == "codex.rate_limits" {
            usage::observe(&self.account, event);
            return false;
        }
        let Some(failure) = failure else {
            return false;
        };
        if failure.kind == CodexFailureKind::SafetyBlock {
            return false;
        }
        if let Some(limit) = events::usage_limit_from_event(event) {
            let reset = if limit.window == Some(CodexLimitWindow::FiveHour) {
                None
            } else {
                limit.resets_at.or_else(|| {
                    let seconds = events::event_error(event)?["resets_in_seconds"].as_u64()?;
                    Some(super::now_seconds().saturating_add(seconds))
                })
            };
            self.rejection(429, failure.retry_after.as_deref(), reset);
            return true;
        }
        self.rejection(failure.status, failure.retry_after.as_deref(), None);
        failure.status == 429 && failure.kind == CodexFailureKind::RateLimit
    }

    pub(crate) fn response(&self, status: u16, headers: &http::HeaderMap) {
        usage::observe_headers(&self.account, status, headers);
    }

    pub(crate) fn rejection(&self, status: u16, retry_after: Option<&str>, reset: Option<u64>) {
        usage::rejection(&self.account, status, retry_after, reset);
    }
}

struct Listener {
    current: Mutex<Option<Arc<Login>>>,
}

static LISTENER: OnceLock<Listener> = OnceLock::new();

/// Only the dedicated listener opts in. Keep the regular CLI credential
/// path when no accounts are registered or a credential file was supplied.
pub fn select_for_listener() -> Result<()> {
    if std::env::var_os("CCP_CODEX_AUTH_FILE").is_some()
        || !root().join("accounts.json").try_exists()?
    {
        return Ok(());
    }
    let _guard = lock_registry(&root().join("accounts.lock"))?;
    let accounts = registry()?.accounts;
    if accounts.is_empty() {
        return Ok(());
    }
    if let Err(error) = listing::preferred(accounts, None, &[])
        && error.status != 429
    {
        anyhow::bail!("No registered Codex login is valid. Check codex accounts list.");
    }
    // The first request must use the latest observations, including updates
    // made between startup and that request.
    LISTENER
        .set(Listener {
            current: Mutex::new(None),
        })
        .map_err(|_| anyhow::anyhow!("Codex account routing is already initialized"))
}

fn unavailable() -> CodexError {
    CodexError::new(500, "Cannot read the Codex account registry".into())
}

impl Listener {
    fn select(&self, tried: &[String]) -> Result<Arc<Login>, CodexError> {
        let _guard = lock_registry(&root().join("accounts.lock")).map_err(|_| unavailable())?;
        let mut current = self.current.lock().map_err(|_| unavailable())?;
        let accounts = registry().map_err(|_| unavailable())?.accounts;
        let active = current.as_ref().map(|login| login.id());
        let account = listing::preferred(accounts, active, tried)?;
        if let Some(selected) = current.as_ref()
            && selected.id() == account.id
        {
            return Ok(selected.clone());
        }
        let next = Login::open(account).map_err(|_| unavailable())?;
        *current = Some(next.clone());
        Ok(next)
    }
}

/// Each request (or WebSocket turn) may try each registration at most once.
#[derive(Default)]
pub(crate) struct Attempts {
    tried: Vec<String>,
}

impl Attempts {
    pub(crate) fn enabled() -> bool {
        LISTENER.get().is_some()
    }

    pub(crate) async fn next(&mut self) -> Result<Option<Arc<Login>>, CodexError> {
        let Some(listener) = LISTENER.get() else {
            return Ok(None);
        };
        let tried = self.tried.clone();
        let selected = tokio::task::spawn_blocking(move || listener.select(&tried))
            .await
            .map_err(|_| unavailable())??;
        self.tried.push(selected.id().to_owned());
        Ok(Some(selected))
    }
}
