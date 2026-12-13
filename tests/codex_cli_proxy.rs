//! Exercise the Codex CLI entry point with an isolated home and a loopback upstream.
use std::{
    net::SocketAddr,
    process::{Child, Command, Stdio},
    time::Duration,
};

use axum::{Json, Router, http::HeaderMap, routing::post};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async, connect_async,
    tungstenite::{Message, client::IntoClientRequest, handshake::server::Request},
};

const WAIT: Duration = Duration::from_secs(10);

fn command(home: &TempDir) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_claude-code-proxy"));
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("CODEX_HOME", home.path())
        .env("CCP_CONFIG_DIR", home.path())
        .env("XDG_STATE_HOME", home.path())
        .env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .arg("codex");
    cmd
}

struct Proxy {
    child: Child,
    home: TempDir,
    port: u16,
    http: reqwest::Client,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proxy {
    async fn start(addr: SocketAddr) -> Self {
        let home = TempDir::new().unwrap();
        std::fs::write(
            home.path().join("auth.json"),
            r#"{"tokens":{"access_token":"fixture-token","refresh_token":"fixture-refresh","account_id":"fixture-id"}}"#,
        )
        .unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let child = command(&home)
            .env(
                "CCP_CODEX_BASE_URL",
                format!("http://{addr}/backend-api/codex/responses"),
            )
            .args(["serve", "--port", &port.to_string(), "--no-monitor"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let mut proxy = Self {
            child,
            home,
            port,
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(WAIT)
                .build()
                .unwrap(),
        };
        for _ in 0..150 {
            assert!(proxy.child.try_wait().unwrap().is_none(), "proxy exited");
            if proxy.http.get(proxy.url("/healthz")).send().await.is_ok() {
                return proxy;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("proxy failed to start");
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    fn ws_request(&self) -> Request {
        let mut req = format!("ws://127.0.0.1:{}/v1/responses", self.port)
            .into_client_request()
            .unwrap();
        let headers = req.headers_mut();
        headers.insert("authorization", "Bearer client".parse().unwrap());
        headers.insert("chatgpt-account-id", "client-id".parse().unwrap());
        headers.insert("cookie", "client-cookie".parse().unwrap());
        headers.insert("session-id", "session-1".parse().unwrap());
        req
    }

    async fn get(&self, path: &str) -> Value {
        self.http
            .get(self.url(path))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap()
    }
}

fn check_auth(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], "Bearer fixture-token");
    assert_eq!(headers["chatgpt-account-id"], "fixture-id");
    assert_eq!(headers["session-id"], "session-1");
    assert!(!headers.contains_key("cookie"));
}

#[test]
fn profile_selects_loopback_responses_without_credentials() {
    let home = TempDir::new().unwrap();
    let defaults = command(&home)
        .env("PORT", "18765")
        .arg("profile")
        .output()
        .unwrap();
    assert!(defaults.status.success());
    assert!(
        String::from_utf8(defaults.stdout)
            .unwrap()
            .contains("http://127.0.0.1:18766/v1")
    );
    let output = command(&home)
        .env("CCP_BIND_ADDRESS", "0.0.0.0")
        .args(["profile", "--port", "23456"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let profile = String::from_utf8(output.stdout).unwrap();
    assert!(profile.starts_with("model_provider = \"ccp\""));
    assert!(profile.contains("[model_providers.ccp]"));
    assert!(profile.contains("base_url = \"http://127.0.0.1:23456/v1\""));
    assert!(profile.contains("supports_websockets = true"));
    assert!(profile.contains("supports_standalone_web_search = true"));
    assert!(profile.contains("capabilities.remote_compaction = \"v2\""));
    assert!(!profile.contains("api_key"));
    assert!(
        !command(&home)
            .env("CCP_BIND_ADDRESS", "192.0.2.1")
            .arg("profile")
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[tokio::test]
async fn search_uses_the_codex_login_and_preserves_the_upstream_result() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy::start(upstream.local_addr().unwrap()).await;
    let models = proxy.get("/v1/models").await;
    let data = models["data"].as_array().unwrap();
    assert!(data.iter().any(|m| m["id"] == "gpt-6-sol"));
    assert!(
        data.iter()
            .all(|m| m["display_name"].as_str().unwrap().ends_with("(codex)"))
    );
    let body = json!({
        "id":"search_1", "model":"gpt-6-sol", "max_output_tokens":100,
        "commands":{"search_query":[{"q":"example.org"}]},
        "settings":{"external_web_access":true,"allowed_callers":["direct"]}
    });
    let expected = body.clone();
    let route = post(
        move |headers: HeaderMap, Json(input): Json<Value>| async move {
            check_auth(&headers);
            assert_eq!(headers["accept"], "application/json");
            assert_eq!(input, expected);
            Json(json!({"output":"https://example.org/","encrypted_output":"opaque"}))
        },
    );
    let app = Router::new().route("/backend-api/codex/alpha/search", route);
    let server = tokio::spawn(async move { axum::serve(upstream, app).await.unwrap() });
    let response = proxy
        .http
        .post(proxy.url("/v1/alpha/search"))
        .bearer_auth("client")
        .header("chatgpt-account-id", "client-id")
        .header("cookie", "client-cookie")
        .header("session-id", "session-1")
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let output: Value = response.json().await.unwrap();
    assert_eq!(output["output"], "https://example.org/");
    assert_eq!(output["encrypted_output"], "opaque");
    server.abort();
}

async fn receive<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
) -> Value {
    let message = ws.next().await.unwrap().unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn one_upstream_websocket_preserves_deltas_tools_compaction_and_errors() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy::start(upstream.local_addr().unwrap()).await;
    let exchange = async {
        let (mut client, _) = connect_async(proxy.ws_request()).await.unwrap();
        let warmup = json!({"type":"response.create","generate":false,
            "model":"gpt-6.2-sol","service_tier":"priority","input":[]});
        client
            .send(Message::Text(warmup.to_string()))
            .await
            .unwrap();
        let (socket, _) = upstream.accept().await.unwrap();
        #[allow(clippy::result_large_err)]
        let mut server = accept_hdr_async(socket, |req: &Request, response| {
            check_auth(req.headers());
            assert_eq!(req.uri().path(), "/backend-api/codex/responses");
            assert!(
                req.headers()["openai-beta"]
                    .to_str()
                    .unwrap()
                    .contains("responses_websockets")
            );
            Ok(response)
        })
        .await
        .unwrap();
        assert_eq!(receive(&mut server).await, warmup);
        assert_eq!(
            proxy.get("/monitor").await["snapshot"]["active"][0]["fast"],
            "fast"
        );
        let ready = json!({"type":"response.completed","response":{"id":"resp_1","output":[]}});
        server.send(Message::Text(ready.to_string())).await.unwrap();
        assert_eq!(receive(&mut client).await, ready);

        let follow_up = json!({"type":"response.create","model":"gpt-6.2-sol","previous_response_id":"resp_1",
            "service_tier":"ultrafast",
            "input":[{"type":"function_call_output","call_id":"call_1","output":"done"}]});
        client
            .send(Message::Text(follow_up.to_string()))
            .await
            .unwrap();
        assert_eq!(receive(&mut server).await, follow_up);
        assert_eq!(
            proxy.get("/monitor").await["snapshot"]["active"][0]["fast"],
            "ultrafast"
        );
        let started = json!({"type":"response.created","response":{"id":"resp_2"}});
        server
            .send(Message::Text(started.to_string()))
            .await
            .unwrap();
        assert_eq!(receive(&mut client).await, started);
        let interrupt = json!({"type":"response.interrupt","response_id":"resp_2","mode":"discard_partial_items"});
        client
            .send(Message::Text(interrupt.to_string()))
            .await
            .unwrap();
        assert_eq!(receive(&mut server).await, interrupt);
        for event in [
            json!({"type":"response.output_text.delta","delta":"ok"}),
            json!({"type":"response.completed","response":{"id":"resp_2","usage":{"input_tokens":17,"output_tokens":2}}}),
            json!({"type":"response.interrupt.accepted","response_id":"resp_2"}),
        ] {
            server.send(Message::Text(event.to_string())).await.unwrap();
            assert_eq!(receive(&mut client).await, event);
        }

        let compact = json!({"type":"response.create","model":"gpt-6.2-sol","previous_response_id":"resp_2",
            "input":[{"type":"compaction_trigger"}]});
        client
            .send(Message::Text(compact.to_string()))
            .await
            .unwrap();
        assert_eq!(receive(&mut server).await, compact);
        assert!(
            proxy.get("/monitor").await["snapshot"]["active"][0]
                .get("fast")
                .is_none()
        );
        let error = json!({"type":"error","status":429,"error":{"type":"usage_limit_reached","message":"limit reached"}});
        server.send(Message::Text(error.to_string())).await.unwrap();
        assert_eq!(receive(&mut client).await, error);
        let monitor = proxy.get("/monitor").await;
        let recent = monitor["snapshot"]["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 3);
        assert!(recent[0].get("fast").is_none());
        assert_eq!(recent[1]["fast"], "ultrafast");
        assert_eq!(recent[2]["fast"], "fast");
        assert!(recent.iter().all(|row| row["session_id"] == "session-1"));
        assert!(
            recent
                .iter()
                .any(|row| row["input_tokens"] == 17 && row["output_tokens"] == 2)
        );
        assert!(recent.iter().any(|row| row["http_status"] == 429));
    };
    timeout(WAIT, exchange)
        .await
        .expect("WebSocket relay timed out");
}

#[tokio::test]
async fn client_bearer_cannot_replace_a_missing_local_login() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy::start(upstream.local_addr().unwrap()).await;
    std::fs::remove_file(proxy.home.path().join("auth.json")).unwrap();
    let body = json!({"type":"response.create","model":"gpt-6-sol","input":[]});
    for route in ["/v1/responses", "/v1/alpha/search"] {
        let response = proxy
            .http
            .post(proxy.url(route))
            .bearer_auth("client")
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "{route}");
    }
    timeout(WAIT, async {
        let (mut client, _) = connect_async(proxy.ws_request()).await.unwrap();
        client.send(Message::Text(body.to_string())).await.unwrap();
        let error = receive(&mut client).await;
        assert_eq!(error["status"], 401);
        assert_eq!(error["error"]["type"], "authentication_error");
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(100), upstream.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn invalid_or_cross_origin_requests_never_reach_the_login() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = Proxy::start(upstream.local_addr().unwrap()).await;
    let mut req = proxy.ws_request();
    req.headers_mut()
        .insert("origin", "https://example.org".parse().unwrap());
    let error = connect_async(req).await.unwrap_err();
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(res) if res.status() == 403)
    );
    let response = proxy
        .http
        .post(proxy.url("/v1/alpha/search"))
        .header("origin", "https://example.org")
        .json(&json!({"model":"gpt-6-sol"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let mut req = proxy.ws_request();
    req.headers_mut()
        .insert("sec-websocket-key", "invalid".parse().unwrap());
    let error = connect_async(req).await.unwrap_err();
    assert!(
        matches!(error, tokio_tungstenite::tungstenite::Error::Http(res) if res.status() == 400)
    );
    timeout(WAIT, async {
        let (mut client, _) = connect_async(proxy.ws_request()).await.unwrap();
        client
            .send(Message::Text(
                json!({"type":"response.create","model":"unknown"}).to_string(),
            ))
            .await
            .unwrap();
        assert_eq!(receive(&mut client).await["status"], 400);
    })
    .await
    .unwrap();
    assert!(
        timeout(Duration::from_millis(100), upstream.accept())
            .await
            .is_err()
    );
}
