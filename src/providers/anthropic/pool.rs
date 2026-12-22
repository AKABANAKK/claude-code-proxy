//! Selection of the Claude account the Anthropic passthrough sends requests with.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::account_usage::{
    ObservedWindow, now_unix_micros, saved_retry_deadline, timestamp, window_revision,
};
use super::accounts::{AccountPriority, StoredAnthropicAccount};
use super::ratelimit::{RateLimitObservation, WATCHED_WINDOWS, WindowUsage};

const FIRST_ACCOUNT_INDEX: usize = 0;
/// How long an account stays out of rotation when the upstream gives no recovery time.
pub(super) const BLOCK_WITHOUT_RESET_HEADER_SECS: u64 = 15 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolAccount {
    pub name: String,
    pub token: String,
    pub priority: AccountPriority,
}

impl From<StoredAnthropicAccount> for PoolAccount {
    fn from(account: StoredAnthropicAccount) -> Self {
        Self {
            name: account.name,
            token: account.token,
            priority: account.priority,
        }
    }
}

/// Compare confirmation of capacity first, then priority and weekly usage.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd)]
pub(super) enum AccountRank {
    Invalid,
    Blocked(Option<Reverse<u64>>),
    Unobserved(AccountPriority),
    Available(AccountPriority, f64, Option<f64>),
}

impl AccountRank {
    /// Priority ranks replacements. Keep an unobserved account only while
    /// no eligible account has confirmed weekly capacity.
    pub(super) fn can_continue(self, best: Self) -> bool {
        matches!(
            (self, best),
            (Self::Available(..), Self::Available(..)) | (Self::Unobserved(_), Self::Unobserved(_))
        )
    }

    pub(super) fn available(
        priority: AccountPriority,
        now: u64,
        threshold: f64,
        windows: [Option<(f64, Option<u64>)>; 2],
    ) -> Self {
        let [weekly, fable] = windows.map(|window| {
            let (used, reset) = window?;
            (used < threshold && reset.is_none_or(|at| at > now)).then_some(used)
        });
        match (weekly, fable) {
            (Some(a), Some(b)) => Self::Available(priority, a.max(b), Some(a.min(b))),
            (Some(used), None) | (None, Some(used)) => Self::Available(priority, used, None),
            (None, None) => Self::Unobserved(priority),
        }
    }
}

#[derive(Debug)]
struct AccountState {
    account: PoolAccount,
    /// Unix time in seconds.
    blocked_until: Option<u64>,
    retry_until: Option<u64>,
    block_status_at_micros: Option<u64>,
    window_versions: BTreeMap<&'static str, u64>,
    invalid: bool,
    windows: BTreeMap<&'static str, ObservedWindow>,
    last_response_at: Option<u64>,
    last_response_at_micros: Option<u64>,
    last_response_status: Option<u16>,
}

impl AccountState {
    fn new(account: PoolAccount) -> Self {
        Self {
            account,
            blocked_until: None,
            retry_until: None,
            block_status_at_micros: None,
            window_versions: BTreeMap::new(),
            invalid: false,
            windows: BTreeMap::new(),
            last_response_at: None,
            last_response_at_micros: None,
            last_response_status: None,
        }
    }

    fn is_available(&self, now_unix_secs: u64) -> bool {
        if self.invalid {
            return false;
        }
        self.blocked_until
            .is_none_or(|blocked_until| blocked_until <= now_unix_secs)
    }

    fn block_retry_until(&mut self, until: u64) {
        self.retry_until = Some(self.retry_until.map_or(until, |old| old.max(until)));
    }

    fn recompute_block(&mut self, threshold: f64) {
        self.blocked_until = self.retry_until;
        for observed in self.windows.values() {
            if observed.usage.utilization >= threshold {
                let until = observed.usage.reset_at_unix_secs.unwrap_or_else(|| {
                    observed
                        .observed_at
                        .saturating_add(BLOCK_WITHOUT_RESET_HEADER_SECS)
                });
                self.blocked_until = Some(self.blocked_until.map_or(until, |old| old.max(until)));
            }
        }
    }

    fn usage_snapshot(
        &self,
        now: u64,
        threshold: f64,
        active: bool,
        selection_cursor: bool,
    ) -> Value {
        let windows: serde_json::Map<String, Value> = WATCHED_WINDOWS
            .into_iter()
            .map(|window| {
                let value = self
                    .windows
                    .get(window)
                    .map(|observed| observed.snapshot(now, threshold))
                    .unwrap_or(Value::Null);
                (window.to_string(), value)
            })
            .collect();
        json!({
            "account": self.account.name,
            "active": active,
            "selectionCursor": selection_cursor,
            "asOf": timestamp(now),
            "asOfUnixSecs": now,
            "lastResponseAt": self.last_response_at.and_then(timestamp),
            "lastResponseAtUnixMicros": self.last_response_at_micros,
            "blockStatusAtUnixMicros": self.block_status_at_micros,
            "retryAfterUntilUnixSecs": self.retry_until,
            "windowUpdatedAtUnixMicros": self.window_versions,
            "lastResponseStatus": self.last_response_status,
            "switchThreshold": threshold,
            "eligible": self.is_available(now),
            "invalid": self.invalid,
            "blockedUntil": self.blocked_until.and_then(timestamp),
            "blockedUntilUnixSecs": self.blocked_until,
            "windows": windows,
        })
    }
}

/// How the account chosen for a request relates to the account of the previous request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountUse {
    /// A dedicated availability check for this account.
    UsageProbe,
    /// No request has used an account since the pool was built.
    First,
    Switched {
        previous: String,
    },
    Continued,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    index: usize,
    pub account: PoolAccount,
    pub account_use: AccountUse,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BlockReason {
    Utilization {
        window: &'static str,
        utilization: f64,
    },
    TooManyRequests,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PoolEvent {
    Blocked {
        account: String,
        reason: BlockReason,
        until_unix_secs: u64,
    },
    /// The upstream rejected the account's token, so the account is never selected again.
    Invalidated { account: String },
}

#[derive(Debug)]
pub struct AccountPool {
    accounts: Vec<AccountState>,
    active: usize,
    last_used: Option<usize>,
    threshold: f64,
}

impl AccountPool {
    pub fn new(accounts: Vec<PoolAccount>, threshold: f64, initial_active: Option<&str>) -> Self {
        let active = initial_active
            .and_then(|name| accounts.iter().position(|account| account.name == name))
            .unwrap_or(FIRST_ACCOUNT_INDEX);
        Self {
            accounts: accounts.into_iter().map(AccountState::new).collect(),
            active,
            last_used: None,
            threshold: threshold.min(crate::config::DEFAULT_ANTHROPIC_SWITCH_THRESHOLD),
        }
    }

    /// Keep the current account while it has capacity. Rank replacements by
    /// priority, then by the least weekly allowance left.
    pub fn active(&mut self, now_unix_secs: u64) -> Option<PoolAccount> {
        self.active = self.next_account_index(now_unix_secs, &[])?;
        Some(self.accounts[self.active].account.clone())
    }

    /// Excludes accounts that have already rejected this request even if a block expires.
    pub fn select(&mut self, now_unix_secs: u64, tried_accounts: &[String]) -> Option<Selection> {
        self.active = self.next_account_index(now_unix_secs, tried_accounts)?;
        let account = self.accounts[self.active].account.clone();
        let account_use = self.account_use_of(self.active);
        self.last_used = Some(self.active);
        Some(Selection {
            index: self.active,
            account,
            account_use,
        })
    }

    /// Updates the selected account from the upstream answer to the request sent with it.
    pub fn observe(
        &mut self,
        selection: &Selection,
        status: StatusCode,
        observation: &RateLimitObservation,
        now_unix_secs: u64,
    ) -> Vec<PoolEvent> {
        let threshold = self.threshold;
        let account = &selection.account.name;
        let state = &mut self.accounts[selection.index];
        state.last_response_at = Some(now_unix_secs);
        let revision = now_unix_micros();
        state.last_response_at_micros = Some(revision);
        state.last_response_status = Some(status.as_u16());
        let watched = observation
            .windows
            .iter()
            .filter(|usage| WATCHED_WINDOWS.contains(&usage.window));
        for usage in watched.clone() {
            state.window_versions.insert(usage.window, revision);
            state.windows.insert(
                usage.window,
                ObservedWindow {
                    usage: usage.clone(),
                    observed_at: now_unix_secs,
                },
            );
        }
        if status == StatusCode::UNAUTHORIZED {
            state.invalid = true;
            state.block_status_at_micros = Some(revision);
            state.recompute_block(threshold);
            return vec![PoolEvent::Invalidated {
                account: account.clone(),
            }];
        }
        let mut events = Vec::new();
        for usage in watched {
            if usage.utilization >= threshold {
                let until_unix_secs = usage.reset_at_unix_secs.unwrap_or_else(|| {
                    now_unix_secs.saturating_add(BLOCK_WITHOUT_RESET_HEADER_SECS)
                });
                events.push(PoolEvent::Blocked {
                    account: account.clone(),
                    reason: BlockReason::Utilization {
                        window: usage.window,
                        utilization: usage.utilization,
                    },
                    until_unix_secs,
                });
            }
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            // A relay rejection excludes this account from the current request.
            // Only the dedicated account probe supplies a default retry deadline.
            let delay = observation.retry_after_secs.or_else(|| {
                (selection.account_use == AccountUse::UsageProbe)
                    .then_some(BLOCK_WITHOUT_RESET_HEADER_SECS)
            });
            if let Some(delay) = delay {
                let until_unix_secs = now_unix_secs.saturating_add(delay);
                state.block_retry_until(until_unix_secs);
                state.block_status_at_micros = Some(revision);
                events.push(PoolEvent::Blocked {
                    account: account.clone(),
                    reason: BlockReason::TooManyRequests,
                    until_unix_secs,
                });
            }
        }
        state.recompute_block(threshold);
        events
    }

    pub fn len(&self) -> usize {
        self.accounts.len()
    }

    /// Merge each quota window independently; an unrelated newer response must
    /// not discard a pending observation for another window.
    pub(super) fn apply_usage_refresh(&mut self, snapshot: &Value, _now: u64) -> bool {
        let Some(state) = self
            .accounts
            .iter_mut()
            .find(|state| snapshot["account"].as_str() == Some(state.account.name.as_str()))
        else {
            return false;
        };
        let Some(revision) = snapshot["lastResponseAtUnixMicros"].as_u64() else {
            return false;
        };
        let Some(status) = snapshot["lastResponseStatus"]
            .as_u64()
            .and_then(|n| u16::try_from(n).ok())
            .and_then(|n| StatusCode::from_u16(n).ok())
        else {
            return false;
        };
        if !status.is_success()
            && status != StatusCode::TOO_MANY_REQUESTS
            && status != StatusCode::UNAUTHORIZED
        {
            return false;
        }
        let mut changes = Vec::new();
        let mut has_usage = false;
        for window in WATCHED_WINDOWS {
            let raw = &snapshot["windows"][window];
            let observed = if raw.is_null() {
                None
            } else {
                let Some(utilization) = raw["utilization"]
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                else {
                    return false;
                };
                let Some(observed_at) = raw["observedAtUnixSecs"].as_u64() else {
                    return false;
                };
                has_usage = true;
                Some(ObservedWindow {
                    usage: WindowUsage {
                        window,
                        utilization,
                        reset_at_unix_secs: raw["resetAtUnixSecs"].as_u64(),
                    },
                    observed_at,
                })
            };
            changes.push((window, window_revision(snapshot, window), observed));
        }
        if status.is_success() && !has_usage {
            return false;
        }
        let mut changed = false;
        for (window, version, observed) in changes {
            if version <= state.window_versions.get(window).copied().unwrap_or(0) {
                continue;
            }
            state.window_versions.insert(window, version);
            if let Some(observed) = observed {
                state.windows.insert(window, observed);
            } else {
                state.windows.remove(window);
            }
            changed = true;
        }
        if state
            .block_status_at_micros
            .is_none_or(|last| revision > last)
        {
            state.invalid = status == StatusCode::UNAUTHORIZED;
            state.retry_until = if status == StatusCode::TOO_MANY_REQUESTS {
                saved_retry_deadline(snapshot).or(state.retry_until)
            } else {
                None
            };
            state.block_status_at_micros = Some(revision);
            changed = true;
        }
        if state
            .last_response_at_micros
            .is_none_or(|last| revision > last)
        {
            state.last_response_at = Some(revision / 1_000_000);
            state.last_response_at_micros = Some(revision);
            state.last_response_status = Some(status.as_u16());
            changed = true;
        }
        state.recompute_block(self.threshold);
        changed
    }

    pub(super) fn update_priorities(&mut self, registered: &[StoredAnthropicAccount]) {
        for state in &mut self.accounts {
            if let Some(account) = registered.iter().find(|entry| {
                entry.name == state.account.name && entry.token == state.account.token
            }) {
                state.account.priority = account.priority;
            }
        }
    }

    pub(super) fn update_threshold(&mut self, threshold: f64) -> bool {
        let threshold = threshold.min(crate::config::DEFAULT_ANTHROPIC_SWITCH_THRESHOLD);
        if self.threshold == threshold {
            return false;
        }
        self.threshold = threshold;
        for state in &mut self.accounts {
            state.recompute_block(threshold);
        }
        true
    }

    pub fn is_empty(&self) -> bool {
        self.accounts.is_empty()
    }

    pub fn threshold(&self) -> f64 {
        self.threshold
    }

    pub(super) fn accounts(&self) -> impl Iterator<Item = &PoolAccount> {
        self.accounts.iter().map(|state| &state.account)
    }

    /// Observe every registered account without changing the active account or
    /// recording a user-request selection.
    pub(super) fn observation_targets(&self) -> Vec<Selection> {
        self.accounts
            .iter()
            .enumerate()
            .map(|(index, state)| Selection {
                index,
                account: state.account.clone(),
                account_use: AccountUse::UsageProbe,
            })
            .collect()
    }

    pub(super) fn usage_snapshots(&self, now: u64) -> impl Iterator<Item = (&str, Value)> {
        self.accounts.iter().enumerate().map(move |(index, state)| {
            (
                state.account.name.as_str(),
                state.usage_snapshot(
                    now,
                    self.threshold,
                    self.last_used == Some(index),
                    self.active == index,
                ),
            )
        })
    }

    pub(super) fn usage_snapshot(&self, selection: &Selection, now: u64) -> Value {
        self.accounts[selection.index].usage_snapshot(
            now,
            self.threshold,
            self.last_used == Some(selection.index),
            self.active == selection.index,
        )
    }

    /// A failed or rate-limited refresh may omit a window. Keep its last observation without
    /// treating an elapsed reset as confirmation of a new allowance.
    pub(super) fn preserve_unobserved_windows(
        &mut self,
        selection: &Selection,
        previous: &Value,
        now: u64,
    ) {
        let state = &mut self.accounts[selection.index];
        if let Some(until) = saved_retry_deadline(previous).filter(|until| *until > now) {
            state.block_retry_until(until);
        }
        if let Some(revision) = previous["blockStatusAtUnixMicros"]
            .as_u64()
            .or_else(|| previous["lastResponseAtUnixMicros"].as_u64())
        {
            state.block_status_at_micros = Some(
                state
                    .block_status_at_micros
                    .map_or(revision, |old| old.max(revision)),
            );
        }
        for window in WATCHED_WINDOWS {
            if state.windows.contains_key(window) {
                continue;
            }
            let usage = &previous["windows"][window];
            let Some(utilization) = usage["utilization"]
                .as_f64()
                .filter(|value| value.is_finite() && *value >= 0.0)
            else {
                continue;
            };
            let Some(observed_at) = usage["observedAtUnixSecs"].as_u64() else {
                continue;
            };
            let reset_at_unix_secs = usage["resetAtUnixSecs"].as_u64();
            if utilization >= self.threshold && reset_at_unix_secs.is_none() {
                state.block_retry_until(
                    previous["blockedUntilUnixSecs"]
                        .as_u64()
                        .filter(|until| *until > now)
                        .unwrap_or_else(|| now.saturating_add(BLOCK_WITHOUT_RESET_HEADER_SECS)),
                );
            }
            state
                .window_versions
                .insert(window, window_revision(previous, window));
            state.windows.insert(
                window,
                ObservedWindow {
                    usage: WindowUsage {
                        window,
                        utilization,
                        reset_at_unix_secs,
                    },
                    observed_at,
                },
            );
        }
        state.recompute_block(self.threshold);
    }

    pub(super) fn count_fields(&self, now: u64) -> serde_json::Map<String, Value> {
        let eligible = self
            .accounts
            .iter()
            .filter(|state| state.is_available(now))
            .count();
        let invalid = self.accounts.iter().filter(|state| state.invalid).count();
        serde_json::Map::from_iter([
            ("loadedAccountCount".into(), json!(self.len())),
            ("eligibleAccountCount".into(), json!(eligible)),
            (
                "blockedAccountCount".into(),
                json!(self.len() - eligible - invalid),
            ),
            ("invalidAccountCount".into(), json!(invalid)),
            (
                "allAccountsUnavailable".into(),
                json!(!self.is_empty() && eligible == 0),
            ),
        ])
    }

    fn next_account_index(&self, now: u64, tried_accounts: &[String]) -> Option<usize> {
        let mut best = None;
        let mut current = None;
        for offset in 0..self.accounts.len() {
            let index = (self.active + offset) % self.accounts.len();
            let state = &self.accounts[index];
            if !state.is_available(now) || tried_accounts.contains(&state.account.name) {
                continue;
            }
            // A strict comparison keeps the first equal candidate in circular order.
            let rank = AccountRank::available(
                state.account.priority,
                now,
                self.threshold,
                WATCHED_WINDOWS.map(|window| {
                    state.windows.get(window).map(|observed| {
                        (
                            observed.usage.utilization,
                            observed.usage.reset_at_unix_secs,
                        )
                    })
                }),
            );
            // The startup cursor only breaks ties. After the first request,
            // active() can advance the cursor before the next request is sent.
            if index == self.active && self.last_used.is_some() {
                current = Some((index, rank));
            }
            if best.is_none_or(|(_, best_rank)| rank > best_rank) {
                best = Some((index, rank));
            }
        }
        let (best_index, best_rank) = best?;
        if let Some((index, rank)) = current
            && rank.can_continue(best_rank)
        {
            return Some(index);
        }
        Some(best_index)
    }

    pub(super) fn next_recovery(&self, now: u64) -> Option<u64> {
        self.accounts
            .iter()
            .filter(|state| !state.invalid)
            .filter_map(|state| state.blocked_until)
            .filter(|until| *until > now)
            .min()
    }

    fn account_use_of(&self, index: usize) -> AccountUse {
        let Some(last_used) = self.last_used else {
            return AccountUse::First;
        };
        if last_used == index {
            return AccountUse::Continued;
        }
        AccountUse::Switched {
            previous: self.accounts[last_used].account.name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::anthropic::ratelimit::{FABLE_WEEKLY_WINDOW, WEEKLY_WINDOW, WindowUsage};

    const THRESHOLD: f64 = 0.95;
    const BELOW_THRESHOLD: f64 = 0.94;
    const NOW_UNIX_SECS: u64 = 1_700_000_000;
    const EARLY_RECOVERY_UNIX_SECS: u64 = NOW_UNIX_SECS + 60;
    const MIDDLE_RECOVERY_UNIX_SECS: u64 = NOW_UNIX_SECS + 120;
    const LATE_RECOVERY_UNIX_SECS: u64 = NOW_UNIX_SECS + 180;
    const RETRY_AFTER_SECS: u64 = 30;

    fn account(name: &str) -> PoolAccount {
        PoolAccount {
            priority: Default::default(),
            name: name.to_string(),
            token: format!("sk-ant-oat-{name}"),
        }
    }

    fn pool_of(names: &[&str], initial_active: Option<&str>) -> AccountPool {
        let accounts = names.iter().map(|name| account(name)).collect();
        AccountPool::new(accounts, THRESHOLD, initial_active)
    }

    fn active_name(pool: &mut AccountPool, now_unix_secs: u64) -> Option<String> {
        pool.active(now_unix_secs).map(|account| account.name)
    }

    fn usage(
        window: &'static str,
        utilization: f64,
        reset_at_unix_secs: Option<u64>,
    ) -> RateLimitObservation {
        RateLimitObservation {
            windows: vec![WindowUsage {
                window,
                utilization,
                reset_at_unix_secs,
            }],
            retry_after_secs: None,
        }
    }

    /// Sends one request with the account the pool selects and feeds the answer back.
    fn answer(
        pool: &mut AccountPool,
        status: StatusCode,
        observation: &RateLimitObservation,
    ) -> Vec<PoolEvent> {
        let selection = pool
            .select(NOW_UNIX_SECS, &[])
            .expect("pool selects an account");
        pool.observe(&selection, status, observation, NOW_UNIX_SECS)
    }

    #[test]
    fn explicit_refresh_releases_old_blocks_and_clears_confirmed_absent_windows() {
        let mut running = pool_of(&["first", "second"], None);
        let selection = running.select(NOW_UNIX_SECS, &[]).unwrap();
        running.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        running.observe(
            &selection,
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, 1.0, Some(MIDDLE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        assert_eq!(
            active_name(&mut running, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );

        let mut refreshed = pool_of(&["first"], None);
        let selected = refreshed.select(NOW_UNIX_SECS, &[]).unwrap();
        refreshed.observe(
            &selected,
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, 0.23, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        let snapshot = refreshed.usage_snapshot(&selected, NOW_UNIX_SECS);
        assert!(running.apply_usage_refresh(&snapshot, NOW_UNIX_SECS));
        let restored = running.usage_snapshot(&selection, NOW_UNIX_SECS);
        assert_eq!(restored["eligible"], true);
        assert_eq!(restored["windows"]["7d"]["utilization"], 0.23);
        assert!(restored["windows"]["7d_oi"].is_null());
        // The refreshed account has a known allowance, while second is unobserved.
        assert_eq!(
            active_name(&mut running, NOW_UNIX_SECS).as_deref(),
            Some("first")
        );
        assert_eq!(
            running
                .select(NOW_UNIX_SECS, &["second".into()])
                .unwrap()
                .account
                .name,
            "first"
        );
    }

    #[test]
    fn healthy_fable_account_remains_selectable_after_a_rate_limit() {
        let mut pool = pool_of(&["first", "second"], None);
        let first = pool.observation_targets()[0].clone();
        let second = pool.observation_targets()[1].clone();
        pool.observe(
            &first,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        pool.observe(
            &second,
            StatusCode::TOO_MANY_REQUESTS,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(EARLY_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        // A later successful response explicitly confirms allowance on first.
        pool.observe(
            &first,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.26, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS + 1,
        );
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS + 1)["windows"]["7d_oi"]["utilization"],
            0.26
        );
        let next = pool.select(NOW_UNIX_SECS + 1, &["second".into()]);
        assert_eq!(
            next.map(|s| s.account.name),
            Some("first".into()),
            "a healthy first account must remain selectable after second returns 429"
        );
    }

    #[test]
    fn weekly_only_response_does_not_discard_a_pending_fable_refresh() {
        let mut running = pool_of(&["first", "second"], None);
        let first = running.observation_targets()[0].clone();
        running.observe(
            &first,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        running.accounts[0].last_response_at_micros = Some(1_000_001);
        let mut cli = pool_of(&["first"], None);
        let selected = cli.observation_targets()[0].clone();
        cli.observe(
            &selected,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.26, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS + 1,
        );
        let mut refreshed = cli.usage_snapshot(&selected, NOW_UNIX_SECS + 1);
        refreshed["lastResponseAtUnixMicros"] = json!(1_000_002);
        // Before importing it, a later response updates 7d only, not Fable.
        running.observe(
            &first,
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, 0.23, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS + 2,
        );
        running.accounts[0].last_response_at_micros = Some(1_000_003);
        running.apply_usage_refresh(&refreshed, NOW_UNIX_SECS + 2);
        assert_eq!(
            running.usage_snapshot(&first, NOW_UNIX_SECS + 2)["windows"]["7d_oi"]["utilization"],
            0.26,
            "a weekly-only observation must not discard the newer Fable observation"
        );
    }

    #[test]
    fn failed_startup_keeps_saved_retry_deadline_without_windows() {
        let mut pool = pool_of(&["first", "second"], None);
        let first = pool.observation_targets()[0].clone();
        let previous = json!({"account":"first","lastResponseStatus":429,"eligible":false,
            "blockedUntilUnixSecs":LATE_RECOVERY_UNIX_SECS,"windows":{}});
        pool.preserve_unobserved_windows(&first, &previous, NOW_UNIX_SECS);
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS)["eligible"],
            false,
            "a failed startup probe must not erase an unexpired retry deadline"
        );
    }

    #[test]
    fn changed_threshold_recomputes_usage_but_keeps_retry_after() {
        let mut pool = pool_of(&["first", "second"], None);
        let first = pool.observation_targets()[0].clone();
        pool.observe(
            &first,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.96, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS)["eligible"],
            false
        );
        assert!(pool.update_threshold(0.98));
        assert_eq!(pool.usage_snapshot(&first, NOW_UNIX_SECS)["eligible"], true);
        pool.observe(
            &first,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation {
                retry_after_secs: Some(RETRY_AFTER_SECS),
                ..Default::default()
            },
            NOW_UNIX_SECS,
        );
        assert!(!pool.update_threshold(0.99));
        assert_eq!(pool.threshold(), 0.98);
        assert!(pool.update_threshold(0.97));
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS)["eligible"],
            false
        );
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS)["retryAfterUntilUnixSecs"],
            NOW_UNIX_SECS + RETRY_AFTER_SECS
        );
    }

    #[test]
    fn explicit_refresh_cannot_replay_over_a_newer_upstream_rejection() {
        let mut refreshed = pool_of(&["first"], None);
        let selection = refreshed.select(NOW_UNIX_SECS, &[]).unwrap();
        refreshed.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.26, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        let snapshot = refreshed.usage_snapshot(&selection, NOW_UNIX_SECS);
        let mut running = pool_of(&["first", "second"], None);
        assert!(running.apply_usage_refresh(&snapshot, NOW_UNIX_SECS));
        let selection = running.select(NOW_UNIX_SECS, &[]).unwrap();
        running.observe(
            &selection,
            StatusCode::TOO_MANY_REQUESTS,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        assert!(!running.apply_usage_refresh(&snapshot, NOW_UNIX_SECS));
        assert_eq!(
            active_name(&mut running, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
        assert_eq!(
            running.usage_snapshot(&selection, NOW_UNIX_SECS)["windows"]["7d_oi"]["utilization"],
            1.0
        );
    }

    #[test]
    fn failed_or_empty_explicit_refresh_cannot_release_a_known_limit() {
        let mut running = pool_of(&["first", "second"], None);
        let selection = running.select(NOW_UNIX_SECS, &[]).unwrap();
        running.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        let mut refreshed = pool_of(&["first"], None);
        let selected = refreshed.select(NOW_UNIX_SECS, &[]).unwrap();
        refreshed.observe(
            &selected,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.26, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        let snapshot = refreshed.usage_snapshot(&selected, NOW_UNIX_SECS);
        for invalid in [
            {
                let mut s = snapshot.clone();
                s["lastResponseStatus"] = json!(503);
                s
            },
            {
                let mut s = snapshot.clone();
                s["windows"] = json!({});
                s
            },
            {
                let mut s = snapshot.clone();
                s["lastResponseAtUnixMicros"] = Value::Null;
                s
            },
        ] {
            assert!(!running.apply_usage_refresh(&invalid, NOW_UNIX_SECS));
            assert_eq!(
                running.usage_snapshot(&selection, NOW_UNIX_SECS)["eligible"],
                false
            );
        }
    }

    #[test]
    fn selection_prefers_higher_priority_then_lower_remaining_allowance() {
        let accounts = [
            ("primary", 80),
            ("peer", 80),
            ("reserve", 20),
            ("invalid", 100),
        ]
        .into_iter()
        .map(|(name, priority)| PoolAccount {
            priority: AccountPriority::try_from(priority).unwrap(),
            ..account(name)
        })
        .collect();
        let mut pool = AccountPool::new(accounts, THRESHOLD, Some("reserve"));
        let targets = pool.observation_targets();
        for (index, window, utilization) in [
            (0, WEEKLY_WINDOW, 0.10),
            (0, FABLE_WEEKLY_WINDOW, 0.80),
            (1, WEEKLY_WINDOW, 0.40),
            (2, FABLE_WEEKLY_WINDOW, 0.94),
        ] {
            pool.observe(
                &targets[index],
                StatusCode::OK,
                &usage(window, utilization, Some(LATE_RECOVERY_UNIX_SECS)),
                NOW_UNIX_SECS,
            );
        }
        pool.observe(
            &targets[3],
            StatusCode::UNAUTHORIZED,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS,
        );
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
            "primary"
        );

        pool.observe(
            &targets[1],
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, 0.90, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
            "primary",
            "a peer's increased usage must not interrupt the current account"
        );
        for (target, next) in [(&targets[0], "peer"), (&targets[1], "reserve")] {
            pool.observe(
                target,
                StatusCode::OK,
                &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(EARLY_RECOVERY_UNIX_SECS)),
                NOW_UNIX_SECS,
            );
            assert_eq!(pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name, next);
        }
        assert_eq!(
            pool.select(EARLY_RECOVERY_UNIX_SECS, &[])
                .unwrap()
                .account
                .name,
            "reserve"
        );
        assert_eq!(
            pool.select(EARLY_RECOVERY_UNIX_SECS, &["reserve".into()])
                .unwrap()
                .account
                .name,
            "peer"
        );
    }

    #[test]
    fn keeps_using_the_selected_account_until_either_weekly_window_reaches_98_percent() {
        for window in WATCHED_WINDOWS {
            let mut pool = AccountPool::new(
                vec![account("spare"), account("current"), account("next")],
                crate::config::DEFAULT_ANTHROPIC_SWITCH_THRESHOLD,
                Some("spare"),
            );
            let targets = pool.observation_targets();
            for (target, used) in targets.iter().zip([0.5, 0.8, 0.7]) {
                pool.observe(
                    target,
                    StatusCode::OK,
                    &usage(window, used, Some(LATE_RECOVERY_UNIX_SECS)),
                    NOW_UNIX_SECS,
                );
            }
            let first = pool.select(NOW_UNIX_SECS, &[]).unwrap();
            assert_eq!(first.account.name, "current");

            // Another session has consumed more of the next account's allowance.
            pool.observe(
                &targets[2],
                StatusCode::OK,
                &usage(window, 0.97999, Some(LATE_RECOVERY_UNIX_SECS)),
                NOW_UNIX_SECS,
            );
            for (used, expected) in [(0.9799, "current"), (0.98, "next")] {
                pool.observe(
                    &first,
                    StatusCode::OK,
                    &usage(window, used, Some(LATE_RECOVERY_UNIX_SECS)),
                    NOW_UNIX_SECS,
                );
                assert_eq!(
                    pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
                    expected
                );
            }
        }
    }

    #[test]
    fn expired_remaining_is_unknown_and_equal_ranks_keep_circular_order() {
        let mut pool = pool_of(&["first", "second", "third"], Some("third"));
        let targets = pool.observation_targets();
        for target in &targets {
            pool.observe(
                target,
                StatusCode::OK,
                &usage(WEEKLY_WINDOW, 0.20, Some(EARLY_RECOVERY_UNIX_SECS)),
                NOW_UNIX_SECS,
            );
        }
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
            "third"
        );
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &["third".into()])
                .unwrap()
                .account
                .name,
            "first"
        );
        pool.observe(
            &targets[1],
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.90, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        // At the weekly reset, second is the only account with a current observation.
        assert_eq!(
            pool.select(EARLY_RECOVERY_UNIX_SECS, &[])
                .unwrap()
                .account
                .name,
            "second"
        );
        assert_eq!(
            pool.select(LATE_RECOVERY_UNIX_SECS, &[])
                .unwrap()
                .account
                .name,
            "second"
        );
    }

    #[test]
    fn priority_edits_preserve_in_flight_selection_and_credential_identity() {
        let mut pool = pool_of(&["first", "second"], None);
        let in_flight = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        let mut registered = vec![
            StoredAnthropicAccount {
                name: "second".into(),
                token: "sk-ant-oat-second".into(),
                added_at: 0,
                priority: 20.try_into().unwrap(),
            },
            StoredAnthropicAccount {
                name: "first".into(),
                token: "different-token".into(),
                added_at: 0,
                priority: 100.try_into().unwrap(),
            },
        ];
        pool.update_priorities(&registered);
        let continued = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        assert_eq!(continued.account, in_flight.account);
        assert_eq!(continued.account_use, AccountUse::Continued);
        let next = pool.select(NOW_UNIX_SECS, &["first".into()]).unwrap();
        assert_eq!(next.account.name, "second");
        assert_eq!(next.account.priority, registered[0].priority);
        pool.observe(
            &in_flight,
            StatusCode::UNAUTHORIZED,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS,
        );
        assert_eq!(
            pool.usage_snapshot(&in_flight, NOW_UNIX_SECS)["invalid"],
            true
        );
        assert_eq!(pool.usage_snapshot(&next, NOW_UNIX_SECS)["active"], true);
        registered[1].token = in_flight.account.token.clone();
        pool.update_priorities(&registered);
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
            "second"
        );
    }

    #[test]
    fn returns_first_account_by_default() {
        let mut pool = pool_of(&["first", "second"], None);

        assert_eq!(pool.active(NOW_UNIX_SECS), Some(account("first")));
    }

    #[test]
    fn starts_at_initial_active_account() {
        let mut pool = pool_of(&["first", "second"], Some("second"));

        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn unknown_initial_active_starts_at_first_account() {
        let mut pool = pool_of(&["first", "second"], Some("missing"));

        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn empty_pool_returns_none() {
        let mut pool = pool_of(&[], None);

        assert!(pool.is_empty());
        assert_eq!(pool.active(NOW_UNIX_SECS), None);
    }

    #[test]
    fn usage_at_threshold_moves_to_next_account_and_stays() {
        let mut pool = pool_of(&["first", "second", "third"], None);

        let events = answer(
            &mut pool,
            StatusCode::OK,
            &usage(
                FABLE_WEEKLY_WINDOW,
                THRESHOLD,
                Some(EARLY_RECOVERY_UNIX_SECS),
            ),
        );

        assert_eq!(
            events,
            vec![PoolEvent::Blocked {
                account: "first".to_string(),
                reason: BlockReason::Utilization {
                    window: FABLE_WEEKLY_WINDOW,
                    utilization: THRESHOLD,
                },
                until_unix_secs: EARLY_RECOVERY_UNIX_SECS,
            }]
        );
        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
        assert_eq!(
            active_name(&mut pool, EARLY_RECOVERY_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn usage_below_threshold_keeps_account() {
        let mut pool = pool_of(&["first", "second"], None);

        let events = answer(
            &mut pool,
            StatusCode::OK,
            &usage(
                WEEKLY_WINDOW,
                BELOW_THRESHOLD,
                Some(LATE_RECOVERY_UNIX_SECS),
            ),
        );

        assert!(events.is_empty());
        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn every_present_window_can_limit_accounts_with_different_allowances() {
        for mask in 1..(1 << WATCHED_WINDOWS.len()) {
            let present: Vec<_> = WATCHED_WINDOWS
                .into_iter()
                .enumerate()
                .filter_map(|(index, window)| (mask & (1 << index) != 0).then_some(window))
                .collect();
            for exhausted_window in std::iter::once(None).chain(present.iter().copied().map(Some)) {
                let mut pool = pool_of(&["first", "second"], None);
                let selection = pool.select(NOW_UNIX_SECS, &[]).unwrap();
                let observation = RateLimitObservation {
                    windows: present
                        .iter()
                        .map(|&window| WindowUsage {
                            window,
                            utilization: if Some(window) == exhausted_window {
                                THRESHOLD
                            } else {
                                0.1
                            },
                            reset_at_unix_secs: Some(LATE_RECOVERY_UNIX_SECS),
                        })
                        .collect(),
                    retry_after_secs: None,
                };
                let events = pool.observe(&selection, StatusCode::OK, &observation, NOW_UNIX_SECS);
                let snapshot = pool.usage_snapshot(&selection, NOW_UNIX_SECS);
                for window in WATCHED_WINDOWS {
                    assert_eq!(
                        snapshot["windows"][window].is_null(),
                        !present.contains(&window)
                    );
                }
                if let Some(window) = exhausted_window {
                    assert_eq!(
                        events,
                        vec![PoolEvent::Blocked {
                            account: "first".into(),
                            reason: BlockReason::Utilization {
                                window,
                                utilization: THRESHOLD
                            },
                            until_unix_secs: LATE_RECOVERY_UNIX_SECS,
                        }]
                    );
                    assert_eq!(snapshot["eligible"], false);
                    assert_eq!(
                        active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
                        Some("second")
                    );
                } else {
                    assert!(events.is_empty());
                    assert_eq!(snapshot["eligible"], true);
                    assert_eq!(
                        active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
                        Some("first")
                    );
                }
            }
        }
    }

    #[test]
    fn fable_weekly_usage_counts_toward_threshold() {
        let mut pool = pool_of(&["first", "second"], None);

        answer(
            &mut pool,
            StatusCode::OK,
            &usage(
                FABLE_WEEKLY_WINDOW,
                THRESHOLD,
                Some(LATE_RECOVERY_UNIX_SECS),
            ),
        );

        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn exhausted_usage_without_reset_becomes_unobserved_after_the_default_wait() {
        let mut pool = pool_of(&["first", "second"], None);

        let events = answer(
            &mut pool,
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, THRESHOLD, None),
        );

        assert_eq!(
            events,
            vec![PoolEvent::Blocked {
                account: "first".to_string(),
                reason: BlockReason::Utilization {
                    window: WEEKLY_WINDOW,
                    utilization: THRESHOLD,
                },
                until_unix_secs: NOW_UNIX_SECS + BLOCK_WITHOUT_RESET_HEADER_SECS,
            }]
        );
        let targets = pool.observation_targets();
        pool.observe(
            &targets[1],
            StatusCode::OK,
            &usage(WEEKLY_WINDOW, 0.20, None),
            NOW_UNIX_SECS,
        );
        let after_wait = NOW_UNIX_SECS + BLOCK_WITHOUT_RESET_HEADER_SECS;
        assert_eq!(
            active_name(&mut pool, after_wait).as_deref(),
            Some("second")
        );
        assert_eq!(
            pool.select(after_wait, &["second".into()])
                .unwrap()
                .account
                .name,
            "first"
        );
    }

    #[test]
    fn too_many_requests_blocks_for_retry_after() {
        let mut pool = pool_of(&["first", "second"], None);
        let observation = RateLimitObservation {
            retry_after_secs: Some(RETRY_AFTER_SECS),
            ..Default::default()
        };

        let events = answer(&mut pool, StatusCode::TOO_MANY_REQUESTS, &observation);

        assert_eq!(
            events,
            vec![PoolEvent::Blocked {
                account: "first".to_string(),
                reason: BlockReason::TooManyRequests,
                until_unix_secs: NOW_UNIX_SECS + RETRY_AFTER_SECS,
            }]
        );
        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn rate_limited_account_probe_without_retry_after_blocks_for_default_period() {
        let mut pool = pool_of(&["first", "second"], None);
        let target = pool.observation_targets().remove(0);
        let events = pool.observe(
            &target,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS,
        );

        assert_eq!(
            events,
            vec![PoolEvent::Blocked {
                account: "first".to_string(),
                reason: BlockReason::TooManyRequests,
                until_unix_secs: NOW_UNIX_SECS + BLOCK_WITHOUT_RESET_HEADER_SECS,
            }]
        );
    }

    #[test]
    fn relay_429_snapshot_does_not_create_a_retry_deadline_on_reload() {
        let mut pool = pool_of(&["first"], None);
        let selection = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        let events = pool.observe(
            &selection,
            StatusCode::TOO_MANY_REQUESTS,
            &usage(WEEKLY_WINDOW, 0.25, Some(LATE_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        assert!(events.is_empty());
        let snapshot = pool.usage_snapshot(&selection, NOW_UNIX_SECS);
        assert_eq!(snapshot["lastResponseStatus"], 429);
        assert_eq!(snapshot["eligible"], true);
        assert!(snapshot["retryAfterUntilUnixSecs"].is_null());

        let mut imported = pool_of(&["first"], None);
        assert!(imported.apply_usage_refresh(&snapshot, NOW_UNIX_SECS));
        assert!(imported.active(NOW_UNIX_SECS).is_some());

        let mut legacy = snapshot;
        legacy
            .as_object_mut()
            .unwrap()
            .remove("retryAfterUntilUnixSecs");
        legacy["blockedUntilUnixSecs"] = json!(NOW_UNIX_SECS + RETRY_AFTER_SECS);
        let mut imported = pool_of(&["first"], None);
        assert!(imported.apply_usage_refresh(&legacy, NOW_UNIX_SECS));
        assert_eq!(
            imported.next_recovery(NOW_UNIX_SECS),
            Some(NOW_UNIX_SECS + RETRY_AFTER_SECS)
        );
    }

    #[test]
    fn unauthorized_account_is_never_selected_again() {
        let mut pool = pool_of(&["first", "second"], None);

        let events = answer(
            &mut pool,
            StatusCode::UNAUTHORIZED,
            &RateLimitObservation::default(),
        );

        assert_eq!(
            events,
            vec![PoolEvent::Invalidated {
                account: "first".to_string(),
            }]
        );
        assert_eq!(
            active_name(&mut pool, LATE_RECOVERY_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn blocked_last_account_wraps_to_first() {
        let mut pool = pool_of(&["first", "second", "third"], Some("third"));

        answer(
            &mut pool,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation {
                retry_after_secs: Some(RETRY_AFTER_SECS),
                ..Default::default()
            },
        );

        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn all_blocked_waits_until_the_earliest_recovery() {
        let mut pool = pool_of(&["first", "second", "third"], None);
        for recovery_unix_secs in [
            LATE_RECOVERY_UNIX_SECS,
            EARLY_RECOVERY_UNIX_SECS,
            MIDDLE_RECOVERY_UNIX_SECS,
        ] {
            answer(
                &mut pool,
                StatusCode::OK,
                &usage(FABLE_WEEKLY_WINDOW, THRESHOLD, Some(recovery_unix_secs)),
            );
        }

        assert_eq!(pool.select(NOW_UNIX_SECS, &[]), None);
        assert_eq!(
            pool.next_recovery(NOW_UNIX_SECS),
            Some(EARLY_RECOVERY_UNIX_SECS)
        );
        assert_eq!(
            active_name(&mut pool, EARLY_RECOVERY_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn all_invalid_returns_no_account() {
        let mut pool = pool_of(&["first", "second"], Some("second"));
        for _ in 0..2 {
            answer(
                &mut pool,
                StatusCode::UNAUTHORIZED,
                &RateLimitObservation::default(),
            );
        }

        assert_eq!(pool.active(NOW_UNIX_SECS), None);
        assert_eq!(pool.select(LATE_RECOVERY_UNIX_SECS, &[]), None);
    }

    #[test]
    fn select_reports_first_use_switch_and_continuation() {
        let mut pool = pool_of(&["first", "second"], None);

        let first_use = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        let continued = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        pool.observe(
            &continued,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS,
        );
        let switched = pool
            .select(NOW_UNIX_SECS, &[continued.account.name])
            .unwrap();

        assert_eq!(first_use.account_use, AccountUse::First);
        assert_eq!(continued.account_use, AccountUse::Continued);
        assert_eq!(
            switched.account_use,
            AccountUse::Switched {
                previous: "first".to_string(),
            }
        );
        assert_eq!(switched.account.name, "second");
    }

    #[test]
    fn select_skips_tried_accounts_even_after_their_block_expires() {
        let mut pool = pool_of(&["first", "second"], None);

        answer(
            &mut pool,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation {
                retry_after_secs: Some(0),
                ..Default::default()
            },
        );

        let next = pool.select(NOW_UNIX_SECS, &["first".to_string()]).unwrap();

        assert_eq!(next.account.name, "second");
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &["first".to_string(), "second".to_string()]),
            None
        );
    }

    #[test]
    fn shorter_blocks_do_not_shorten_the_longest_recovery_time() {
        let mut pool = pool_of(&["first", "second"], None);
        let selection = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        let observation = RateLimitObservation {
            windows: vec![
                WindowUsage {
                    window: WEEKLY_WINDOW,
                    utilization: THRESHOLD,
                    reset_at_unix_secs: Some(LATE_RECOVERY_UNIX_SECS),
                },
                WindowUsage {
                    window: FABLE_WEEKLY_WINDOW,
                    utilization: THRESHOLD,
                    reset_at_unix_secs: Some(EARLY_RECOVERY_UNIX_SECS),
                },
            ],
            retry_after_secs: Some(RETRY_AFTER_SECS),
        };
        pool.observe(
            &selection,
            StatusCode::TOO_MANY_REQUESTS,
            &observation,
            NOW_UNIX_SECS,
        );
        // An in-flight response for the same account must not shorten its block either.
        pool.observe(
            &selection,
            StatusCode::OK,
            &usage(
                FABLE_WEEKLY_WINDOW,
                THRESHOLD,
                Some(MIDDLE_RECOVERY_UNIX_SECS),
            ),
            NOW_UNIX_SECS,
        );
        answer(
            &mut pool,
            StatusCode::OK,
            &usage(
                FABLE_WEEKLY_WINDOW,
                THRESHOLD,
                Some(MIDDLE_RECOVERY_UNIX_SECS),
            ),
        );

        assert!(
            pool.select(MIDDLE_RECOVERY_UNIX_SECS, &["second".to_string()])
                .is_none()
        );
        assert_eq!(
            pool.select(LATE_RECOVERY_UNIX_SECS, &["second".to_string()])
                .unwrap()
                .account
                .name,
            "first"
        );
    }

    #[test]
    fn very_large_retry_after_does_not_overflow() {
        let mut pool = pool_of(&["first", "second"], None);
        let events = answer(
            &mut pool,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation {
                retry_after_secs: Some(u64::MAX),
                ..Default::default()
            },
        );

        assert_eq!(
            events,
            vec![PoolEvent::Blocked {
                account: "first".to_string(),
                reason: BlockReason::TooManyRequests,
                until_unix_secs: u64::MAX,
            }]
        );
        assert_eq!(
            active_name(&mut pool, NOW_UNIX_SECS).as_deref(),
            Some("second")
        );
    }

    #[test]
    fn snapshots_keep_observed_windows_when_later_headers_are_missing() {
        let mut pool = pool_of(&["first", "second"], None);
        let selection = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        let initial = pool.usage_snapshot(&selection, NOW_UNIX_SECS);
        assert!(initial["windows"]["7d_oi"].is_null());
        assert!(initial["lastResponseAt"].is_null());
        pool.observe(
            &selection,
            StatusCode::OK,
            &RateLimitObservation {
                windows: vec![
                    usage(FABLE_WEEKLY_WINDOW, 0.2, Some(EARLY_RECOVERY_UNIX_SECS))
                        .windows
                        .remove(0),
                    usage(WEEKLY_WINDOW, 0.4, Some(LATE_RECOVERY_UNIX_SECS))
                        .windows
                        .remove(0),
                ],
                retry_after_secs: None,
            },
            NOW_UNIX_SECS,
        );
        pool.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.3, Some(EARLY_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS + 1,
        );
        pool.observe(
            &selection,
            StatusCode::OK,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS + 2,
        );
        let snapshot = pool.usage_snapshot(&selection, NOW_UNIX_SECS + 2);
        assert_eq!(snapshot["windows"]["7d_oi"]["utilization"], 0.3);
        assert_eq!(snapshot["windows"]["7d"]["utilization"], 0.4);
        assert_eq!(
            snapshot["windows"]["7d"]["observedAtUnixSecs"],
            NOW_UNIX_SECS
        );
        assert!(snapshot["windows"].get("5h").is_none());
        assert!(!snapshot.to_string().contains("sk-ant-oat"));
    }

    #[test]
    fn snapshots_track_selection_without_reactivating_a_late_response() {
        let mut pool = pool_of(&["first", "second"], None);
        for (_, snapshot) in pool.usage_snapshots(NOW_UNIX_SECS) {
            assert_eq!(snapshot["active"], false);
        }
        let first = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        assert_eq!(pool.usage_snapshot(&first, NOW_UNIX_SECS)["active"], true);
        pool.observe(
            &first,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS,
        );
        let second = pool
            .select(NOW_UNIX_SECS, std::slice::from_ref(&first.account.name))
            .unwrap();
        assert_eq!(second.account.name, "second");
        pool.observe(
            &first,
            StatusCode::OK,
            &RateLimitObservation::default(),
            NOW_UNIX_SECS + 1,
        );
        assert_eq!(
            pool.usage_snapshot(&first, NOW_UNIX_SECS + 1)["active"],
            false
        );
        assert_eq!(
            pool.usage_snapshot(&second, NOW_UNIX_SECS + 1)["active"],
            true
        );
    }

    #[test]
    fn snapshot_distinguishes_elapsed_reset_from_observed_next_window() {
        let mut pool = pool_of(&["first"], None);
        let selection = pool.select(NOW_UNIX_SECS, &[]).unwrap();
        pool.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 1.0, Some(EARLY_RECOVERY_UNIX_SECS)),
            NOW_UNIX_SECS,
        );
        let elapsed = pool.usage_snapshot(&selection, EARLY_RECOVERY_UNIX_SECS);
        assert_eq!(elapsed["windows"]["7d_oi"]["state"], "reset_elapsed");
        assert_eq!(elapsed["windows"]["7d_oi"]["utilization"], 1.0);
        assert_eq!(elapsed["eligible"], true);
        pool.observe(
            &selection,
            StatusCode::OK,
            &usage(FABLE_WEEKLY_WINDOW, 0.01, Some(LATE_RECOVERY_UNIX_SECS)),
            EARLY_RECOVERY_UNIX_SECS,
        );
        let recovered = pool.usage_snapshot(&selection, EARLY_RECOVERY_UNIX_SECS);
        assert_eq!(recovered["windows"]["7d_oi"]["state"], "below_threshold");
        assert_eq!(recovered["windows"]["7d_oi"]["utilization"], 0.01);
        assert_eq!(
            recovered["windows"]["7d_oi"]["resetAtUnixSecs"],
            LATE_RECOVERY_UNIX_SECS
        );
    }

    #[test]
    fn counts_distinguish_blocked_invalid_and_recovered_accounts() {
        let mut pool = pool_of(&["first", "second"], None);
        answer(
            &mut pool,
            StatusCode::TOO_MANY_REQUESTS,
            &RateLimitObservation {
                retry_after_secs: Some(RETRY_AFTER_SECS),
                ..Default::default()
            },
        );
        answer(
            &mut pool,
            StatusCode::UNAUTHORIZED,
            &RateLimitObservation::default(),
        );
        let blocked = pool.count_fields(NOW_UNIX_SECS);
        assert_eq!(blocked["loadedAccountCount"], 2);
        assert_eq!(blocked["eligibleAccountCount"], 0);
        assert_eq!(blocked["blockedAccountCount"], 1);
        assert_eq!(blocked["invalidAccountCount"], 1);
        assert_eq!(blocked["allAccountsUnavailable"], true);
        let recovered = pool.count_fields(NOW_UNIX_SECS + RETRY_AFTER_SECS);
        assert_eq!(recovered["eligibleAccountCount"], 1);
        assert_eq!(recovered["allAccountsUnavailable"], false);
        assert_eq!(
            pool_of(&[], None).count_fields(NOW_UNIX_SECS)["allAccountsUnavailable"],
            false
        );
    }

    #[test]
    fn six_loaded_accounts_advance_to_third_after_second_is_blocked() {
        let mut pool = pool_of(&["first", "second", "third", "forth", "five", "six"], None);
        for _ in 0..2 {
            answer(
                &mut pool,
                StatusCode::OK,
                &usage(
                    FABLE_WEEKLY_WINDOW,
                    THRESHOLD,
                    Some(LATE_RECOVERY_UNIX_SECS),
                ),
            );
        }
        assert_eq!(
            pool.select(NOW_UNIX_SECS, &[]).unwrap().account.name,
            "third"
        );
        assert_eq!(pool.count_fields(NOW_UNIX_SECS)["eligibleAccountCount"], 4);
    }
}
