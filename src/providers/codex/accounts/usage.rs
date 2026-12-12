//! Use the installed Codex CLI's rate-limit RPC without generating a model turn.
use super::{Account, now_seconds};
use crate::auth::write_atomically;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) struct Window {
    pub percent: f64,
    pub reset: Option<u64>,
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Usage {
    pub weekly: Option<Window>,
    pub observed_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_until: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub invalid: bool,
}

impl Usage {
    fn parse(limits: &Value) -> Option<Self> {
        let mut reported = false;
        let mut weekly = None;
        for value in [&limits["primary"], &limits["secondary"]] {
            let Some(minutes) = value
                .get("windowDurationMins")
                .or_else(|| value.get("window_minutes"))
                .or_else(|| value.get("window_duration_mins"))
                .and_then(Value::as_u64)
            else {
                continue;
            };
            reported = true;
            if minutes != 10_080 {
                continue;
            }
            let percent = value
                .get("usedPercent")
                .or_else(|| value.get("used_percent"))
                .and_then(Value::as_f64)
                .filter(|p| p.is_finite() && *p >= 0.0)?;
            let reset = value
                .get("resetsAt")
                .or_else(|| value.get("reset_at"))
                .or_else(|| value.get("resets_at"))
                .and_then(Value::as_u64)
                .or_else(|| {
                    value["reset_after_seconds"]
                        .as_u64()
                        .map(|s| now_seconds().saturating_add(s))
                });
            weekly = Some(Window { percent, reset });
            break;
        }
        reported.then(|| Self {
            weekly,
            observed_at: now_seconds(),
            ..Self::default()
        })
    }

    pub(super) fn read(account: &Account) -> Self {
        std::fs::read(account.state_file("json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, account: &Account) -> Result<()> {
        write_atomically(&account.state_file("json").to_string_lossy(), self)
    }
}

// Merge only fields present in this response. A late event from a concurrent
// turn must not clear an existing retry deadline or authentication failure.
fn update(account: &Account, change: impl FnOnce(&mut Usage)) {
    let Ok(_lock) = super::lock_registry(&account.state_file("lock")) else {
        return;
    };
    let mut usage = Usage::read(account);
    change(&mut usage);
    let _ = usage.save(account);
}

fn record_window(account: &Account, window: Window) {
    update(account, |usage| {
        usage.weekly = Some(window);
        usage.observed_at = now_seconds();
    });
}

pub(super) fn observe(account: &Account, event: &Value) {
    if event["limit_id"].as_str().is_some_and(|id| id != "codex") {
        return;
    }
    if let Some(window) = Usage::parse(&event["rate_limits"]).and_then(|u| u.weekly) {
        record_window(account, window);
    }
}

pub(super) fn observe_headers(account: &Account, status: u16, headers: &http::HeaderMap) {
    for slot in ["primary", "secondary"] {
        let value = |key: &str| headers.get(format!("x-codex-{slot}-{key}"))?.to_str().ok();
        if value("window-minutes") != Some("10080") {
            continue;
        }
        if let Some(percent) = value("used-percent")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            let reset = value("reset-at").and_then(|v| v.parse().ok()).or_else(|| {
                value("reset-after-seconds")?
                    .parse()
                    .ok()
                    .map(|d| now_seconds().saturating_add(d))
            });
            record_window(account, Window { percent, reset });
            break;
        }
    }
    let retry = headers
        .get(http::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok());
    rejection(account, status, retry, None);
}

pub(super) fn rejection(account: &Account, status: u16, retry: Option<&str>, reset: Option<u64>) {
    if status == 401 {
        update(account, |u| u.invalid = true);
    } else if status == 429 {
        let now = now_seconds();
        let deadline = retry
            .and_then(|v| {
                v.trim()
                    .parse::<u64>()
                    .ok()
                    .map(|seconds| now.saturating_add(seconds))
                    .or_else(|| {
                        Some(
                            httpdate::parse_http_date(v)
                                .ok()?
                                .duration_since(std::time::UNIX_EPOCH)
                                .ok()?
                                .as_secs(),
                        )
                    })
            })
            .max(reset);
        if let Some(at) = deadline.filter(|t| *t > now) {
            update(account, |u| u.retry_until = u.retry_until.max(Some(at)));
        }
    }
}

pub(super) async fn refresh(account: &Account) -> Result<()> {
    account.check_login()?;
    let home = account.home();
    let mut child = Command::new("codex")
        .args([
            "app-server",
            "--stdio",
            "-c",
            r#"cli_auth_credentials_store="file""#,
        ])
        .env("CODEX_HOME", &home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_API_KEY")
        .current_dir(&home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Cannot start codex app-server")?;
    let mut input = child.stdin.take().context("Missing Codex stdin")?;
    let output = child.stdout.take().context("Missing Codex stdout")?;
    let exchange = async move {
        let mut lines = BufReader::new(output.take(1024 * 1024)).lines();
        let init = json!({"jsonrpc":"2.0","method":"initialize","id":1,"params":{"clientInfo":{"name":"claude_code_proxy","version":env!("CARGO_PKG_VERSION")}}});
        input.write_all(format!("{init}\n").as_bytes()).await?;
        while let Some(line) = lines.next_line().await? {
            let msg: Value = serde_json::from_str(&line).context("Invalid Codex RPC response")?;
            if msg["id"] == 1 {
                ensure!(msg.get("result").is_some(), "Codex initialization failed");
                let ready = json!({"jsonrpc":"2.0","method":"initialized","params":{}});
                let read = json!({"jsonrpc":"2.0","method":"account/rateLimits/read","id":2});
                input
                    .write_all(format!("{ready}\n{read}\n").as_bytes())
                    .await?;
            } else if msg["id"] == 2 {
                let result = msg
                    .get("result")
                    .context("Codex could not read account limits. Check the login.")?;
                let limits = result
                    .pointer("/rateLimitsByLimitId/codex")
                    .unwrap_or(&result["rateLimits"]);
                return Usage::parse(limits).context("No valid Codex usage reported");
            }
        }
        anyhow::bail!("Codex ended without reporting usage")
    };
    let result = timeout(Duration::from_secs(30), exchange).await;
    if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
        let _ = child.kill().await;
    }
    let usage = result.context("Timed out waiting for Codex usage")??;
    account.check_login()?;
    let _lock = super::lock_registry(&account.state_file("lock"))?;
    usage.save(account)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_only_the_weekly_window_in_either_position() {
        let usage = Usage::parse(
            &json!({"primary":{"usedPercent":22, "windowDurationMins":10080, "resetsAt":100}}),
        )
        .unwrap();
        assert_eq!(usage.weekly.unwrap().percent, 22.0);
        let usage = Usage::parse(&json!({
            "primary":{"window_minutes":300,"used_percent":100,"reset_at":123},
            "secondary":{"used_percent":95,"window_minutes":10080,"reset_at":456}
        }))
        .unwrap();
        assert_eq!(usage.weekly.unwrap().reset, Some(456));
        assert_eq!(usage.weekly.unwrap().percent, 95.0);
        let short_only =
            Usage::parse(&json!({"primary":{"windowDurationMins":300,"usedPercent":100}})).unwrap();
        assert!(short_only.weekly.is_none());
        assert!(Usage::parse(&json!({})).is_none());
        assert!(Usage::parse(&json!({"primary":{"windowDurationMins":10080}})).is_none());
    }

    #[test]
    fn ignores_legacy_short_usage_and_drops_it_on_save() {
        let usage: Usage = serde_json::from_value(json!({
            "short": {"percent":100, "reset":4102444800_u64},
            "weekly": null,
            "observed_at":1
        }))
        .unwrap();
        assert!(usage.weekly.is_none());
        assert!(serde_json::to_value(usage).unwrap().get("short").is_none());
    }
}
