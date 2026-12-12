use super::{
    Account, now_seconds,
    usage::{Usage, Window},
};
use crate::providers::account_common::{
    compare_sort_values, format_account_added_date, format_local_date, print_table,
};
use anyhow::{Context, Result};
use jiff::tz::TimeZone;
use std::{cmp::Ordering, str::FromStr};

const COLUMNS: [&str; 7] = [
    "name",
    "status",
    "priority",
    "available_at",
    "5h",
    "7d",
    "added_at",
];

#[derive(Clone, Copy, Debug)]
pub struct Sort {
    column: &'static str,
    descending: bool,
}

impl FromStr for Sort {
    type Err = String;
    fn from_str(value: &str) -> Result<Self, String> {
        let error = || {
            format!(
                "expected <column>:asc or <column>:desc with {}",
                COLUMNS.join(", ")
            )
        };
        let (key, direction) = value.split_once(':').ok_or_else(error)?;
        let column = COLUMNS.into_iter().find(|c| *c == key).ok_or_else(error)?;
        let descending = match direction {
            "asc" => false,
            "desc" => true,
            _ => return Err(error()),
        };
        Ok(Self { column, descending })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Availability {
    Ready,
    Unobserved,
    Waiting(u64),
    Invalid,
}

struct Row {
    account: Account,
    usage: Usage,
    status: &'static str,
    availability: Availability,
}

fn availability(usage: &Usage, now: u64) -> Availability {
    let mut status = Availability::Unobserved;
    for w in [usage.short, usage.weekly].into_iter().flatten() {
        if w.reset.is_some_and(|at| at <= now) {
            continue;
        }
        if w.percent >= 100.0 {
            let until = w.reset.unwrap_or(u64::MAX);
            status = match status {
                Availability::Waiting(other) => Availability::Waiting(other.max(until)),
                _ => Availability::Waiting(until),
            };
        } else if status == Availability::Unobserved {
            status = Availability::Ready;
        }
    }
    status
}

impl Row {
    fn new(account: Account, now: u64) -> Self {
        let usage = Usage::read(&account);
        let availability = if account.check_login().is_err() {
            Availability::Invalid
        } else {
            availability(&usage, now)
        };
        let status = match availability {
            Availability::Invalid => "認証無効",
            Availability::Waiting(_) => "リセット待ち",
            _ if account.active() => "稼働中",
            Availability::Ready => "残あり",
            Availability::Unobserved => "未確認",
        };
        Self {
            account,
            usage,
            status,
            availability,
        }
    }

    fn compare(&self, other: &Self, sort: Option<Sort>) -> Ordering {
        let Some(sort) = sort else {
            return self
                .availability
                .cmp(&other.availability)
                .then_with(|| other.account.priority.cmp(&self.account.priority))
                .then_with(|| {
                    compare_sort_values(
                        self.usage.weekly.map(|w| w.percent),
                        other.usage.weekly.map(|w| w.percent),
                        true,
                    )
                });
        };
        let ready = |r: &Row| r.availability == Availability::Ready;
        let d = sort.descending;
        ready(other)
            .cmp(&ready(self))
            .then_with(|| match sort.column {
                "name" => {
                    compare_sort_values(Some(&self.account.name), Some(&other.account.name), d)
                }
                "status" => compare_sort_values(Some(self.status), Some(other.status), d),
                "priority" => compare_sort_values(
                    Some(self.account.priority),
                    Some(other.account.priority),
                    d,
                ),
                "available_at" => compare_sort_values(self.reset(), other.reset(), d),
                "5h" => compare_sort_values(
                    self.usage.short.map(|w| w.percent),
                    other.usage.short.map(|w| w.percent),
                    d,
                ),
                "7d" => compare_sort_values(
                    self.usage.weekly.map(|w| w.percent),
                    other.usage.weekly.map(|w| w.percent),
                    d,
                ),
                "added_at" => compare_sort_values(
                    Some(self.account.added_at),
                    Some(other.account.added_at),
                    d,
                ),
                _ => unreachable!(),
            })
    }

    fn reset(&self) -> Option<u64> {
        match self.availability {
            Availability::Ready => Some(0),
            Availability::Waiting(t) if t != u64::MAX => Some(t),
            _ => None,
        }
    }

    fn display(&self, index: usize, now: u64, zone: &TimeZone) -> [String; 7] {
        let window = |w: Option<Window>| match w {
            Some(w) => {
                let stale = if w.reset.is_some_and(|ts| ts <= now) {
                    "*"
                } else {
                    ""
                };
                format!(
                    "{:.1}%{} (reset {})",
                    w.percent,
                    stale,
                    format_local_date(w.reset, zone)
                )
            }
            None => "--".to_string(),
        };
        let available = match self.availability {
            Availability::Ready => "今すぐ".to_owned(),
            Availability::Invalid => "要再認証".to_owned(),
            Availability::Waiting(t) if t != u64::MAX => format_local_date(Some(t), zone),
            _ => "不明".to_owned(),
        };
        [
            format!("{}. {}", index + 1, self.account.name),
            format!("[{}]", self.status),
            self.account.priority.to_string(),
            available,
            window(self.usage.short),
            window(self.usage.weekly),
            format_account_added_date(self.account.added_at),
        ]
    }
}

pub(super) fn preferred(accounts: Vec<Account>) -> Result<Account> {
    let now = now_seconds();
    accounts
        .into_iter()
        .map(|a| Row::new(a, now))
        .filter(|r| r.availability != Availability::Invalid)
        .min_by(|a, b| a.compare(b, None))
        .map(|r| r.account)
        .context("No registered Codex login is valid. Check codex accounts list.")
}

pub(super) fn list(accounts: Vec<Account>, sort: Option<Sort>) -> Result<()> {
    if accounts.is_empty() {
        println!("No Codex accounts registered");
        return Ok(());
    }
    let mut rows = vec![COLUMNS.map(str::to_owned)];
    let now = now_seconds();
    let zone = TimeZone::system();
    let mut entries: Vec<_> = accounts.into_iter().map(|a| Row::new(a, now)).collect();
    entries.sort_by(|a, b| a.compare(b, sort));
    rows.extend(
        entries
            .iter()
            .enumerate()
            .map(|(i, row)| row.display(i, now, &zone)),
    );
    print_table(rows);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn capacity_and_reset_use_both_windows() {
        let mut usage = Usage {
            short: Some(Window {
                percent: 99.9,
                reset: Some(10),
            }),
            weekly: None,
            observed_at: 1,
        };
        assert!(availability(&usage, 1) == Availability::Ready);
        usage.short.as_mut().unwrap().percent = 100.0;
        assert!(availability(&usage, 1) == Availability::Waiting(10));
        usage.weekly = Some(Window {
            percent: 100.0,
            reset: Some(40),
        });
        assert!(availability(&usage, 1) == Availability::Waiting(40));
        assert!(availability(&usage, 11) == Availability::Waiting(40));
        assert!(availability(&usage, 40) == Availability::Unobserved);
    }
}
