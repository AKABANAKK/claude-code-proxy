//! Common registry, sorting and display conventions for account commands.
use anyhow::Context;
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, fmt, path::Path, str::FromStr};
use unicode_width::UnicodeWidthStr;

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

pub(crate) fn lock_registry(path: &Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(
        path.parent()
            .context("Missing account registry directory")?,
    )?;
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

pub(crate) fn compare_sort_values<T: PartialOrd>(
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

pub(crate) fn format_local_date(seconds: Option<u64>, time_zone: &TimeZone) -> String {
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

pub(crate) fn format_account_added_date(added_at_unix_milliseconds: u64) -> String {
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

pub(crate) fn print_table<const N: usize>(rows: Vec<[String; N]>) {
    // Terminal cell widths keep Japanese names and statuses aligned too.
    let widths: [usize; N] = std::array::from_fn(|column| {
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
}
