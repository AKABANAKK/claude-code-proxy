use super::{Account, now_seconds, usage::Usage};
use crate::providers::account_common::{
    compare_sort_values, format_account_added_date, format_local_date, print_table,
};
use crate::providers::codex::client::CodexError;
use anyhow::Result;
use jiff::tz::TimeZone;
use std::{cmp::Ordering, str::FromStr};

const COLUMNS: [&str; 6] = [
    "name",
    "status",
    "priority",
    "available_at",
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

const WEEKLY_THRESHOLD: f64 = 98.0;
const UNKNOWN_RESET_WAIT: u64 = 15 * 60;

fn deadline(usage: &Usage) -> Option<u64> {
    usage.weekly.and_then(|window| {
        window.reset.or_else(|| {
            (window.percent >= WEEKLY_THRESHOLD)
                .then(|| usage.observed_at.saturating_add(UNKNOWN_RESET_WAIT))
        })
    })
}

fn availability(usage: &Usage, now: u64) -> Availability {
    if usage.invalid {
        return Availability::Invalid;
    }
    let reset = deadline(usage);
    let exhausted = usage.weekly.is_some_and(|w| w.percent >= WEEKLY_THRESHOLD);
    if let Some(at) = usage
        .retry_until
        .max(reset.filter(|_| exhausted))
        .filter(|at| *at > now)
    {
        return Availability::Waiting(at);
    }
    if usage.weekly.is_some() && reset.is_none_or(|at| at > now) {
        Availability::Ready
    } else {
        Availability::Unobserved
    }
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
                    if self.availability != Availability::Ready {
                        return Ordering::Equal;
                    }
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

    fn display(&self, index: usize, now: u64, zone: &TimeZone) -> [String; COLUMNS.len()] {
        let weekly = match self.usage.weekly {
            Some(w) => {
                let stale = if deadline(&self.usage).is_some_and(|ts| ts <= now) {
                    "*"
                } else {
                    ""
                };
                let decimals = w
                    .percent
                    .to_string()
                    .split_once('.')
                    .map_or(1, |(_, digits)| digits.len().max(1));
                format!(
                    "{:.decimals$}%{} (reset {})",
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
            weekly,
            format_account_added_date(self.account.added_at),
        ]
    }
}

fn selection_order(rows: &mut [Row], current: Option<&str>) {
    // Equal candidates are visited in registration order, starting at the
    // current login. A priority change still takes effect on the next request.
    if let Some(i) = rows
        .iter()
        .position(|r| Some(r.account.id.as_str()) == current)
    {
        rows.rotate_left(i);
    }
    rows.sort_by(|a, b| a.compare(b, None));
    if let Some(best) = rows.first()
        && let Some(index) = rows.iter().position(|r| {
            Some(r.account.id.as_str()) == current
                && r.availability == Availability::Ready
                && r.account.priority == best.account.priority
        })
    {
        rows[..=index].rotate_right(1);
    }
}

pub(super) fn preferred(
    accounts: Vec<Account>,
    current: Option<&str>,
    tried: &[String],
) -> Result<Account, CodexError> {
    let now = now_seconds();
    let mut rows: Vec<_> = accounts.into_iter().map(|a| Row::new(a, now)).collect();
    selection_order(&mut rows, current);
    let mut retry_at = None;
    for row in rows {
        match row.availability {
            Availability::Ready | Availability::Unobserved if !tried.contains(&row.account.id) => {
                return Ok(row.account);
            }
            Availability::Waiting(until) => {
                retry_at.get_or_insert(until);
            }
            _ => (),
        }
    }
    if retry_at.is_some() || !tried.is_empty() {
        let mut error = CodexError::new(
            429,
            "No registered Codex account is currently available".into(),
        );
        error.retry_after = retry_at.map(|t| t.saturating_sub(now).to_string());
        Err(error)
    } else {
        Err(CodexError::new(
            401,
            "No registered Codex login is valid. Check codex accounts list.".into(),
        ))
    }
}

pub(super) fn list(accounts: Vec<Account>, sort: Option<Sort>, failed: &[String]) -> Result<()> {
    if accounts.is_empty() {
        println!("No Codex accounts registered");
        return Ok(());
    }
    let mut rows = vec![COLUMNS.map(str::to_owned)];
    let now = now_seconds();
    let zone = TimeZone::system();
    let mut entries: Vec<_> = accounts
        .into_iter()
        .map(|a| {
            let mut row = Row::new(a, now);
            if failed.contains(&row.account.id) && row.availability != Availability::Invalid {
                row.status = "更新失敗";
            }
            row
        })
        .collect();
    if sort.is_some() {
        entries.sort_by(|a, b| a.compare(b, sort));
    } else {
        let current = entries
            .iter()
            .find(|r| r.account.active())
            .map(|r| r.account.id.clone());
        selection_order(&mut entries, current.as_deref());
    }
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
    use super::super::usage::Window;
    use super::*;

    #[test]
    fn capacity_and_reset_use_only_weekly_usage() {
        let mut usage = Usage {
            weekly: None,
            observed_at: 1,
            ..Default::default()
        };
        assert!(availability(&usage, 1) == Availability::Unobserved);
        usage.weekly = Some(Window {
            percent: 97.99,
            reset: Some(40),
        });
        assert!(availability(&usage, 1) == Availability::Ready);
        usage.weekly.as_mut().unwrap().percent = 98.0;
        assert!(availability(&usage, 1) == Availability::Waiting(40));
        assert!(availability(&usage, 40) == Availability::Unobserved);
    }

    #[test]
    fn missing_weekly_reset_and_retry_deadlines_expire_independently() {
        let mut usage = Usage {
            weekly: Some(Window {
                percent: 98.0,
                reset: None,
            }),
            observed_at: 100,
            ..Default::default()
        };
        assert!(availability(&usage, 999) == Availability::Waiting(1000));
        assert!(availability(&usage, 1000) == Availability::Unobserved);
        usage.retry_until = Some(1200);
        assert!(availability(&usage, 1000) == Availability::Waiting(1200));
        assert!(availability(&usage, 1200) == Availability::Unobserved);
    }
}
