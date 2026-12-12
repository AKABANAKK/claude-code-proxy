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
    pub short: Option<Window>,
    pub weekly: Option<Window>,
    pub observed_at: u64,
}

impl Usage {
    fn parse(limits: &Value) -> Option<Self> {
        let mut usage = Self {
            observed_at: now_seconds(),
            ..Self::default()
        };
        for value in [&limits["primary"], &limits["secondary"]] {
            let Some(percent) = value
                .get("usedPercent")
                .or_else(|| value.get("used_percent"))
                .and_then(Value::as_f64)
                .filter(|p| p.is_finite() && *p >= 0.0)
            else {
                continue;
            };
            let reset = value
                .get("resetsAt")
                .or_else(|| value.get("reset_at"))
                .and_then(Value::as_u64);
            let window = Some(Window { percent, reset });
            match value
                .get("windowDurationMins")
                .or_else(|| value.get("window_minutes"))
                .and_then(Value::as_u64)
            {
                Some(300) => usage.short = window,
                Some(10080) => usage.weekly = window,
                _ => (),
            }
        }
        (usage.short.is_some() || usage.weekly.is_some()).then_some(usage)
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

pub(super) fn observe(account: &Account, event: &Value) {
    if event["limit_id"].as_str().is_some_and(|id| id != "codex") {
        return;
    }
    if let Some(mut usage) = Usage::parse(&event["rate_limits"]) {
        // Stream events can update one window without repeating the other.
        let previous = Usage::read(account);
        usage.short = usage.short.or(previous.short);
        usage.weekly = usage.weekly.or(previous.weekly);
        let _ = usage.save(account);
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
                return Usage::parse(limits).context("No five-hour or weekly Codex usage reported");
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
    usage.save(account)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_weekly_only_plan_is_never_labeled_five_hour() {
        let usage = Usage::parse(
            &json!({"primary":{"usedPercent":22, "windowDurationMins":10080, "resetsAt":100}}),
        )
        .unwrap();
        assert!(usage.short.is_none());
        assert_eq!(usage.weekly.unwrap().percent, 22.0);
        let usage=Usage::parse(&json!({"primary":{"window_minutes":300,"used_percent":7,"reset_at":123},"secondary":{"used_percent":95,"window_minutes":10080}})).unwrap();
        assert_eq!(usage.short.unwrap().reset, Some(123));
        assert_eq!(usage.weekly.unwrap().percent, 95.0);
        assert!(
            Usage::parse(&json!({"primary":{"windowDurationMins":15,"usedPercent":20}})).is_none()
        );
    }
}
