//! Native Codex CLI routes. The proxy owns authentication on both transports.
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::State,
    response::{IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use http::{Request, StatusCode, header};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        handshake::server::create_response_with_body,
        protocol::{Role, WebSocketConfig},
    },
};
use uuid::Uuid;

use super::{
    AppState, RequestMonitorGuard, current_millis, log_routed_openai_request_completed,
    monitor_response_body, native_session_id, parse_native_json_body,
};
use crate::{
    config,
    logging::create_logger,
    monitor::{EndpointKind, MonitorHandle},
    openai_compat::MAX_OPENAI_REQUEST_BYTES,
    provider::RequestContext,
    providers::codex::{
        events,
        native::{
            CodexNativeBackend, NativeResponseObserver, openai_error, resolve_native_model,
            shape_native_request, validate_native_request_model,
        },
        websocket::{CodexWebSocketStream, WEBSOCKET_IDLE_TIMEOUT_MS},
    },
    session,
    traffic::{TrafficCaptureOptions, create_traffic_capture},
};

const IDLE: Duration = Duration::from_millis(WEBSOCKET_IDLE_TIMEOUT_MS);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
type Downstream = WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>;

fn start_request(
    session_id: Option<String>,
    monitor: Option<MonitorHandle>,
    endpoint: EndpointKind,
    model: &str,
    body: &Value,
) -> (RequestContext, RequestMonitorGuard) {
    let req_id = Uuid::new_v4().to_string();
    let session_seq = session::record_session_request(
        session_id.as_deref(),
        None,
        "codex",
        model,
        current_millis(),
    )
    .map(|s| s.seq);
    let traffic = create_traffic_capture(TrafficCaptureOptions {
        req_id: req_id.clone(),
        session_id: session_id.clone(),
        session_seq,
        provider: Some("codex".into()),
        state_dir_override: None,
    })
    .map(Arc::new);
    if let Some(monitor) = &monitor {
        let effort = body
            .pointer("/reasoning/effort")
            .and_then(Value::as_str)
            .map(str::to_owned);
        monitor.request_started(&req_id, session_id.clone(), session_seq, endpoint);
        monitor.provider_selected(&req_id, "codex", model, effort);
        monitor.model_resolved(&req_id, model);
        if let Some(capture) = &traffic {
            monitor.traffic_capture_path(&req_id, capture.root().to_path_buf());
        }
        monitor.upstream_started(&req_id);
    }
    if let Some(capture) = &traffic {
        capture.write_json("010-codex-request", body);
    }
    let guard = RequestMonitorGuard::new(monitor.clone(), req_id.clone());
    (
        RequestContext {
            req_id,
            session_id,
            session_seq,
            provider: "codex".into(),
            traffic,
            monitor,
            passthrough: None,
        },
        guard,
    )
}

pub(super) async fn search(State(state): State<Arc<AppState>>, req: Request<Body>) -> Response {
    let Some(backend) = &state.native_responses else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if req.headers().contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let session_id = native_session_id(req.headers());
    let Ok(bytes) = axum::body::to_bytes(req.into_body(), MAX_OPENAI_REQUEST_BYTES).await else {
        return openai_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request_error",
            "Search request is too large",
            None,
            Some("request_too_large"),
        );
    };
    let mut body = match parse_native_json_body(&bytes) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let model = match validate_native_request_model(&body) {
        Ok(model) => resolve_native_model(&model).0,
        Err(response) => return response,
    };
    body["model"] = Value::String(model.clone());
    let (ctx, guard) = start_request(
        session_id,
        state.monitor.clone(),
        EndpointKind::Search,
        &model,
        &body,
    );
    let started = Instant::now();
    let response = backend.search(&body, ctx).await;
    log_routed_openai_request_completed(
        &create_logger("server"),
        &guard.req_id,
        "search",
        "codex",
        Some(&model),
        response.status(),
        started,
    );
    monitor_response_body(response, guard)
}

pub(super) async fn upgrade(
    State(state): State<Arc<AppState>>,
    mut req: Request<Body>,
) -> Response {
    let Some(backend) = state.native_responses.clone() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // Browsers must not be able to spend a local Codex login via cross-site WebSockets.
    if req.headers().contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let valid_key = req
        .headers()
        .get(header::SEC_WEBSOCKET_KEY)
        .is_some_and(|key| {
            key.len() == 24 && STANDARD.decode(key).is_ok_and(|bytes| bytes.len() == 16)
        });
    if !valid_key || req.version() != http::Version::HTTP_11 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Ok(response) = create_response_with_body(&req, Body::empty) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let session_id = native_session_id(req.headers());
    let monitor = state.monitor.clone();
    let Some(upgraded) = req.extensions_mut().remove::<hyper::upgrade::OnUpgrade>() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    tokio::spawn(async move {
        let Ok(io) = upgraded.await else { return };
        let limits = WebSocketConfig {
            max_message_size: Some(MAX_OPENAI_REQUEST_BYTES),
            max_frame_size: Some(MAX_OPENAI_REQUEST_BYTES),
            ..Default::default()
        };
        let mut client =
            WebSocketStream::from_raw_socket(TokioIo::new(io), Role::Server, Some(limits)).await;
        if let Err((status, message)) = relay(&mut client, backend, session_id, monitor).await {
            let kind = match status {
                400 | 413 => "invalid_request_error",
                401 => "authentication_error",
                403 => "permission_error",
                429 => "rate_limit_error",
                _ => "api_error",
            };
            let frame = json!({
                "type": "error", "status": status,
                "error": { "message": message, "type": kind }
            });
            let _ = timeout(WRITE_TIMEOUT, client.send(Message::Text(frame.to_string()))).await;
        }
        let _ = timeout(WRITE_TIMEOUT, client.close(None)).await;
    });
    response
}

struct Turn {
    guard: RequestMonitorGuard,
    observer: NativeResponseObserver,
    model: String,
    started: Instant,
}

impl Turn {
    fn event(&mut self, text: &str) -> bool {
        let Ok(event) = serde_json::from_str::<Value>(text) else {
            return false;
        };
        let failure = events::classify_event_failure(&event);
        let terminal = failure.is_some()
            || matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.done" | "response.cancelled")
            );
        self.observer.websocket_event(event, text.len());
        if !terminal {
            return false;
        }
        let status = if let Some(failure) = failure {
            let status =
                StatusCode::from_u16(failure.client_status()).unwrap_or(StatusCode::BAD_GATEWAY);
            self.guard.failed(status, failure.message);
            self.observer.finish("failed");
            status
        } else {
            self.guard.completed(StatusCode::OK);
            self.observer.finish("complete");
            StatusCode::OK
        };
        log_routed_openai_request_completed(
            &create_logger("server"),
            &self.guard.req_id,
            "responses_websocket",
            "codex",
            Some(&self.model),
            status,
            self.started,
        );
        true
    }
}

type RelayError = (u16, &'static str);

async fn send_frame<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    socket: &mut WebSocketStream<S>,
    frame: Message,
) -> Result<(), RelayError> {
    timeout(WRITE_TIMEOUT, socket.send(frame))
        .await
        .map_err(|_| (504, "WebSocket write timed out"))?
        .map_err(|_| (502, "WebSocket write failed"))
}

struct Peer {
    socket: CodexWebSocketStream,
    lite: bool,
}

// One native client owns one upstream socket. Open it after the first create
// so the model selects the same transport headers as an HTTP request.
struct Relay {
    backend: Arc<CodexNativeBackend>,
    session_id: Option<String>,
    monitor: Option<MonitorHandle>,
    peer: Option<Peer>,
    active: Option<Turn>,
}

impl Relay {
    async fn client_message(&mut self, text: String) -> Result<(), RelayError> {
        let mut body: Value = serde_json::from_str(&text).map_err(|_| (400, "Invalid JSON"))?;
        match body["type"].as_str() {
            Some("response.create") if self.active.is_none() => (),
            // A completion may cross an interrupt in flight. Let the upstream
            // socket acknowledge the response ID even after a terminal event.
            Some("response.interrupt" | "response.cancel") => {
                if let Some(peer) = &mut self.peer {
                    return send_frame(&mut peer.socket, Message::Text(text)).await;
                }
                return Err((400, "No response to cancel"));
            }
            _ => return Err((400, "Expected one response.create at a time")),
        }
        let request = shape_native_request(&mut body, config::codex_full_lane())
            .map_err(|_| (400, "Missing or unsupported Codex model"))?;
        let lite = request.use_responses_lite;
        if self.peer.as_ref().is_some_and(|peer| peer.lite != lite) {
            return Err((400, "Reconnect before changing Responses transport mode"));
        }

        let started = Instant::now();
        let (ctx, mut guard) = start_request(
            self.session_id.clone(),
            self.monitor.clone(),
            EndpointKind::Responses,
            &request.model,
            &body,
        );
        let peer = match &mut self.peer {
            Some(peer) => peer,
            None => {
                let socket = self
                    .backend
                    .connect_socket(&ctx, lite)
                    .await
                    .map_err(|error| {
                        let status =
                            StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_GATEWAY);
                        let message = if status == StatusCode::UNAUTHORIZED {
                            "Codex authentication failed. Run codex login."
                        } else {
                            "Codex WebSocket handshake failed"
                        };
                        guard.failed(status, message.into());
                        (status.as_u16(), message)
                    })?;
                self.peer.insert(Peer { socket, lite })
            }
        };
        self.active = Some(Turn {
            guard,
            observer: NativeResponseObserver::websocket(ctx),
            model: request.model,
            started,
        });
        // Never retry a sent frame. Only the CLI knows how to rebuild its history.
        send_frame(&mut peer.socket, Message::Text(body.to_string())).await
    }
}

async fn relay(
    client: &mut Downstream,
    backend: Arc<CodexNativeBackend>,
    session_id: Option<String>,
    monitor: Option<MonitorHandle>,
) -> Result<(), RelayError> {
    let mut state = Relay {
        backend,
        session_id,
        monitor,
        peer: None,
        active: None,
    };
    loop {
        let next_upstream = async {
            match &mut state.peer {
                Some(peer) => peer.socket.next().await,
                None => std::future::pending().await,
            }
        };
        // Tungstenite responds to control frames locally on each leg.
        tokio::select! {
            incoming = client.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    config::with_request_snapshot(state.client_message(text)).await?;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => (),
                Some(Ok(Message::Close(_))) | None => return Ok(()),
                Some(Err(tokio_tungstenite::tungstenite::Error::Capacity(_))) => {
                    return Err((413, "WebSocket request is too large"));
                }
                _ => return Err((400, "Expected a JSON text frame")),
            },
            incoming = next_upstream => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if state.active.as_mut().is_some_and(|turn| turn.event(&text)) {
                        state.active = None;
                    }
                    send_frame(client, Message::Text(text)).await?;
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => (),
                Some(Ok(Message::Close(frame))) => {
                    send_frame(client, Message::Close(frame)).await?;
                    return Ok(());
                }
                _ => return Err((502, "Codex WebSocket disconnected")),
            },
            _ = tokio::time::sleep(IDLE) => return Ok(()),
        }
    }
}
