//! CLI entry point for proxy-owned Claude account registrations.

use anyhow::Result;
use axum::http::StatusCode;
use clap::Subcommand;
use futures_util::{StreamExt, stream};
use jiff::{Timestamp, tz::TimeZone};
use serde_json::Value;
use std::cmp::{Ordering, Reverse};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};
use unicode_width::UnicodeWidthStr;

use super::account_relay::{USAGE_PROBE_CONCURRENCY, probe_account};
use super::account_usage::{UsageFiles, saved_window_deadline};
use super::pool::{AccountPool, AccountRank, PoolAccount};
use super::{accounts, ratelimit};
use crate::{config, paths};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Manage Claude accounts used to replace the forwarded login
    Accounts {
        #[command(subcommand)]
        command: AccountsCommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum AccountsCommand {
    /// Register a token from `claude setup-token` read from standard input
    Add {
        name: String,
        /// Routing priority (0 to 100); larger values are preferred
        #[arg(long, default_value_t)]
        priority: accounts::AccountPriority,
    },
    /// Set the routing priority of a registered account (0 to 100)
    SetPriority {
        name: String,
        priority: accounts::AccountPriority,
    },
    /// List registered accounts, selection status, observed usage, and reset times
    List {
        /// Optional column sort. Defaults to the proxy's account selection order.
        #[arg(value_name = "COLUMN:asc|desc", long_help = accounts_sort_help())]
        sort: Option<AccountsListSort>,
    },
    /// Fetch and save usage for all registered accounts, then show the updated list
    Update,
    /// Remove a registered account
    Remove { name: String },
}

#[derive(Clone, Copy, Debug)]
enum AccountColumn {
    Name,
    Status,
    Priority,
    AvailableAt,
    SevenDay,
    SevenDayOi,
    AddedAt,
}

impl AccountColumn {
    const ALL: [Self; 7] = [
        Self::Name,
        Self::Status,
        Self::Priority,
        Self::AvailableAt,
        Self::SevenDay,
        Self::SevenDayOi,
        Self::AddedAt,
    ];

    fn name(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Status => "status",
            Self::Priority => "priority",
            Self::AvailableAt => "available_at",
            Self::SevenDay => "7d",
            Self::SevenDayOi => "7d_oi",
            Self::AddedAt => "added_at",
        }
    }
}

fn accounts_sort_help() -> String {
    format!(
        "Defaults to the proxy's account selection order: confirmed capacity first, then descending priority and highest weekly usage.\n\
         To sort by one column, use <column>:asc or <column>:desc.\n\
         Columns: {}.\n\
         Usage columns sort numerically, dates chronologically, and name/status by text.\n\
         Column sorts show accounts available now first in both directions.\n\
         Within each group, unknown column values stay last and ties retain registration order.",
        AccountColumn::ALL.map(AccountColumn::name).join(", ")
    )
}

#[derive(Clone, Copy, Debug)]
pub struct AccountsListSort {
    column: AccountColumn,
    descending: bool,
}

impl FromStr for AccountsListSort {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let error = || {
            format!(
                "expected <column>:asc or <column>:desc; columns: {}",
                AccountColumn::ALL.map(AccountColumn::name).join(", ")
            )
        };
        let (column, direction) = value.split_once(':').ok_or_else(error)?;
        let column = AccountColumn::ALL
            .into_iter()
            .find(|candidate| candidate.name() == column)
            .ok_or_else(error)?;
        let descending = match direction {
            "asc" => false,
            "desc" => true,
            _ => return Err(error()),
        };
        Ok(Self { column, descending })
    }
}

struct AccountListEntry<'a> {
    registration_index: usize,
    rank: AccountRank,
    account: &'a accounts::StoredAnthropicAccount,
    snapshot: Option<&'a Value>,
    threshold: f64,
    status: &'static str,
    availability: AccountAvailability,
}

impl AccountsListSort {
    fn compare_column(self, left: &AccountListEntry<'_>, right: &AccountListEntry<'_>) -> Ordering {
        let compare_window = |window| {
            compare_sort_values(
                window_utilization(left.snapshot, window),
                window_utilization(right.snapshot, window),
                self.descending,
            )
        };
        match self.column {
            AccountColumn::Name => compare_sort_values(
                Some(left.account.name.as_str()),
                Some(right.account.name.as_str()),
                self.descending,
            ),
            AccountColumn::Status => {
                compare_sort_values(Some(left.status), Some(right.status), self.descending)
            }
            AccountColumn::Priority => compare_sort_values(
                Some(left.account.priority),
                Some(right.account.priority),
                self.descending,
            ),
            AccountColumn::AvailableAt => compare_sort_values(
                left.availability.timestamp(),
                right.availability.timestamp(),
                self.descending,
            )
            .then_with(|| {
                matches!(left.availability, AccountAvailability::Invalid)
                    .cmp(&matches!(right.availability, AccountAvailability::Invalid))
            }),
            AccountColumn::SevenDay => compare_window("7d"),
            AccountColumn::SevenDayOi => compare_window("7d_oi"),
            AccountColumn::AddedAt => compare_sort_values(
                Some(left.account.added_at),
                Some(right.account.added_at),
                self.descending,
            ),
        }
    }
}

fn compare_sort_values<T: PartialOrd>(
    left: Option<T>,
    right: Option<T>,
    descending: bool,
) -> Ordering {
    match (left, right) {
        (Some(left), Some(right)) => {
            let order = left.partial_cmp(&right).unwrap_or(Ordering::Equal);
            if descending { order.reverse() } else { order }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

impl Command {
    pub fn run(self) -> Result<()> {
        match self {
            Self::Accounts { command } => run_accounts(command),
        }
    }
}

fn run_accounts(command: AccountsCommand) -> Result<()> {
    let store = accounts::file_store();
    match command {
        AccountsCommand::Add { name, priority } => {
            eprintln!("Paste the token from `claude setup-token`:");
            let mut token = String::new();
            std::io::stdin().read_line(&mut token)?;
            match store.add_with_priority(&name, &token, priority) {
                Ok(account_count) => {
                    println!(
                        "Registered account {name} ({account_count} accounts) in {}",
                        store.path()
                    );
                    Ok(())
                }
                Err(err) => {
                    eprintln!("{err}");
                    crate::logging::exit(2);
                }
            }
        }
        AccountsCommand::SetPriority { name, priority } => {
            if let Err(err) = store.set_priority(&name, priority) {
                eprintln!("{err}");
                crate::logging::exit(2);
            }
            println!("Set priority for {name} to {priority}");
            Ok(())
        }
        AccountsCommand::List { sort } => list_accounts(store.load()?, sort),
        AccountsCommand::Update => {
            let stored = store.load()?;
            if stored.accounts.is_empty() {
                println!("No Claude accounts registered");
                return Ok(());
            }
            let account_count = stored.accounts.len();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let updated = runtime.block_on(update_account_usage(stored.accounts));
            list_accounts(store.load()?, None)?;
            anyhow::ensure!(
                updated == account_count,
                "Failed to update usage for {} Claude accounts",
                account_count - updated
            );
            Ok(())
        }
        AccountsCommand::Remove { name } => {
            if let Err(err) = store.remove(&name) {
                eprintln!("{err}");
                crate::logging::exit(2);
            }
            println!("Removed account {name}");
            Ok(())
        }
    }
}

fn list_accounts(
    stored: accounts::StoredAnthropicAccounts,
    sort: Option<AccountsListSort>,
) -> Result<()> {
    if stored.accounts.is_empty() {
        println!("No Claude accounts registered");
        return Ok(());
    }
    let usage = UsageFiles::new(paths::state_dir().join("anthropic").join("accounts"));
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let time_zone = TimeZone::system();
    let snapshots: Vec<_> = stored
        .accounts
        .iter()
        .map(|account| match usage.read(&account.name) {
            Ok(snapshot) => snapshot,
            Err(err) => {
                eprintln!("Cannot load usage for {}: {err:#}", account.name);
                None
            }
        })
        .collect();
    let legacy_active = snapshots
        .iter()
        .any(|snapshot| {
            snapshot
                .as_ref()
                .and_then(|snapshot| snapshot["active"].as_bool())
                .is_none()
        })
        .then(|| last_selected_account(&paths::log_file(), &stored.accounts))
        .flatten();
    let configured_threshold = config::configured_anthropic_switch_threshold();
    let mut cursor_index = None;
    let mut entries: Vec<_> = stored
        .accounts
        .iter()
        .zip(&snapshots)
        .enumerate()
        .map(|(index, (account, snapshot))| {
            let snapshot = snapshot.as_ref();
            let active = snapshot
                .and_then(|snapshot| snapshot["active"].as_bool())
                .unwrap_or_else(|| legacy_active.as_deref() == Some(account.name.as_str()));
            if snapshot
                .and_then(|s| s["selectionCursor"].as_bool())
                .unwrap_or(active)
            {
                cursor_index.get_or_insert(index);
            }
            let saved_threshold = snapshot
                .and_then(|s| s["switchThreshold"].as_f64())
                .filter(|v| *v > 0.0 && *v <= 1.0);
            let threshold = configured_threshold
                .or(saved_threshold)
                .unwrap_or(config::DEFAULT_ANTHROPIC_SWITCH_THRESHOLD)
                .min(config::DEFAULT_ANTHROPIC_SWITCH_THRESHOLD);
            let (availability, rank) = account_list_state(
                snapshot,
                account.priority,
                active,
                now,
                threshold,
                saved_threshold.is_none_or(|saved| saved == threshold),
            );
            let status = match rank {
                AccountRank::Invalid => "認証無効",
                AccountRank::Blocked(_) => "リセット待ち",
                _ if active => "稼働中",
                AccountRank::Available(..) => "残あり",
                AccountRank::Unobserved(_) => "未確認",
            };
            AccountListEntry {
                registration_index: index,
                rank,
                account,
                snapshot,
                threshold,
                status,
                availability,
            }
        })
        .collect();
    if let Some(sort) = sort {
        entries.sort_by(|left, right| {
            let left_ready = left.availability == AccountAvailability::Now;
            let right_ready = right.availability == AccountAvailability::Now;
            right_ready
                .cmp(&left_ready)
                .then_with(|| sort.compare_column(left, right))
        });
    } else {
        let start = cursor_index.or_else(|| {
            let name = config::anthropic_active_account()?;
            entries.iter().position(|entry| entry.account.name == name)
        });
        sort_by_use_order(&mut entries, start.unwrap_or(0));
    }
    let mut rows = vec![AccountColumn::ALL.map(|column| column.name().to_owned())];
    rows.extend(entries.into_iter().enumerate().map(|(index, entry)| {
        let AccountListEntry {
            account,
            snapshot,
            threshold,
            status,
            availability,
            ..
        } = entry;
        [
            format!("{}. {}", index + 1, account.name),
            format!("[{status}]"),
            account.priority.to_string(),
            format_account_availability(availability, &time_zone),
            format!(
                "{} (reset {})",
                format_window_usage(snapshot, "7d", now, threshold),
                format_window_reset_date(snapshot, "7d", &time_zone),
            ),
            format!(
                "{} (reset {})",
                format_window_usage(snapshot, "7d_oi", now, threshold),
                format_window_reset_date(snapshot, "7d_oi", &time_zone),
            ),
            format_account_added_date(account.added_at),
        ]
    }));
    // Terminal cell widths keep Japanese names and statuses aligned too.
    let widths: [usize; AccountColumn::ALL.len()] = std::array::from_fn(|column| {
        rows.iter()
            .map(|row| row[column].width())
            .max()
            .unwrap_or_default()
    });
    for row in rows {
        let line = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell}{}", " ".repeat(width - cell.width())))
            .collect::<Vec<_>>()
            .join("  ");
        println!("{}", line.trim_end());
    }
    Ok(())
}

fn sort_by_use_order(entries: &mut [AccountListEntry<'_>], mut cursor: usize) {
    // Stable sorting keeps registration order inside each group of equal ranks.
    entries.sort_by(|left, right| {
        right
            .rank
            .partial_cmp(&left.rank)
            .unwrap_or(Ordering::Equal)
    });
    for tied in entries.chunk_by_mut(|left, right| left.rank == right.rank) {
        if matches!(tied[0].rank, AccountRank::Invalid | AccountRank::Blocked(_)) {
            break;
        }
        // The relay scans from the last selection when it moves to another candidate.
        let pivot = tied.partition_point(|entry| entry.registration_index < cursor);
        tied.rotate_left(pivot);
        cursor = tied[tied.len() - 1].registration_index;
    }
}

async fn update_account_usage(accounts: Vec<accounts::StoredAnthropicAccount>) -> usize {
    let usage = UsageFiles::new(paths::state_dir().join("anthropic").join("accounts"));
    let mut pool = AccountPool::new(
        accounts.into_iter().map(PoolAccount::from).collect(),
        config::anthropic_switch_threshold(),
        None,
    );
    let base_url = config::anthropic_base_url();
    let mut probes = stream::iter(pool.observation_targets())
        .map(|selection| {
            let base_url = &base_url;
            async move {
                let response = probe_account(base_url, &selection.account.token).await;
                (selection, response)
            }
        })
        .buffer_unordered(USAGE_PROBE_CONCURRENCY);
    let mut updated = 0;
    let mut refreshes = Vec::new();
    while let Some((selection, response)) = probes.next().await {
        let name = &selection.account.name;
        let response = match response {
            Ok(response) => response,
            Err(err) => {
                eprintln!("Cannot update usage for {name}: {}", err.without_url());
                continue;
            }
        };
        let status = response.status();
        let observation = ratelimit::observe(response.headers());
        let has_usage = !observation.windows.is_empty();
        let refreshed =
            has_usage && (status.is_success() || status == StatusCode::TOO_MANY_REQUESTS);
        if !refreshed
            && status != StatusCode::UNAUTHORIZED
            && status != StatusCode::TOO_MANY_REQUESTS
        {
            eprintln!("Cannot update usage for {name}: HTTP {status}, no usable usage response");
            continue;
        }
        let previous = match usage.read(name) {
            Ok(previous) => previous,
            Err(err) => {
                eprintln!("Cannot load previous usage for {name}: {err:#}");
                None
            }
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        pool.observe(&selection, status, &observation, now);
        // An error may report only the unaffected weekly window. It cannot
        // confirm that an omitted, previously exhausted Fable window is gone.
        if (!status.is_success() || !has_usage)
            && let Some(previous) = &previous
        {
            pool.preserve_unobserved_windows(&selection, previous, now);
        }
        let mut snapshot = pool.usage_snapshot(&selection, now);
        for field in ["active", "selectionCursor"] {
            if let Some(value) = previous
                .as_ref()
                .and_then(|snapshot| snapshot[field].as_bool())
            {
                snapshot[field] = Value::Bool(value);
            } else {
                snapshot.as_object_mut().unwrap().remove(field);
            }
        }
        if let Err(err) = usage.save(name, &snapshot) {
            eprintln!("Cannot save usage for {name}: {err:#}");
            continue;
        }
        refreshes.push(snapshot);
        if refreshed {
            updated += 1;
        } else {
            eprintln!("Cannot update usage for {name}: HTTP {status}");
        }
    }
    if !refreshes.is_empty()
        && let Err(err) = usage.publish_refresh(&refreshes)
    {
        eprintln!("Cannot publish usage updates to the running proxy: {err:#}");
        return 0;
    }
    updated
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AccountAvailability {
    Now,
    ResetsAt(u64),
    Unknown,
    Invalid,
}

impl AccountAvailability {
    fn timestamp(self) -> Option<u64> {
        match self {
            Self::Now => Some(0),
            Self::ResetsAt(timestamp) => Some(timestamp),
            Self::Unknown | Self::Invalid => None,
        }
    }
}

fn account_list_state(
    snapshot: Option<&Value>,
    priority: accounts::AccountPriority,
    active: bool,
    now: u64,
    threshold: f64,
    same_threshold: bool,
) -> (AccountAvailability, AccountRank) {
    let Some(snapshot) = snapshot else {
        return (
            AccountAvailability::Unknown,
            AccountRank::Unobserved(priority),
        );
    };
    if snapshot["invalid"].as_bool() == Some(true) {
        return (AccountAvailability::Invalid, AccountRank::Invalid);
    }

    // A threshold edit recomputes quota blocks. Keep a known 429 deadline,
    // including the aggregate used by snapshots predating separate retry deadlines.
    let legacy_retry =
        snapshot.get("retryAfterUntilUnixSecs").is_none() && snapshot["lastResponseStatus"] == 429;
    let saved_block = snapshot["blockedUntilUnixSecs"]
        .as_u64()
        .filter(|_| same_threshold || legacy_retry);
    let mut blocked_until = saved_block.max(snapshot["retryAfterUntilUnixSecs"].as_u64());
    let windows = ratelimit::WATCHED_WINDOWS.map(|window| {
        let raw = &snapshot["windows"][window];
        let utilization = raw["utilization"]
            .as_f64()
            .filter(|v| v.is_finite() && *v >= 0.0)?;
        Some((raw, utilization, raw["resetAtUnixSecs"].as_u64()))
    });
    let mut has_quota_reset = false;
    let mut missing_quota_reset = false;
    for (raw, utilization, reset) in windows.into_iter().flatten() {
        if utilization < threshold {
            continue;
        }
        let Some(deadline) = saved_window_deadline(raw).or(saved_block) else {
            return (AccountAvailability::Unknown, AccountRank::Blocked(None));
        };
        blocked_until = blocked_until.max(Some(deadline));
        if deadline > now {
            has_quota_reset |= reset.is_some();
            missing_quota_reset |= reset.is_none();
        }
    }
    if let Some(until) = blocked_until.filter(|until| *until > now) {
        // Retry-After and the no-reset fallback rank blocked accounts even
        // when there is no upstream quota reset time to display.
        let availability = if has_quota_reset && !missing_quota_reset {
            AccountAvailability::ResetsAt(until)
        } else {
            AccountAvailability::Unknown
        };
        return (availability, AccountRank::Blocked(Some(Reverse(until))));
    }
    if same_threshold && blocked_until.is_none() && snapshot["eligible"] == false {
        return (AccountAvailability::Unknown, AccountRank::Blocked(None));
    }
    let rank = AccountRank::available(
        priority,
        now,
        threshold,
        windows.map(|w| w.map(|(_, used, reset)| (used, reset))),
    );
    let availability = if active || matches!(rank, AccountRank::Available(..)) {
        AccountAvailability::Now
    } else {
        AccountAvailability::Unknown
    };
    (availability, rank)
}

fn format_account_availability(availability: AccountAvailability, time_zone: &TimeZone) -> String {
    match availability {
        AccountAvailability::Now => "今すぐ".into(),
        AccountAvailability::ResetsAt(reset) => format_local_date(Some(reset), time_zone),
        AccountAvailability::Unknown => "不明".into(),
        AccountAvailability::Invalid => "要再認証".into(),
    }
}

fn format_window_usage(snapshot: Option<&Value>, window: &str, now: u64, threshold: f64) -> String {
    let Some(usage) = snapshot.map(|snapshot| &snapshot["windows"][window]) else {
        return "--".into();
    };
    let Some(utilization) = window_utilization(snapshot, window) else {
        return "--".into();
    };
    let percent = utilization * 100.0;
    // Preserve the reported precision so an available 97.99% is visibly below 98%.
    let decimals = utilization
        .to_string()
        .split_once('.')
        .map_or(1, |(_, digits)| digits.len().saturating_sub(2).max(1));
    let deadline = if utilization >= threshold {
        saved_window_deadline(usage)
    } else {
        usage["resetAtUnixSecs"].as_u64()
    };
    let stale = deadline.is_some_and(|reset| reset <= now);
    format!("{percent:.decimals$}%{}", if stale { "*" } else { "" })
}

fn window_utilization(snapshot: Option<&Value>, window: &str) -> Option<f64> {
    snapshot?["windows"][window]["utilization"]
        .as_f64()
        .filter(|value| *value >= 0.0 && (value * 100.0).is_finite())
}

fn format_window_reset_date(
    snapshot: Option<&Value>,
    window: &str,
    time_zone: &TimeZone,
) -> String {
    format_local_date(
        snapshot.and_then(|snapshot| snapshot["windows"][window]["resetAtUnixSecs"].as_u64()),
        time_zone,
    )
}

fn format_local_date(seconds: Option<u64>, time_zone: &TimeZone) -> String {
    let reset_at = seconds
        .and_then(|seconds| i64::try_from(seconds).ok())
        .and_then(|seconds| Timestamp::from_second(seconds).ok());
    match reset_at {
        Some(reset_at) => reset_at
            .to_zoned(time_zone.clone())
            .strftime("%Y/%m/%d %H:%M")
            .to_string(),
        None => "--".into(),
    }
}

/// Older proxies only record the selected account in the event log.
fn last_selected_account(
    path: &Path,
    accounts: &[accounts::StoredAnthropicAccount],
) -> Option<String> {
    crate::logging::flush();
    let file = File::open(path).ok()?;
    let mut active = None;
    for line in BufReader::new(file)
        .lines()
        .map_while(std::result::Result::ok)
    {
        if !line.contains("anthropic_account_selected")
            && !line.contains("anthropic_accounts_refresh_started")
        {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if record["service"].as_str() != Some("anthropic") {
            continue;
        }
        match record["msg"].as_str() {
            Some("anthropic_accounts_refresh_started") => {
                if record["fields"]["loadedAccountCount"]
                    .as_u64()
                    .is_none_or(|count| count as usize == accounts.len())
                {
                    active = None;
                }
            }
            Some("anthropic_account_selected") => {
                if let Some(name) = record["fields"]["account"].as_str()
                    && accounts.iter().any(|account| account.name == name)
                {
                    active = Some(name.to_owned());
                }
            }
            _ => {}
        }
    }
    active
}

fn format_account_added_date(added_at_unix_milliseconds: u64) -> String {
    let added_at_unix_seconds = (added_at_unix_milliseconds / 1000) as i64;
    let Ok(added_at) = time::OffsetDateTime::from_unix_timestamp(added_at_unix_seconds) else {
        return added_at_unix_milliseconds.to_string();
    };
    let Ok(date_format) = time::format_description::parse_borrowed::<2>("[year]-[month]-[day]")
    else {
        return added_at_unix_milliseconds.to_string();
    };
    added_at
        .format(&date_format)
        .unwrap_or_else(|_| added_at_unix_milliseconds.to_string())
}
