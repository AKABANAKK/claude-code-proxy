//! Command and listener checks with independent Codex homes and no inherited credentials.
use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

struct Homes(TempDir);

impl Homes {
    fn new() -> Self {
        let homes = Self(TempDir::new().unwrap());
        homes.login("first", "first");
        homes.login("second", "second");
        homes
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn login(&self, home: &str, id: &str) {
        let dir = self.path(home);
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("auth.json"),
            json!({"tokens":{
                "access_token":format!("access-{id}"), "refresh_token":format!("refresh-{id}"),
                "account_id":format!("fixture-{id}")
            }})
            .to_string(),
        )
        .unwrap();
    }

    fn cmd(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_claude-code-proxy"));
        cmd.env_clear()
            .env("HOME", self.0.path())
            .env("USERPROFILE", self.0.path())
            .env("CCP_CONFIG_DIR", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("CODEX_HOME", self.path("first"))
            .env("NO_PROXY", "*")
            .env("PATH", self.0.path())
            .current_dir(self.0.path())
            .arg("codex");
        cmd
    }

    fn run(&self, args: &[&str], ok: bool) -> String {
        let result = self.cmd().arg("accounts").args(args).output().unwrap();
        if args[0] == "update" {
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(!stderr.contains("device") && !stderr.contains("one"));
        }
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            !text.contains("access-") && !text.contains("refresh-"),
            "leaked credential"
        );
        assert_eq!(result.status.success(), ok, "{args:?}: {text}");
        text
    }

    fn register_pair(&self) {
        self.run(&["add", "one", "--current"], true);
        self.run(&["add", "二", "--home", "second", "--priority", "75"], true);
    }
}

#[test]
fn names_priority_permissions_duplicate_login_and_linked_removal() {
    let h = Homes::new();
    let original = fs::read(h.path("first/auth.json")).unwrap();
    for args in [
        &["add", "  ", "--current"][..],
        &["add", "control\nname", "--current"],
        &["add", "bad", "--current", "--priority", "101"],
        &["add", "bad", "--current", "--device-auth"],
        &["add", "bad", "--home", "not-created"],
    ] {
        h.run(args, false);
    }
    h.register_pair();
    h.run(&["add", "one", "--home", "second"], false);
    h.run(&["add", "duplicate", "--current"], false);
    let file = h.path("config/codex/accounts.json");
    let raw = fs::read_to_string(&file).unwrap();
    for text in ["access-", "refresh-", "fixture-"] {
        assert!(!raw.contains(text));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(h.run(&["list"], true).contains("1. 二"));
    assert!(h.run(&["list", "priority:asc"], true).contains("1. one"));
    h.run(&["set-priority", "one", "100"], true);
    assert!(h.run(&["list"], true).contains("1. one"));
    h.run(&["list", "missing:asc"], false);
    for sort in ["5h:asc", "5h:desc"] {
        h.run(&["list", sort], false);
    }
    assert!(!h.run(&["list", "--help"], true).contains("5h"));
    h.run(&["set-priority", "missing", "32"], false);
    h.run(&["remove", "one"], true);
    assert_eq!(original, fs::read(h.path("first/auth.json")).unwrap());
    h.run(&["remove", "one"], false);
    h.run(&["remove", "二"], true);
    assert!(h.path("second/auth.json").is_file());
    assert!(h.run(&["list"], true).contains("No Codex accounts"));
    fs::write(&file, b"{").unwrap();
    h.run(&["add", "third", "--current"], false);
    assert_eq!(fs::read(&file).unwrap(), b"{");
}

#[cfg(unix)]
fn install_codex(home: &std::path::Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    let file = home.join("codex");
    fs::write(&file, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
    fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn isolated_device_login_and_usage_rpc_keep_credentials_separate() {
    let h = Homes::new();
    let first = fs::read(h.path("first/auth.json")).unwrap();
    install_codex(
        h.0.path(),
        r#"
case "$1" in
login)
    case "$CODEX_HOME" in */config/codex/accounts/*) ;; *) exit 2;; esac
    [ "$4" = "--device-auth" ]
    printf '%s' '{"tokens":{"account_id":"isolated","access_token":"access-device"}}' > "$CODEX_HOME/auth.json"
    ;;
app-server)
    read -r init
    case "$init" in *initialize*) ;; *) exit 2 ;; esac
    echo '{"id":1,"result":{}}'
    read -r ready
    read -r rpc
    case "$rpc" in *account/rateLimits/read*) ;; *) exit 2;; esac
    case "$CODEX_HOME" in
    */first) echo '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":18,"windowDurationMins":10080,"resetsAt":4102444800}}}}';;
    *) echo '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":4102444800},"secondary":{"usedPercent":98,"windowDurationMins":10080,"resetsAt":4102444800}}}}}';;
    esac
    ;;
*) exit 3;;
esac
"#,
    );
    assert_eq!(
        h.run(&["add", "one", "--current"], true).trim(),
        "Codex account registered"
    );
    h.run(
        &["add", "device", "--device-auth", "--priority", "100"],
        true,
    );
    let updated = h.run(&["update"], true);
    assert!(
        updated.contains("1. device") && updated.contains("98.0%"),
        "{updated}"
    );
    assert!(updated.contains("2. one") && updated.contains("18.0%"));
    assert!(!updated.contains("リセット待ち") && !updated.contains("100.0%"));
    assert!(updated.contains("7d") && !updated.contains("5h"));
    assert!(h.run(&["list", "7d:asc"], true).contains("1. one"));
    for file in fs::read_dir(h.path("state/claude-code-proxy/codex/accounts")).unwrap() {
        let path = file.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert!(saved["weekly"].is_object() && saved.get("short").is_none());
        }
    }
    assert_eq!(first, fs::read(h.path("first/auth.json")).unwrap());
    install_codex(h.0.path(), "exit 1");
    let update_failure = h.run(&["update"], false);
    assert!(update_failure.contains("更新失敗") && update_failure.contains("18.0%"));
    assert!(h.run(&["list", "7d:desc"], true).contains("18.0%"));
    h.run(&["add", "cancelled"], false);
    h.run(&["remove", "device"], true);
    assert_eq!(
        fs::read_dir(h.path("config/codex/accounts"))
            .unwrap()
            .count(),
        0
    );
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test]
async fn listener_selects_once_and_never_substitutes_a_different_login() {
    let h = Homes::new();
    h.register_pair();
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = upstream.local_addr().unwrap();
    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap| async move {
            Json(json!({"account":headers["chatgpt-account-id"].to_str().unwrap()}))
        }),
    );
    let server = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    for (extra, active, expected) in [
        (&[][..], "二", "fixture-second"),
        (&["--account", "二"][..], "二", "fixture-second"),
        (&["--account", "one"][..], "one", "fixture-first"),
    ] {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}");
        let mut child = Process(
            h.cmd()
                .env("CCP_CODEX_BASE_URL", format!("http://{addr}/responses"))
                .args(["serve", "--no-monitor", "--port", &port.to_string()])
                .args(extra)
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        for _ in 0..150 {
            assert!(child.0.try_wait().unwrap().is_none());
            if client.get(format!("{url}/healthz")).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let list = h.run(&["list"], true);
        assert!(
            list.lines()
                .any(|line| line.contains(active) && line.contains("稼働中")),
            "{list}"
        );
        let request = || {
            client
                .post(format!("{url}/v1/responses"))
                .json(&json!({"model":"gpt-6-sol","input":"ok"}))
        };
        let result: Value = request().send().await.unwrap().json().await.unwrap();
        assert_eq!(result["account"], expected);
        h.run(&["set-priority", "one", "100"], true);
        h.run(&["remove", active], false);
        let result: Value = request().send().await.unwrap().json().await.unwrap();
        assert_eq!(result["account"], expected);
        if active == "one" {
            h.login("first", "replacement");
            assert_eq!(request().send().await.unwrap().status(), 401);
            assert!(h.run(&["list"], true).contains("認証無効"));
        }
    }
    for (name, message) in [
        ("one", "linked Codex login changed"),
        ("absent", "not registered"),
    ] {
        let invalid = h
            .cmd()
            .args([
                "serve",
                "--account",
                name,
                "--no-monitor",
                "--port",
                &addr.port().to_string(),
            ])
            .output()
            .unwrap();
        assert!(!invalid.status.success());
        assert!(String::from_utf8_lossy(&invalid.stderr).contains(message));
    }
    server.abort();
}
