//! Account selection, bounded retries, and usage logging around an upstream request.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{
    HeaderValue, StatusCode,
    header::{AUTHORIZATION, RETRY_AFTER},
};
use axum::response::Response;
use futures_util::{StreamExt, stream};
use serde_json::Value;

use super::account_usage::UsageFiles;
use super::pool::{AccountPool, AccountUse, BlockReason, PoolAccount, PoolEvent, Selection};
use super::{accounts, new_upstream_client, ratelimit};
use crate::anthropic::error::json_error;
use crate::logging::{Logger, create_logger};
use crate::traffic::TrafficCapture;

const USAGE_PROBE_MODEL: &str = "claude-fable-5-1";
const USAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const USAGE_PROBE_CONCURRENCY: usize = 3;

#[derive(PartialEq, Eq)]
struct RefreshStamp {
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl RefreshStamp {
    fn new(metadata: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            identity: (
                metadata.dev(),
                metadata.ino(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            ),
        }
    }
}

struct PriorityRegistry {
    path: PathBuf,
    last_read: tokio::sync::Mutex<Option<RefreshStamp>>,
}

impl PriorityRegistry {
    async fn refresh(&self, pool: &Mutex<AccountPool>) -> anyhow::Result<()> {
        let mut last_read = self.last_read.lock().await;
        let metadata = match tokio::fs::metadata(&self.path).await {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let stamp = RefreshStamp::new(&metadata);
        if last_read.as_ref() != Some(&stamp) {
            let contents = tokio::fs::read(&self.path).await?;
            let stored: accounts::StoredAnthropicAccounts = serde_json::from_slice(&contents)?;
            lock_pool(pool).update_priorities(&stored.accounts);
            *last_read = Some(stamp);
        }
        Ok(())
    }
}

pub(super) struct AccountRelay {
    priority_registry: Option<PriorityRegistry>,
    pool: Option<Arc<Mutex<AccountPool>>>,
    usage_files: Option<Arc<UsageFiles>>,
    last_refresh: Arc<tokio::sync::Mutex<BTreeMap<String, RefreshStamp>>>,
    refresh_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AccountRelay {
    pub(super) fn new() -> Self {
        let mut relay = Self::with_usage_directory(
            registered_account_pool(),
            crate::paths::state_dir().join("anthropic").join("accounts"),
        );
        relay.priority_registry = Some(PriorityRegistry {
            path: accounts::registry_path(),
            last_read: Default::default(),
        });
        relay
    }

    pub(super) fn with_pool(pool: Option<AccountPool>) -> Self {
        Self {
            priority_registry: None,
            pool: pool.map(|pool| Arc::new(Mutex::new(pool))),
            usage_files: None,
            last_refresh: Arc::new(tokio::sync::Mutex::new(BTreeMap::new())),
            refresh_task: Mutex::new(None),
        }
    }

    pub(super) fn with_usage_directory(pool: Option<AccountPool>, directory: PathBuf) -> Self {
        let mut relay = Self::with_pool(pool);
        relay.usage_files = Some(Arc::new(UsageFiles::new(directory)));
        // Read-only CLI commands construct providers too. Snapshot writes must
        // be triggered explicitly by startup, relayed traffic, or accounts update.
        relay
    }

    pub(super) async fn initialize(&self, base_url: &str) {
        let Some(pool) = &self.pool else {
            return;
        };
        let targets = {
            let pool = lock_pool(pool);
            pool.observation_targets()
        };
        let log = create_logger("anthropic");
        let targets: Vec<_> = targets
            .into_iter()
            .map(|selection| {
                let previous = self.usage_files.as_ref().and_then(|files| {
                    files.read(&selection.account.name).unwrap_or_else(|err| {
                        log.warn(
                            "anthropic_account_usage_read_failed",
                            Some(serde_json::Map::from_iter([
                                ("account".into(), serde_json::json!(selection.account.name)),
                                ("error".into(), serde_json::json!(err.to_string())),
                            ])),
                        );
                        None
                    })
                });
                // Keep old observations until the probe confirms fresh usage.
                // An empty startup snapshot would otherwise erase Fable limits.
                if previous.is_none() {
                    let pool = lock_pool(pool);
                    self.save_usage(
                        &selection.account.name,
                        pool.usage_snapshot(&selection, now_unix_secs()),
                    );
                }
                (selection, previous)
            })
            .collect();
        log.info(
            "anthropic_accounts_refresh_started",
            Some(serde_json::Map::from_iter([
                (
                    "loadedAccountCount".into(),
                    serde_json::json!(targets.len()),
                ),
                ("source".into(), serde_json::json!("startup")),
                ("model".into(), serde_json::json!(USAGE_PROBE_MODEL)),
            ])),
        );
        let mut probes = stream::iter(targets)
            .map(|(selection, previous)| async move {
                let started = Instant::now();
                let response = probe_account(base_url, &selection.account.token).await;
                (selection, response, started.elapsed(), previous)
            })
            .buffer_unordered(USAGE_PROBE_CONCURRENCY);
        let mut failures = 0;
        while let Some((selection, response, elapsed, previous)) = probes.next().await {
            let mut fields = serde_json::Map::from_iter([
                ("account".into(), serde_json::json!(selection.account.name)),
                ("source".into(), serde_json::json!("startup")),
                ("ms".into(), serde_json::json!(elapsed.as_millis())),
            ]);
            match response {
                Ok(response) => {
                    let status = response.status();
                    let observation = ratelimit::observe(response.headers());
                    let refreshed = status.is_success() && !observation.windows.is_empty();
                    let (events, counts) = {
                        let mut pool = lock_pool(pool);
                        let now = now_unix_secs();
                        let events = pool.observe(&selection, status, &observation, now);
                        if !refreshed && let Some(previous) = &previous {
                            pool.preserve_unobserved_windows(&selection, previous, now);
                        }
                        self.save_usage(
                            &selection.account.name,
                            pool.usage_snapshot(&selection, now),
                        );
                        (events, pool.count_fields(now))
                    };
                    fields.insert("status".into(), serde_json::json!(status.as_u16()));
                    fields.insert(
                        "observedWindowCount".into(),
                        serde_json::json!(observation.windows.len()),
                    );
                    log_pool_events(&log, "startup", &events, &counts);
                    if refreshed {
                        log.info("anthropic_account_usage_refreshed", Some(fields));
                    } else {
                        failures += 1;
                        log.warn("anthropic_account_usage_refresh_failed", Some(fields));
                    }
                }
                Err(err) => {
                    failures += 1;
                    if let Some(previous) = &previous {
                        lock_pool(pool).preserve_unobserved_windows(
                            &selection,
                            previous,
                            now_unix_secs(),
                        );
                    }
                    fields.extend(upstream_error_details(err).1);
                    log.warn("anthropic_account_usage_refresh_failed", Some(fields));
                }
            }
        }
        if let Some(files) = &self.usage_files {
            files.flush().await;
        }
        let mut fields = lock_pool(pool).count_fields(now_unix_secs());
        fields.insert("failedAccountCount".into(), serde_json::json!(failures));
        log.info("anthropic_accounts_refresh_completed", Some(fields));
        self.start_usage_watcher();
    }

    fn start_usage_watcher(&self) {
        if self.pool.is_none() || self.usage_files.is_none() {
            return;
        }
        let mut task = self
            .refresh_task
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if task.as_ref().is_some_and(|task| !task.is_finished()) {
            return;
        }
        let observer = Self {
            priority_registry: None,
            pool: self.pool.clone(),
            usage_files: self.usage_files.clone(),
            last_refresh: self.last_refresh.clone(),
            refresh_task: Mutex::new(None),
        };
        *task = Some(tokio::spawn(async move {
            let log = create_logger("anthropic");
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Some(pool) = &observer.pool {
                    observer
                        .sync_usage_refresh(pool, &log, "usage-watcher")
                        .await;
                }
            }
        }));
    }

    fn save_all_usage(&self, pool: &AccountPool, now: u64) {
        for (account, snapshot) in pool.usage_snapshots(now) {
            self.save_usage(account, snapshot);
        }
    }

    fn save_usage(&self, account: &str, snapshot: Value) {
        if let Some(files) = &self.usage_files {
            files.write(account, snapshot);
        }
    }

    async fn sync_usage_refresh(&self, pool: &Mutex<AccountPool>, log: &Logger, req_id: &str) {
        if let Err(err) = self.load_usage_refresh(pool, log, req_id).await {
            log.warn(
                "anthropic_accounts_usage_reload_failed",
                Some(serde_json::Map::from_iter([
                    ("reqId".into(), serde_json::json!(req_id)),
                    ("error".into(), serde_json::json!(err.to_string())),
                ])),
            );
        }
    }

    async fn load_usage_refresh(
        &self,
        pool: &Mutex<AccountPool>,
        log: &Logger,
        req_id: &str,
    ) -> anyhow::Result<()> {
        let Some(files) = &self.usage_files else {
            return Ok(());
        };
        let mut previous = self.last_refresh.lock().await;
        let names: Vec<_> = lock_pool(pool).accounts().map(|a| a.name.clone()).collect();
        let mut loaded = Vec::new();
        // A bad or missing account file must not prevent other accounts updating.
        // The pool is never locked during metadata reads or JSON parsing.
        for name in names {
            let result: anyhow::Result<Option<_>> = async {
                let path = files.refresh_path(&name);
                let metadata = match tokio::fs::metadata(&path).await {
                    Ok(metadata) => metadata,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                    Err(err) => return Err(err.into()),
                };
                let stamp = RefreshStamp::new(&metadata);
                if previous.get(&name) == Some(&stamp) {
                    return Ok(None);
                }
                let snapshot =
                    super::account_usage::decode_snapshot(&tokio::fs::read(path).await?)?;
                anyhow::ensure!(
                    snapshot["account"].as_str() == Some(name.as_str()),
                    "Account does not match usage refresh"
                );
                Ok(Some((stamp, snapshot)))
            }
            .await;
            match result {
                Ok(Some((stamp, snapshot))) => loaded.push((name, stamp, snapshot)),
                Ok(None) => {}
                Err(err) => log.warn(
                    "anthropic_accounts_usage_reload_failed",
                    Some(serde_json::Map::from_iter([
                        ("reqId".into(), serde_json::json!(req_id)),
                        ("account".into(), serde_json::json!(name)),
                        ("error".into(), serde_json::json!(err.to_string())),
                    ])),
                ),
            }
        }
        let (updated, mut fields) = {
            let mut pool = lock_pool(pool);
            let now = now_unix_secs();
            let updated = loaded
                .iter()
                .filter(|(_, _, snapshot)| pool.apply_usage_refresh(snapshot, now))
                .count();
            if updated > 0 {
                self.save_all_usage(&pool, now);
            }
            (updated, pool.count_fields(now))
        };
        for (name, stamp, _) in loaded {
            previous.insert(name, stamp);
        }
        if updated > 0 {
            fields.insert("reqId".into(), serde_json::json!(req_id));
            fields.insert("updatedAccountCount".into(), serde_json::json!(updated));
            log.info("anthropic_accounts_usage_reloaded", Some(fields));
        }
        Ok(())
    }

    pub(super) async fn send(
        &self,
        builder: reqwest::RequestBuilder,
        req_id: &str,
        traffic: Option<&TrafficCapture>,
    ) -> Result<reqwest::Response, Response> {
        let (mut client, request) = builder.build_split();
        let request = request.map_err(|err| upstream_error(err, req_id, None, Duration::ZERO))?;
        let Some(pool) = &self.pool else {
            return send_upstream(&client, request, req_id, None, traffic).await;
        };
        let log = create_logger("anthropic");
        if let Some(registry) = &self.priority_registry
            && let Err(err) = registry.refresh(pool).await
        {
            log.warn(
                "anthropic_accounts_load_failed",
                Some(serde_json::Map::from_iter([
                    ("reqId".into(), serde_json::json!(req_id)),
                    ("error".into(), serde_json::json!(err.to_string())),
                ])),
            );
        }
        {
            let mut pool = lock_pool(pool);
            if pool.update_threshold(crate::config::anthropic_switch_threshold()) {
                self.save_all_usage(&pool, now_unix_secs());
            }
        }
        let mut tried_accounts = Vec::new();
        let mut rejected = None;
        let retry_at = loop {
            self.sync_usage_refresh(pool, &log, req_id).await;
            let selection = {
                let mut pool = lock_pool(pool);
                let now = now_unix_secs();
                let Some(selection) = pool.select(now, &tried_accounts) else {
                    break pool.next_recovery(now);
                };
                selection
            };
            let Some(mut attempt) = request.try_clone() else {
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    "anthropic account retries require a buffered request body",
                ));
            };
            let Some(authorization) = bearer_authorization(&selection.account.token) else {
                return Err(json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "api_error",
                    format!(
                        "Claude account {} has a token that is not a valid header value",
                        selection.account.name
                    ),
                ));
            };
            if let Some(rejected_account) = tried_accounts.last() {
                log_account_retry(&log, req_id, rejected_account, &selection.account.name);
            }
            if selection.account_use != AccountUse::Continued {
                let pool = lock_pool(pool);
                let now = now_unix_secs();
                self.save_all_usage(&pool, now);
                log_account_use(&log, req_id, &selection, &pool, now);
            }
            attempt.headers_mut().insert(AUTHORIZATION, authorization);
            if !tried_accounts.is_empty() {
                // Account failover is another upstream attempt; do not reuse
                // the connection that returned 429 for the previous account.
                client = new_upstream_client().map_err(|err| {
                    upstream_error(err, req_id, Some(&selection.account.name), Duration::ZERO)
                })?;
            }
            let upstream = send_upstream(
                &client,
                attempt,
                req_id,
                Some(&selection.account.name),
                traffic,
            )
            .await?;
            let status = upstream.status();
            let observation = ratelimit::observe(upstream.headers());
            let (events, counts) = {
                let mut pool = lock_pool(pool);
                let now = now_unix_secs();
                let events = pool.observe(&selection, status, &observation, now);
                // Enqueue under the pool lock to preserve observation order;
                // the background writer handles slow disk I/O independently.
                self.save_usage(
                    &selection.account.name,
                    pool.usage_snapshot(&selection, now),
                );
                (events, pool.count_fields(now))
            };
            log_pool_events(&log, req_id, &events, &counts);
            if status != StatusCode::TOO_MANY_REQUESTS {
                return Ok(upstream);
            }
            tried_accounts.push(selection.account.name);
            rejected = Some(upstream);
        };
        match (rejected, retry_at) {
            (Some(mut upstream), _) => {
                upstream.extensions_mut().insert(super::UpstreamRateLimit {
                    attempted_accounts: tried_accounts,
                });
                Ok(upstream)
            }
            (None, Some(until)) => {
                let mut response = json_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    "rate_limit_error",
                    "All registered Claude accounts are currently unavailable. Retry after the indicated delay.",
                );
                response.headers_mut().insert(
                    RETRY_AFTER,
                    HeaderValue::from(until.saturating_sub(now_unix_secs())),
                );
                Err(response)
            }
            (None, None) => send_upstream(&client, request, req_id, None, traffic).await,
        }
    }
}

impl Drop for AccountRelay {
    fn drop(&mut self) {
        if let Some(task) = self
            .refresh_task
            .get_mut()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

pub(super) async fn probe_account(
    base_url: &str,
    token: &str,
) -> Result<reqwest::Response, reqwest::Error> {
    // setup-token credentials support model requests. Fable responses include
    // the 7d_oi window, which an Opus-only request may omit.
    new_upstream_client()?
        .post(format!(
            "{}/v1/messages?beta=true",
            base_url.trim_end_matches('/')
        ))
        .bearer_auth(token)
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "claude-code-20250219,oauth-2025-04-20")
        .header(
            "user-agent",
            concat!("claude-code-proxy/", env!("CARGO_PKG_VERSION")),
        )
        .header("x-app", "cli")
        .timeout(USAGE_PROBE_TIMEOUT)
        .json(&serde_json::json!({
            "model": USAGE_PROBE_MODEL,
            "max_tokens": 1,
            "stream": false,
            "system": "You are Claude Code, Anthropic's official CLI for Claude.",
            "messages": [{"role": "user", "content": "Reply only OK."}],
        }))
        .send()
        .await
}

async fn send_upstream(
    client: &reqwest::Client,
    request: reqwest::Request,
    req_id: &str,
    account: Option<&str>,
    traffic: Option<&TrafficCapture>,
) -> Result<reqwest::Response, Response> {
    let started = Instant::now();
    let upstream = client
        .execute(request)
        .await
        .map_err(|err| upstream_error(err, req_id, account, started.elapsed()))?;
    if let Some(traffic) = traffic {
        write_upstream_response_headers(traffic, &upstream, started.elapsed());
    }
    Ok(upstream)
}

fn registered_account_pool() -> Option<AccountPool> {
    let stored = match accounts::file_store().load() {
        Ok(stored) => stored,
        Err(err) => {
            create_logger("anthropic").warn(
                "anthropic_accounts_load_failed",
                Some(serde_json::Map::from_iter([(
                    "error".to_string(),
                    serde_json::json!(err.to_string()),
                )])),
            );
            return None;
        }
    };
    if stored.accounts.is_empty() {
        return None;
    }
    let pool_accounts = stored.accounts.into_iter().map(PoolAccount::from).collect();
    Some(AccountPool::new(
        pool_accounts,
        crate::config::anthropic_switch_threshold(),
        crate::config::anthropic_active_account().as_deref(),
    ))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// `None` when the stored token cannot be sent as a header value, for example because it
/// contains a line break.
fn bearer_authorization(token: &str) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

fn write_upstream_response_headers(
    traffic: &TrafficCapture,
    response: &reqwest::Response,
    elapsed: Duration,
) {
    traffic.write_json(
        "030-upstream-response-headers",
        &serde_json::json!({
            "status": response.status().as_u16(),
            "elapsedMs": elapsed.as_millis(),
            "headers": headers_to_json(response.headers()),
        }),
    );
}

fn headers_to_json(headers: &axum::http::HeaderMap) -> Value {
    let mut out = serde_json::Map::new();
    for (name, value) in headers {
        out.insert(
            name.to_string(),
            Value::String(value.to_str().unwrap_or("").to_string()),
        );
    }
    Value::Object(out)
}

/// Callers drop the guard within the statement so it is never held across an `.await`.
fn lock_pool(pool: &Mutex<AccountPool>) -> MutexGuard<'_, AccountPool> {
    pool.lock().expect("anthropic account pool lock")
}

pub(super) fn upstream_error(
    err: reqwest::Error,
    req_id: &str,
    account: Option<&str>,
    elapsed: Duration,
) -> Response {
    let (message, mut fields) = upstream_error_details(err);
    fields.extend([
        ("reqId".into(), serde_json::json!(req_id)),
        ("account".into(), serde_json::json!(account)),
        ("ms".into(), serde_json::json!(elapsed.as_millis())),
    ]);
    create_logger("anthropic").warn("anthropic_upstream_request_failed", Some(fields));
    json_error(
        StatusCode::BAD_GATEWAY,
        "api_error",
        format!("anthropic upstream request failed: {message}"),
    )
}

fn upstream_error_details(err: reqwest::Error) -> (String, serde_json::Map<String, Value>) {
    // Only retain the origin: URLs may carry credentials in userinfo, paths,
    // or query parameters. Never format the request, its headers, or its body.
    let upstream = err.url().map(|url| url.origin().ascii_serialization());
    let err = err.without_url();
    let message = err.to_string();
    let phase = if err.is_builder() {
        "build"
    } else if err.is_connect() {
        "connect"
    } else {
        // execute() covers sending the request and waiting for response headers.
        "send"
    };
    let mut chain = vec![message.clone()];
    let mut io_kind = None;
    let mut os_error = None;
    let mut source = err.source();
    while let Some(cause) = source {
        chain.push(cause.to_string());
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            io_kind = Some(format!("{:?}", io.kind()));
            os_error = io.raw_os_error();
        }
        source = cause.source();
    }
    let fields = serde_json::Map::from_iter([
        ("error".into(), serde_json::json!(message)),
        ("rootCause".into(), serde_json::json!(chain.last())),
        ("errorChain".into(), serde_json::json!(chain)),
        ("phase".into(), serde_json::json!(phase)),
        ("isConnect".into(), serde_json::json!(err.is_connect())),
        ("isTimeout".into(), serde_json::json!(err.is_timeout())),
        ("ioKind".into(), serde_json::json!(io_kind)),
        ("osError".into(), serde_json::json!(os_error)),
        ("upstream".into(), serde_json::json!(upstream)),
    ]);
    (message, fields)
}

fn log_account_use(
    log: &Logger,
    req_id: &str,
    selection: &Selection,
    pool: &AccountPool,
    now: u64,
) {
    let registered = match accounts::file_store().load() {
        Ok(stored) => Some(stored),
        Err(err) => {
            log.warn(
                "anthropic_accounts_load_failed",
                Some(serde_json::Map::from_iter([
                    ("reqId".into(), serde_json::json!(req_id)),
                    ("error".into(), serde_json::json!(err.to_string())),
                ])),
            );
            None
        }
    };
    if let Some(fields) = selection_fields(req_id, selection, pool, registered.as_ref(), now) {
        log.info("anthropic_account_selected", Some(fields));
    }
}

fn selection_fields(
    req_id: &str,
    selection: &Selection,
    pool: &AccountPool,
    registered: Option<&accounts::StoredAnthropicAccounts>,
    now: u64,
) -> Option<serde_json::Map<String, Value>> {
    let previous_account = match &selection.account_use {
        AccountUse::Continued | AccountUse::UsageProbe => return None,
        AccountUse::First => None,
        AccountUse::Switched { previous } => Some(previous.as_str()),
    };
    let mut fields = pool.count_fields(now);
    fields.extend([
        ("reqId".to_string(), serde_json::json!(req_id)),
        (
            "account".to_string(),
            serde_json::json!(selection.account.name),
        ),
        (
            "previousAccount".to_string(),
            serde_json::json!(previous_account),
        ),
        (
            "registeredAccountCount".into(),
            serde_json::json!(registered.map(|stored| stored.accounts.len())),
        ),
        (
            "registrationReloadRequired".into(),
            serde_json::json!(registered.map(|stored| {
                !pool
                    .accounts()
                    .map(|account| (&account.name, &account.token))
                    .eq(stored
                        .accounts
                        .iter()
                        .map(|account| (&account.name, &account.token)))
            })),
        ),
    ]);
    Some(fields)
}

fn log_account_retry(log: &Logger, req_id: &str, rejected_account: &str, next_account: &str) {
    log.info(
        "anthropic_account_retry",
        Some(serde_json::Map::from_iter([
            ("reqId".to_string(), serde_json::json!(req_id)),
            ("account".to_string(), serde_json::json!(rejected_account)),
            ("nextAccount".to_string(), serde_json::json!(next_account)),
            (
                "status".to_string(),
                serde_json::json!(StatusCode::TOO_MANY_REQUESTS.as_u16()),
            ),
        ])),
    );
}

fn log_pool_events(
    log: &Logger,
    req_id: &str,
    events: &[PoolEvent],
    counts: &serde_json::Map<String, Value>,
) {
    for event in events {
        match event {
            PoolEvent::Blocked {
                account,
                reason,
                until_unix_secs,
            } => {
                let mut fields = serde_json::Map::from_iter([
                    ("reqId".to_string(), serde_json::json!(req_id)),
                    ("account".to_string(), serde_json::json!(account)),
                    (
                        "untilUnixSecs".to_string(),
                        serde_json::json!(until_unix_secs),
                    ),
                ]);
                match reason {
                    BlockReason::Utilization {
                        window,
                        utilization,
                    } => {
                        fields.insert("window".to_string(), serde_json::json!(window));
                        fields.insert("utilization".to_string(), serde_json::json!(utilization));
                    }
                    BlockReason::TooManyRequests => {
                        fields.insert(
                            "status".to_string(),
                            serde_json::json!(StatusCode::TOO_MANY_REQUESTS.as_u16()),
                        );
                    }
                }
                fields.extend(counts.clone());
                log.info("anthropic_account_blocked", Some(fields));
            }
            PoolEvent::Invalidated { account } => {
                let mut fields = counts.clone();
                fields.extend([
                    ("reqId".to_string(), serde_json::json!(req_id)),
                    ("account".to_string(), serde_json::json!(account)),
                    (
                        "status".to_string(),
                        serde_json::json!(StatusCode::UNAUTHORIZED.as_u16()),
                    ),
                ]);
                log.warn("anthropic_account_invalid", Some(fields));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live_update_pool(first_usage: f64) -> AccountPool {
        use super::super::ratelimit::{FABLE_WEEKLY_WINDOW, RateLimitObservation, WindowUsage};
        let mut pool = AccountPool::new(
            ["first", "second"]
                .into_iter()
                .map(|name| PoolAccount {
                    priority: Default::default(),
                    name: name.into(),
                    token: format!("synthetic-{name}"),
                })
                .collect(),
            0.98,
            None,
        );
        for (selection, utilization) in pool
            .observation_targets()
            .into_iter()
            .zip([first_usage, 1.0])
        {
            pool.observe(
                &selection,
                StatusCode::OK,
                &RateLimitObservation {
                    windows: vec![WindowUsage {
                        window: FABLE_WEEKLY_WINDOW,
                        utilization,
                        reset_at_unix_secs: Some(4102444800),
                    }],
                    retry_after_secs: None,
                },
                now_unix_secs(),
            );
        }
        pool
    }

    fn recovered_second_snapshot() -> Value {
        use super::super::ratelimit::{FABLE_WEEKLY_WINDOW, RateLimitObservation, WindowUsage};
        let mut pool = live_update_pool(1.0);
        let second = pool.observation_targets()[1].clone();
        pool.observe(
            &second,
            StatusCode::OK,
            &RateLimitObservation {
                windows: vec![WindowUsage {
                    window: FABLE_WEEKLY_WINDOW,
                    utilization: 0.26,
                    reset_at_unix_secs: Some(4102444800),
                }],
                retry_after_secs: None,
            },
            now_unix_secs(),
        );
        pool.usage_snapshot(&second, now_unix_secs())
    }

    #[tokio::test]
    async fn explicit_update_reaches_idle_pool_without_another_request() {
        let directory = tempfile::TempDir::new().unwrap();
        let relay = AccountRelay::with_usage_directory(
            Some(live_update_pool(1.0)),
            directory.path().to_path_buf(),
        );
        relay.initialize("://invalid").await;
        UsageFiles::new(directory.path().to_path_buf())
            .publish_refresh(&[recovered_second_snapshot()])
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let ready = {
                    let pool = lock_pool(relay.pool.as_ref().unwrap());
                    let second = pool.observation_targets()[1].clone();
                    pool.usage_snapshot(&second, now_unix_secs())["eligible"] == true
                };
                if ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("accounts update must reach an idle running pool without a restart or request");
    }

    #[tokio::test]
    async fn usage_watcher_stops_when_relay_is_dropped() {
        let directory = tempfile::TempDir::new().unwrap();
        let relay = AccountRelay::with_usage_directory(
            Some(live_update_pool(1.0)),
            directory.path().to_path_buf(),
        );
        let pool = Arc::downgrade(relay.pool.as_ref().unwrap());
        relay.start_usage_watcher();
        drop(relay);
        tokio::time::timeout(Duration::from_secs(1), async {
            while pool.strong_count() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the refresh watcher must release state when its service stops");
    }

    #[tokio::test]
    async fn explicit_update_during_request_is_applied_before_429_failover() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::TempDir::new().unwrap();
        let relay = AccountRelay::with_usage_directory(
            Some(live_update_pool(0.90)),
            directory.path().to_path_buf(),
        );
        let updated = recovered_second_snapshot();
        let path = directory.path().to_path_buf();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mock = tokio::spawn(async move {
            for name in ["first", "second"] {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !headers.windows(4).any(|part| part == b"\r\n\r\n") {
                    let n = connection.read(&mut chunk).await.unwrap();
                    assert!(n > 0);
                    headers.extend_from_slice(&chunk[..n]);
                }
                assert!(
                    String::from_utf8_lossy(&headers).contains(&format!("Bearer synthetic-{name}"))
                );
                if name == "first" {
                    UsageFiles::new(path.clone())
                        .publish_refresh(std::slice::from_ref(&updated))
                        .unwrap();
                    connection.write_all(b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 30\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}").await.unwrap();
                } else {
                    connection
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let response = tokio::time::timeout(
            Duration::from_secs(3),
            relay.send(reqwest::Client::new().get(url), "live-failover", None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "an update arriving in flight must unblock failover within the same request"
        );
        tokio::time::timeout(Duration::from_secs(3), mock)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn partial_second_update_keeps_unconsumed_recovery() {
        use super::super::ratelimit::{FABLE_WEEKLY_WINDOW, RateLimitObservation, WindowUsage};
        let directory = tempfile::TempDir::new().unwrap();
        let make_pool = || {
            AccountPool::new(
                ["first", "second"]
                    .into_iter()
                    .map(|name| PoolAccount {
                        priority: Default::default(),
                        name: name.into(),
                        token: format!("synthetic-{name}"),
                    })
                    .collect(),
                0.98,
                None,
            )
        };
        let observation = |utilization| RateLimitObservation {
            windows: vec![WindowUsage {
                window: FABLE_WEEKLY_WINDOW,
                utilization,
                reset_at_unix_secs: Some(4102444800),
            }],
            retry_after_secs: None,
        };
        let now = now_unix_secs();
        let mut running = make_pool();
        let selections = running.observation_targets();
        for selection in &selections {
            running.observe(selection, StatusCode::OK, &observation(1.0), now);
        }
        let files = UsageFiles::new(directory.path().to_path_buf());
        let mut cli = make_pool();
        let targets = cli.observation_targets();
        cli.observe(&targets[1], StatusCode::OK, &observation(0.26), now);
        let recovered = cli.usage_snapshot(&targets[1], now);
        files.save("second", &recovered).unwrap();
        files.publish_refresh(&[recovered]).unwrap();
        // A repeated CLI update succeeds only for first; second has a transport
        // error, so production publishes only first in this newer batch.
        cli.observe(
            &targets[0],
            StatusCode::TOO_MANY_REQUESTS,
            &observation(1.0),
            now,
        );
        let limited = cli.usage_snapshot(&targets[0], now);
        files.save("first", &limited).unwrap();
        files.publish_refresh(&[limited]).unwrap();
        assert_eq!(files.read("second").unwrap().unwrap()["eligible"], true);
        let relay =
            AccountRelay::with_usage_directory(Some(running), directory.path().to_path_buf());
        let pool = relay.pool.as_ref().unwrap();
        relay
            .load_usage_refresh(pool, &create_logger("anthropic"), "audit-partial-update")
            .await
            .unwrap();
        let snapshot = lock_pool(pool).usage_snapshot(&selections[1], now);
        assert_eq!(
            snapshot["eligible"], true,
            "the second update must not discard the earlier successful recovery of second"
        );
    }

    #[tokio::test]
    async fn upstream_connection_failure_reports_os_cause_without_secrets() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let err = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
            .post(format!(
                "http://secret-user:secret-password@{address}/secret-path?token=secret-query#secret-fragment"
            ))
            .bearer_auth("secret-authorization")
            .body("secret-body")
            .send()
            .await
            .unwrap_err();
        let (message, fields) = upstream_error_details(err);
        assert_eq!(fields["phase"], "connect");
        assert_eq!(fields["isConnect"], true);
        assert_eq!(fields["isTimeout"], false);
        assert_eq!(fields["ioKind"], "ConnectionRefused");
        assert!(fields["osError"].is_number());
        assert_eq!(fields["upstream"], format!("http://{address}"));
        assert!(fields["errorChain"].as_array().unwrap().len() > 1);
        assert_ne!(fields["rootCause"], message);
        assert!(!message.contains("secret-"));
        assert!(!serde_json::to_string(&fields).unwrap().contains("secret-"));
    }

    #[tokio::test]
    async fn upstream_header_timeout_is_distinguished_from_connection_failure() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let (accepted, response) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                listener.accept(),
                client
                    .get(format!("http://{}", listener.local_addr().unwrap()))
                    .send(),
            )
        })
        .await
        .expect("the local timeout probe must finish");
        // Keep the accepted connection open without returning response headers.
        let (_connection, _) = accepted.unwrap();
        let (_, fields) = upstream_error_details(response.unwrap_err());
        assert_eq!(fields["phase"], "send");
        assert_eq!(fields["isConnect"], false);
        assert_eq!(fields["isTimeout"], true);
        assert_eq!(fields["rootCause"], "operation timed out");
    }

    #[test]
    fn upstream_invalid_header_reports_build_failure_without_header_value() {
        let err = reqwest::Client::new()
            .get("http://localhost/")
            .header(AUTHORIZATION, "secret-invalid-header\n")
            .build()
            .unwrap_err();
        let (_, fields) = upstream_error_details(err);
        assert_eq!(fields["phase"], "build");
        assert_eq!(fields["isConnect"], false);
        assert_eq!(fields["isTimeout"], false);
        assert!(fields["errorChain"].as_array().unwrap().len() > 1);
        assert!(!serde_json::to_string(&fields).unwrap().contains("secret-"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_usage_disk_does_not_delay_failover_or_streaming() {
        use super::super::account_usage::ReleaseWriterOnDrop;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().to_path_buf();
        let (started, writing) = tokio::sync::oneshot::channel();
        let started = Mutex::new(Some(started));
        let (release, released) = std::sync::mpsc::channel();
        let files = UsageFiles::with_writer(path.clone(), move |account, snapshot| {
            if let Some(started) = started.lock().unwrap().take() {
                let _ = started.send(());
                let _ = released.recv();
            }
            crate::auth::write_atomically(
                &path.join(format!("{account}.json")).to_string_lossy(),
                snapshot,
            )
        });
        let relay = AccountRelay {
            priority_registry: None,
            pool: Some(Arc::new(Mutex::new(AccountPool::new(
                ["test-first", "test-second"]
                    .into_iter()
                    .map(|name| PoolAccount {
                        priority: Default::default(),
                        name: name.into(),
                        token: format!("token-{name}"),
                    })
                    .collect(),
                0.98,
                None,
            )))),
            usage_files: Some(Arc::new(files)),
            last_refresh: Arc::new(tokio::sync::Mutex::new(BTreeMap::new())),
            refresh_task: Mutex::new(None),
        };
        let release = ReleaseWriterOnDrop(release);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let mock = tokio::spawn(async move {
            let mut writing = Some(writing);
            for account in ["test-first", "test-second"] {
                let (mut connection, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0_u8; 1024];
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let length = connection.read(&mut chunk).await.unwrap();
                    assert!(length > 0);
                    request.extend_from_slice(&chunk[..length]);
                }
                assert!(
                    String::from_utf8(request)
                        .unwrap()
                        .contains(&format!("authorization: Bearer token-{account}"))
                );
                if let Some(writing) = writing.take() {
                    writing.await.unwrap();
                }
                let response: &[u8] = if account == "test-first" {
                    b"HTTP/1.1 429 Too Many Requests\r\nretry-after: 30\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                } else {
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\ndata: ping\n\n"
                };
                connection.write_all(response).await.unwrap();
            }
        });
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            relay.send(reqwest::Client::new().get(url), "req-slow-writer", None),
        )
        .await
        .expect("a blocked disk writer must not block the runtime or account pool")
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.bytes().await.unwrap(), "data: ping\n\n");
        mock.await.unwrap();
        drop(release);
        relay.usage_files.as_ref().unwrap().flush().await;
        for (account, status, eligible) in [("test-first", 429, false), ("test-second", 200, true)]
        {
            let snapshot: Value = serde_json::from_slice(
                &std::fs::read(directory.path().join(format!("{account}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(snapshot["lastResponseStatus"], status);
            assert_eq!(snapshot["eligible"], eligible);
        }
    }

    #[test]
    fn selection_log_distinguishes_six_registered_from_two_loaded_accounts() {
        let stored = accounts::StoredAnthropicAccounts {
            accounts: ["first", "second", "third", "forth", "five", "six"]
                .into_iter()
                .map(|name| accounts::StoredAnthropicAccount {
                    priority: Default::default(),
                    name: name.into(),
                    token: format!("secret-{name}"),
                    added_at: 0,
                })
                .collect(),
        };
        let mut pool = AccountPool::new(
            stored.accounts[..2]
                .iter()
                .map(|account| PoolAccount {
                    priority: Default::default(),
                    name: account.name.clone(),
                    token: account.token.clone(),
                })
                .collect(),
            0.98,
            None,
        );
        let selection = pool.select(100, &[]).unwrap();
        let fields = selection_fields("request", &selection, &pool, Some(&stored), 100).unwrap();
        assert_eq!(fields["registeredAccountCount"], 6);
        assert_eq!(fields["loadedAccountCount"], 2);
        assert_eq!(fields["registrationReloadRequired"], true);
        assert!(!serde_json::to_string(&fields).unwrap().contains("secret-"));

        let mut matching = stored.clone();
        matching.accounts.truncate(2);
        let fields = selection_fields("request", &selection, &pool, Some(&matching), 100).unwrap();
        assert_eq!(fields["registrationReloadRequired"], false);
        matching.accounts[0].token = "replacement".into();
        let fields = selection_fields("request", &selection, &pool, Some(&matching), 100).unwrap();
        assert_eq!(fields["registrationReloadRequired"], true);

        let fields = selection_fields("request", &selection, &pool, None, 100).unwrap();
        assert!(fields["registeredAccountCount"].is_null());
        assert!(fields["registrationReloadRequired"].is_null());
    }
}
