//! Command and listener checks with independent Codex homes and no inherited credentials.
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::post,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    fs,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async, connect_async,
    tungstenite::{Message, handshake::server::Request},
};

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
        let mut cmd = Command::new(
            std::env::var_os("CCP_ACCOUNTS_TEST_BIN")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_claude-code-proxy").into()),
        );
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
    *) echo '{"id":2,"result":{"rateLimitsByLimitId":{"codex":{"primary":{"usedPercent":100,"windowDurationMins":300,"resetsAt":4102444800},"secondary":{"usedPercent":97.99,"windowDurationMins":10080,"resetsAt":4102444800}}}}}';;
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
        updated.contains("1. device") && updated.contains("97.99%"),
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

impl Homes {
    fn usage(&self, name: &str, percent: f64) {
        let registry: Value =
            serde_json::from_slice(&fs::read(self.path("config/codex/accounts.json")).unwrap())
                .unwrap();
        let id = registry["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == name)
            .unwrap()["id"]
            .as_str()
            .unwrap();
        let dir = self.path("state/claude-code-proxy/codex/accounts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{id}.json")),
            json!({"weekly":{"percent":percent,"reset":4102444800_u64},"observed_at":1})
                .to_string(),
        )
        .unwrap();
    }

    fn setup() -> Self {
        let h = Self::new();
        h.register_pair();
        h.run(&["set-priority", "one", "75"], true);
        h.usage("one", 80.0);
        h.usage("二", 60.0);
        h
    }

    async fn start(&self, upstream: &TcpListener) -> (Process, String, reqwest::Client) {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let url = format!("http://127.0.0.1:{port}");
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(6))
            .build()
            .unwrap();
        let mut child = Process(
            self.cmd()
                .env(
                    "CCP_CODEX_BASE_URL",
                    format!("http://{}/responses", upstream.local_addr().unwrap()),
                )
                .args(["serve", "--no-monitor", "--port", &port.to_string()])
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        for _ in 0..150 {
            assert!(child.0.try_wait().unwrap().is_none());
            if client.get(format!("{url}/healthz")).send().await.is_ok() {
                return (child, url, client);
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        panic!("Codex listener failed to start");
    }
}

#[test]
fn serve_has_no_account_override() {
    let h = Homes::new();
    let help = h.cmd().args(["serve", "--help"]).output().unwrap();
    assert!(help.status.success());
    assert!(!String::from_utf8_lossy(&help.stdout).contains("--account"));
    let result = h
        .cmd()
        .args(["serve", "--account", "unregistered"])
        .output()
        .unwrap();
    assert_eq!(result.status.code(), Some(2));
}

fn account(headers: &HeaderMap) -> &'static str {
    let name = match headers["chatgpt-account-id"].to_str().unwrap() {
        "fixture-first" => "first",
        "fixture-second" => "second",
        _ => panic!("unregistered login"),
    };
    assert_eq!(headers["authorization"], format!("Bearer access-{name}"));
    name
}

#[tokio::test]
async fn listener_keeps_the_current_login_across_priority_changes_until_98() {
    let h = Homes::setup();
    h.usage("二", 90.0);
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_process, url, client) = h.start(&upstream).await;
    h.usage("二", 60.0);
    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap, Json(body): Json<Value>| async move {
            let name = account(&headers);
            if body["input"] == "threshold" {
                return (
                    [
                        ("x-codex-primary-window-minutes", "300"),
                        ("x-codex-primary-used-percent", "100"),
                        ("x-codex-secondary-window-minutes", "10080"),
                        ("x-codex-secondary-used-percent", "98"),
                        ("x-codex-secondary-reset-at", "4102444800"),
                    ],
                    Json(json!(name)),
                )
                    .into_response();
            }
            Json(json!(name)).into_response()
        }),
    );
    let service = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    let ask = |input: &str| {
        client
            .post(format!("{url}/v1/responses"))
            .json(&json!({"model":"gpt-6-sol","input":input}))
    };
    let who = |input: &str| {
        let request = ask(input);
        async move {
            request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap()
        }
    };
    assert_eq!(who("start").await, "first");
    h.run(&["remove", "one"], false);
    h.usage("二", 97.999);
    assert!(h.run(&["list"], true).contains("1. one"));
    assert!(h.run(&["list", "7d:desc"], true).contains("1. 二"));
    assert_eq!(who("overtaken").await, "first");
    assert_eq!(who("threshold").await, "first");
    assert_eq!(who("next").await, "second");
    assert!(
        h.run(&["list"], true)
            .lines()
            .any(|r| r.contains("二") && r.contains("稼働中"))
    );
    h.usage("one", 12.0);
    h.run(&["set-priority", "one", "100"], true);
    assert!(h.run(&["list"], true).contains("1. 二"));
    assert!(h.run(&["list", "priority:desc"], true).contains("1. one"));
    assert_eq!(who("promoted").await, "second");
    assert_eq!(who("threshold").await, "second");
    assert_eq!(who("next").await, "first");
    h.usage("二", 60.0);
    h.login("first", "replacement");
    assert_eq!(who("invalidated").await, "second");
    assert!(h.run(&["list"], true).contains("認証無効"));
    h.login("second", "changed");
    assert_eq!(ask("invalid").send().await.unwrap().status(), 401);
    service.abort();
}

#[tokio::test]
async fn listener_keeps_an_unobserved_login_until_capacity_is_confirmed_elsewhere() {
    let homes = Homes::new();
    homes.register_pair();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_process, url, client) = homes.start(&upstream).await;
    let app = Router::new().route(
        "/responses",
        post(|headers: HeaderMap| async move { Json(json!(account(&headers))) }),
    );
    let service = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    let selected = || async {
        client
            .post(format!("{url}/v1/responses"))
            .json(&json!({"model":"gpt-6-sol","input":"ask"}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    };
    assert_eq!(selected().await, "second");
    homes.run(&["set-priority", "one", "100"], true);
    assert!(homes.run(&["list"], true).contains("1. 二"));
    assert_eq!(selected().await, "second");
    homes.usage("one", 60.0);
    assert_eq!(selected().await, "first");
    service.abort();
}

#[tokio::test]
async fn http_429_retries_once_per_login_and_preserves_the_last_rejection() {
    let h = Homes::setup();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_process, url, client) = h.start(&upstream).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let route = post(move |headers: HeaderMap, Json(body): Json<Value>| {
        let tx = tx.clone();
        async move {
            let name = account(&headers);
            tx.send((name, body.clone())).unwrap();
            if body["input"] == "all" {
                return (
                    StatusCode::TOO_MANY_REQUESTS,
                    [("retry-after", "90")],
                    Json(json!({"last":name})),
                )
                    .into_response();
            }
            if name == "first" {
                return StatusCode::TOO_MANY_REQUESTS.into_response();
            }
            Json(json!({"account":name})).into_response()
        }
    });
    let app = Router::new()
        .route("/responses", route.clone())
        .route("/alpha/search", route);
    let service = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    let ask = |path: &str, input: &str| {
        client
            .post(format!("{url}/v1/{path}"))
            .json(&json!({"model":"gpt-6-sol","input":input}))
    };
    let response = ask("responses", "retry").send().await.unwrap();
    assert_eq!(response.status(), 200);
    let (a, original) = rx.try_recv().unwrap();
    let (b, retried) = rx.try_recv().unwrap();
    assert_eq!((a, b), ("first", "second"));
    assert_eq!(original, retried);
    let response = ask("alpha/search", "all").send().await.unwrap();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "90");
    assert_eq!(response.json::<Value>().await.unwrap()["last"], "first");
    assert_eq!(rx.try_recv().unwrap().0, "second");
    assert_eq!(rx.try_recv().unwrap().0, "first");
    let waiting = ask("responses", "blocked").send().await.unwrap();
    assert_eq!(waiting.status(), 429);
    assert!(
        waiting.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            <= 90
    );
    assert!(rx.try_recv().is_err());
    service.abort();
}

#[tokio::test]
async fn http_429_body_only_reset_blocks_the_login_until_recovery() {
    let h = Homes::setup();
    h.run(&["set-priority", "one", "100"], true);
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_process, url, client) = h.start(&upstream).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let app = Router::new().route(
        "/responses",
        post(move |headers: HeaderMap| {
            let name = account(&headers);
            tx.send(name).unwrap();
            async move {
                if name == "first" {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({
                            "error": {"type":"usage_limit_reached", "resets_at":4102444800_u64}
                        })),
                    )
                        .into_response();
                }
                Json(json!({"account":name})).into_response()
            }
        }),
    );
    let service = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    for _ in 0..2 {
        let result: Value = client
            .post(format!("{url}/v1/responses"))
            .json(&json!({"model":"gpt-6-sol","input":"ask"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["account"], "second");
    }
    assert_eq!(rx.try_recv().unwrap(), "first");
    assert_eq!(rx.try_recv().unwrap(), "second");
    assert_eq!(rx.try_recv().unwrap(), "second");
    assert!(rx.try_recv().is_err());
    service.abort();
}

type Upstream = WebSocketStream<tokio::net::TcpStream>;

async fn accept_login(listener: &TcpListener, expected: &'static str) -> Upstream {
    let (io, _) = listener.accept().await.unwrap();
    #[allow(clippy::result_large_err)]
    let callback = move |request: &Request, response| {
        assert_eq!(account(request.headers()), expected);
        Ok(response)
    };
    accept_hdr_async(io, callback).await.unwrap()
}

async fn receive<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    peer: &mut WebSocketStream<S>,
) -> Value {
    let msg = peer.next().await.unwrap().unwrap();
    serde_json::from_str(msg.to_text().unwrap()).unwrap()
}

async fn send<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    peer: &mut WebSocketStream<S>,
    value: &Value,
) {
    peer.send(Message::Text(value.to_string())).await.unwrap();
}

#[tokio::test]
async fn websocket_changes_login_at_98_or_on_early_429_and_rebuilds_previous_input() {
    for early_rejection in [false, true] {
        let h = Homes::setup();
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_process, url, _client) = h.start(&upstream).await;
        let scenario = async {
            let (mut cli, _) =
                connect_async(format!("{}/v1/responses", url.replace("http://", "ws://")))
                    .await
                    .unwrap();
            let initial = json!({"type":"response.create","model":"gpt-6-sol","input":[{"role":"user","content":"read it"}]});
            send(&mut cli, &initial).await;
            let mut first = accept_login(&upstream, "first").await;
            assert_eq!(receive(&mut first).await, initial);
            let percent = if early_rejection { 97.99 } else { 98.0 };
            let limits = json!({"type":"codex.rate_limits","rate_limits":{
                "primary":{"used_percent":100,"window_minutes":300,"reset_at":4102444900_u64},
                "secondary":{"used_percent":percent,"window_minutes":10080,"reset_at":4102444800_u64}
            }});
            let item = json!({"type":"function_call","id":"fc_abc","call_id":"call_1","name":"read","arguments":"{}"});
            let mut events = vec![
                json!({"type":"response.output_item.done","item":item}),
                json!({"type":"response.completed","response":{"id":"resp_1","output":[]}}),
            ];
            // A snapshot may arrive while streaming or just after completion.
            events.insert(if early_rejection { 0 } else { 2 }, limits);
            for event in events {
                send(&mut first, &event).await;
                assert_eq!(receive(&mut cli).await, event);
            }
            let tool = json!({"type":"function_call_output","call_id":"call_1","output":"result"});
            let follow = json!({"type":"response.create","model":"gpt-6-sol","previous_response_id":"resp_1","input":[tool]});
            send(&mut cli, &follow).await;
            if early_rejection {
                assert_eq!(receive(&mut first).await, follow);
                send(&mut first,&json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","resets_at":4102444800_u64}})).await;
            }
            let mut second = accept_login(&upstream, "second").await;
            let rebuilt = receive(&mut second).await;
            assert!(rebuilt.get("previous_response_id").is_none());
            assert_eq!(
                rebuilt["input"],
                json!([
                    initial["input"][0],
                    {"type":"function_call","call_id":"call_1","name":"read","arguments":"{}"},
                    tool
                ])
            );
            let completed =
                json!({"type":"response.completed","response":{"id":"resp_2","output":[]}});
            send(&mut second, &completed).await;
            assert_eq!(receive(&mut cli).await, completed);
            let next = json!({"type":"response.create","model":"gpt-6-sol","previous_response_id":"resp_2","input":[{"type":"compaction_trigger"}]});
            send(&mut cli, &next).await;
            assert_eq!(receive(&mut second).await, next);
            let list = h.run(&["list"], true);
            assert!(
                list.lines()
                    .any(|r| r.contains("二") && r.contains("稼働中"))
            );
            assert!(
                list.lines()
                    .any(|r| r.contains("one") && r.contains("リセット待ち"))
            );
        };
        timeout(Duration::from_secs(10), scenario)
            .await
            .expect("handoff timed out");
    }
}

#[tokio::test]
async fn websocket_never_replays_a_partial_answer_or_tool_call() {
    let h = Homes::setup();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (_process, url, _client) = h.start(&upstream).await;
    let scenario = async {
        let (mut cli, _) =
            connect_async(format!("{}/v1/responses", url.replace("http://", "ws://")))
                .await
                .unwrap();
        let mut first = None;
        for output in [
            json!({"type":"response.output_text.delta","delta":"partial"}),
            json!({"type":"response.output_item.done","item":{"type":"function_call","name":"run","call_id":"call_1"}}),
        ] {
            let request = json!({"type":"response.create","model":"gpt-6-sol","input":[]});
            send(&mut cli, &request).await;
            if first.is_none() {
                first = Some(accept_login(&upstream, "first").await);
            }
            let server = first.as_mut().unwrap();
            assert_eq!(receive(server).await, request);
            for event in [
                output,
                json!({"type":"error","status":429,"error":{"type":"usage_limit_reached"}}),
            ] {
                send(server, &event).await;
                assert_eq!(receive(&mut cli).await, event);
            }
        }
        assert!(
            timeout(Duration::from_millis(150), upstream.accept())
                .await
                .is_err()
        );
    };
    timeout(Duration::from_secs(6), scenario).await.unwrap();
}
