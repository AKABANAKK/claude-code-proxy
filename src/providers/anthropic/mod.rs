//! Anthropic passthrough backend.
//!
//! Unlike the other providers, this one performs no translation. Claude Code already
//! speaks the Anthropic Messages API and, when pointed at a custom base URL, forwards
//! its own subscription credentials (`Authorization: Bearer sk-ant-oat...`) plus the
//! `anthropic-beta` flags that drive prompt caching. So the correct behavior is a
//! transparent reverse proxy: relay the original body bytes and headers to
//! api.anthropic.com and stream the response straight back. Registered accounts can
//! replace the forwarded credentials; the cache-keyed request prefix is preserved.

mod account_relay;
#[cfg(test)]
mod account_tests;
mod account_usage;
pub mod accounts;
pub mod accounts_cli;
pub mod pool;
pub mod ratelimit;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::Value;

use crate::anthropic::error::json_error;
use crate::anthropic::schema::MessagesRequest;
use crate::logging::create_logger;
use crate::provider::{CliHandlers, Provider, RequestContext};
use crate::providers::translate_shared::wrap_reasoning;
use crate::registry::{ANTHROPIC_STYLE_ALIASES, CLAUDE_CODE_MODEL_IDS};

/// Rewrite an outgoing Anthropic request body so it survives a mid-conversation switch
/// away from the codex backend.
///
/// Claude Code stores the codex backend's reconstructed reasoning as `thinking` blocks
/// carrying an empty signature. Anthropic rejects those on replay (400
/// `Invalid signature in thinking block`), so every post-switch turn would otherwise pay
/// a failed round-trip plus Claude Code's strip-and-retry. A native Anthropic turn does
/// carry prior-turn reasoning forward, so instead of dropping it we convert each
/// signature-less `thinking` block into a tagged `text` block: Anthropic accepts text
/// without a signature and the reasoning stays in context. Genuine Anthropic reasoning
/// (a non-empty signature) is left untouched.
///
/// Returns rewritten bytes only when something changed; `None` forwards the body
/// verbatim, keeping the byte-identical cache prefix for pure-Anthropic conversations.
fn sanitize_anthropic_request(raw: &[u8], body: &MessagesRequest, req_id: &str) -> Option<Vec<u8>> {
    detect_hosted_web_search_regression(body, req_id);

    // The server already parsed the request. Only parse the original bytes again
    // when rewriting, so unknown message fields survive and normal requests stay cheap.
    let needs_rewrite = body.messages.iter().any(|message| {
        message.role == "assistant"
            && message
                .content
                .as_array()
                .is_some_and(|blocks| blocks.iter().any(is_unsigned_thinking))
    });
    if !needs_rewrite {
        return None;
    }

    let mut doc: Value = serde_json::from_slice(raw).ok()?;
    let obj = doc.as_object_mut()?;
    let messages = obj.get_mut("messages")?.as_array_mut()?;
    let mut changed = false;
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for block in content.iter_mut() {
            changed |= rehydrate_unsigned_thinking(block);
        }
    }

    changed.then(|| serde_json::to_vec(&doc).unwrap_or_else(|_| raw.to_vec()))
}

/// Convert one signature-less `thinking` block into a tagged `text` block in place.
/// Returns whether the block was rewritten.
fn rehydrate_unsigned_thinking(block: &mut Value) -> bool {
    if !is_unsigned_thinking(block) {
        return false;
    }
    let reasoning = block.get("thinking").and_then(Value::as_str).unwrap_or("");
    *block = serde_json::json!({
        "type": "text",
        "text": wrap_reasoning(reasoning),
    });
    true
}

fn is_unsigned_thinking(block: &Value) -> bool {
    let signed = block
        .get("signature")
        .and_then(Value::as_str)
        .is_some_and(|sig| !sig.is_empty());
    block.get("type").and_then(Value::as_str) == Some("thinking") && !signed
}

/// Regression tripwire. Claude Code drives its `WebSearch` tool through an isolated,
/// history-free inner call, so the hosted `web_search_20250305` tool and its
/// reconstructed `server_tool_use` / `web_search_tool_result` blocks never appear in the
/// outer transcript. If that ever changes (hosted web search reaching a request that
/// already carries assistant history), those blocks would ride the transcript across a
/// model switch and this warning flags it so the assumption can be re-checked.
fn detect_hosted_web_search_regression(body: &MessagesRequest, req_id: &str) {
    let has_assistant_history = body.messages.iter().any(|m| m.role == "assistant");
    let hosted_tool = body
        .extra
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|ts| {
            ts.iter()
                .any(|t| t.get("type").and_then(Value::as_str) == Some("web_search_20250305"))
        });
    let reconstructed_block = body.messages.iter().any(|m| {
        m.content.as_array().is_some_and(|blocks| {
            blocks.iter().any(|b| {
                matches!(
                    b.get("type").and_then(Value::as_str),
                    Some("server_tool_use") | Some("web_search_tool_result")
                )
            })
        })
    });

    if (hosted_tool && has_assistant_history) || reconstructed_block {
        let mut fields = serde_json::Map::new();
        fields.insert("reqId".into(), Value::String(req_id.to_string()));
        fields.insert("hostedWebSearchTool".into(), Value::Bool(hosted_tool));
        fields.insert(
            "reconstructedSearchBlock".into(),
            Value::Bool(reconstructed_block),
        );
        create_logger("anthropic").warn("hosted_web_search_in_history", Some(fields));
    }
}

/// Request headers that must not be forwarded to the upstream. Hop-by-hop headers are
/// connection-scoped; `content-length` is recomputed by the client from the body; and
/// `accept-encoding` is dropped so the upstream answers with an identity encoding
/// (this build of reqwest does not decompress, so forwarding a compressed body under a
/// stale `content-encoding` would corrupt it).
fn is_stripped_request_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "accept-encoding"
    )
}

/// Response headers that must not be relayed back to Claude Code. Hop-by-hop and
/// framing headers are re-derived by axum for the streamed body; `content-encoding`
/// is dropped for symmetry with the identity request above.
fn is_stripped_response_header(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
            | "content-encoding"
    )
}

pub struct AnthropicProvider {
    base_url: String,
    accounts: account_relay::AccountRelay,
}

/// Marks an upstream 429 so diagnostics can distinguish it from a local pool rejection.
#[derive(Clone, Default)]
pub(crate) struct UpstreamRateLimit {
    pub(crate) attempted_accounts: Vec<String>,
}

impl UpstreamRateLimit {
    pub(crate) fn account(&self) -> Option<&str> {
        self.attempted_accounts.last().map(String::as_str)
    }

    pub(crate) fn attempt_count(&self) -> usize {
        // Without a registered account, the caller's credentials were used once.
        self.attempted_accounts.len().max(1)
    }
}

fn new_upstream_client() -> Result<reqwest::Client, reqwest::Error> {
    // Each upstream attempt owns its client so separate requests never share
    // a pooled connection, including concurrent HTTP/2 streams.
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
}

impl AnthropicProvider {
    pub fn new() -> Self {
        Self {
            base_url: crate::config::anthropic_base_url(),
            accounts: account_relay::AccountRelay::new(),
        }
    }

    async fn relay(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        let RequestContext {
            req_id,
            traffic,
            monitor,
            passthrough,
            ..
        } = ctx;
        let Some(passthrough) = passthrough else {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "api_error",
                "anthropic passthrough is missing the original request",
            );
        };

        let url = format!("{}{}", self.base_url, passthrough.path_and_query);
        let mut headers = axum::http::HeaderMap::with_capacity(passthrough.headers.len());
        for (name, value) in passthrough.headers.iter() {
            if is_stripped_request_header(name.as_str()) {
                continue;
            }
            headers.append(name.clone(), value.clone());
        }

        if let Some(monitor) = monitor.as_ref() {
            monitor.upstream_started(&req_id);
        }

        // Rehydrate signature-less codex `thinking` blocks so a mid-conversation switch
        // to Anthropic does not 400. Unchanged bodies are forwarded verbatim.
        let outgoing = match sanitize_anthropic_request(&passthrough.raw_body, &body, &req_id) {
            Some(bytes) => reqwest::Body::from(bytes),
            None => reqwest::Body::from(passthrough.raw_body),
        };
        drop(body);

        let client = match new_upstream_client() {
            Ok(client) => client,
            Err(err) => {
                return account_relay::upstream_error(
                    err,
                    &req_id,
                    None,
                    std::time::Duration::ZERO,
                );
            }
        };
        let upstream = self
            .accounts
            .send(
                client.post(&url).headers(headers).body(outgoing),
                &req_id,
                traffic.as_deref(),
            )
            .await;

        match upstream {
            Ok(mut upstream) => {
                let status = upstream.status();
                let rate_limit = (status == StatusCode::TOO_MANY_REQUESTS).then(|| {
                    upstream
                        .extensions_mut()
                        .remove::<UpstreamRateLimit>()
                        .unwrap_or_default()
                });
                let mut out_headers =
                    axum::http::HeaderMap::with_capacity(upstream.headers().len());
                for (name, value) in upstream.headers() {
                    if is_stripped_response_header(name.as_str()) {
                        continue;
                    }
                    out_headers.append(name.clone(), value.clone());
                }
                let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
                *response.status_mut() = status;
                *response.headers_mut() = out_headers;
                if let Some(rate_limit) = rate_limit {
                    response.extensions_mut().insert(rate_limit);
                }
                response
            }
            Err(response) => response,
        }
    }
}

impl Default for AnthropicProvider {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Provider for AnthropicProvider {
    fn name(&self) -> &'static str {
        "anthropic"
    }

    fn supported_models(&self) -> Vec<String> {
        ANTHROPIC_STYLE_ALIASES
            .iter()
            .chain(CLAUDE_CODE_MODEL_IDS)
            .map(|alias| (*alias).to_string())
            .collect()
    }

    fn cli(&self) -> &'static dyn CliHandlers {
        &ANTHROPIC_CLI
    }

    async fn initialize(&self) {
        self.accounts.initialize(&self.base_url).await;
    }

    async fn handle_messages(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        if let Some(monitor) = &ctx.monitor {
            let speed = body.extra.get("speed").and_then(Value::as_str);
            monitor.fast_mode_selected(&ctx.req_id, crate::monitor::FastMode::from_wire(speed));
        }
        self.relay(body, ctx).await
    }

    async fn handle_count_tokens(&self, body: MessagesRequest, ctx: RequestContext) -> Response {
        self.relay(body, ctx).await
    }
}

pub struct AnthropicCli;
pub static ANTHROPIC_CLI: AnthropicCli = AnthropicCli;

impl CliHandlers for AnthropicCli {
    fn login(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "The Claude backend reuses Claude Code's own login; no separate authentication is required"
        )
    }
    fn device(&self) -> anyhow::Result<()> {
        anyhow::bail!(
            "The Claude backend reuses Claude Code's own login; no separate authentication is required"
        )
    }
    fn status(&self) -> anyhow::Result<()> {
        println!("Claude backend: transparent passthrough to api.anthropic.com");
        println!("Auth: forwarded from Claude Code (no proxy credentials stored)");
        Ok(())
    }
    fn logout(&self) -> anyhow::Result<()> {
        println!("Claude backend stores no credentials; nothing to remove");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::translate_shared::{REASONING_CLOSE, REASONING_OPEN};

    #[test]
    fn strips_hop_by_hop_and_encoding_from_request() {
        assert!(is_stripped_request_header("host"));
        assert!(is_stripped_request_header("content-length"));
        assert!(is_stripped_request_header("accept-encoding"));
        assert!(is_stripped_request_header("connection"));
        // credentials and cache-relevant headers must survive
        assert!(!is_stripped_request_header("authorization"));
        assert!(!is_stripped_request_header("anthropic-beta"));
        assert!(!is_stripped_request_header("anthropic-version"));
        assert!(!is_stripped_request_header("content-type"));
    }

    #[test]
    fn strips_framing_from_response() {
        assert!(is_stripped_response_header("content-length"));
        assert!(is_stripped_response_header("content-encoding"));
        assert!(is_stripped_response_header("transfer-encoding"));
        // rate-limit and request-id headers must reach Claude Code
        assert!(!is_stripped_response_header("content-type"));
        assert!(!is_stripped_response_header("request-id"));
        assert!(!is_stripped_response_header(
            "anthropic-ratelimit-requests-remaining"
        ));
    }

    #[test]
    fn provider_reports_name_and_models() {
        let provider = AnthropicProvider::new();
        assert_eq!(provider.name(), "anthropic");
        let models = provider.supported_models();
        for model in ["opus", "claude-opus-5-6", "claude-sonnet-5-6"] {
            assert!(models.iter().any(|name| name == model));
        }
    }

    fn parse(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    fn parse_request(bytes: &[u8]) -> MessagesRequest {
        serde_json::from_slice(bytes).unwrap()
    }

    #[test]
    fn unsigned_thinking_becomes_tagged_text() {
        let body = serde_json::json!({
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "codex reasoning", "signature": ""},
                    {"type": "text", "text": "391"}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let out =
            sanitize_anthropic_request(&raw, &parse_request(&raw), "req1").expect("should rewrite");
        let doc = parse(&out);
        let blocks = doc["messages"][1]["content"].as_array().unwrap();
        // the thinking block is gone, replaced by tagged text; the real answer survives
        assert!(blocks.iter().all(|b| b["type"] != "thinking"));
        let tagged = blocks[0]["text"].as_str().unwrap();
        assert!(tagged.starts_with(REASONING_OPEN), "{tagged}");
        assert!(tagged.contains("codex reasoning"), "{tagged}");
        assert!(tagged.ends_with(REASONING_CLOSE), "{tagged}");
        assert_eq!(blocks[1]["text"], "391");
    }

    #[test]
    fn signed_thinking_is_forwarded_verbatim() {
        // A genuine Anthropic reasoning block (non-empty signature) must not be touched,
        // so a pure-Anthropic conversation keeps its byte-identical cache prefix.
        let body = serde_json::json!({
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "opus reasoning", "signature": "abc123"}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        assert!(sanitize_anthropic_request(&raw, &parse_request(&raw), "req2").is_none());
    }

    #[test]
    fn missing_signature_is_treated_as_unsigned() {
        let body = serde_json::json!({
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "r"}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let out =
            sanitize_anthropic_request(&raw, &parse_request(&raw), "req3").expect("should rewrite");
        assert_eq!(parse(&out)["messages"][0]["content"][0]["type"], "text");
    }

    #[test]
    fn plain_request_is_forwarded_verbatim() {
        let body = serde_json::json!({
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": [{"type": "text", "text": "hello"}]}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        assert!(sanitize_anthropic_request(&raw, &parse_request(&raw), "req4").is_none());
    }

    #[test]
    fn rewrite_is_deterministic() {
        let body = serde_json::json!({
            "messages": [
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "same", "signature": ""}
                ]}
            ]
        });
        let raw = serde_json::to_vec(&body).unwrap();
        let request = parse_request(&raw);
        let a = sanitize_anthropic_request(&raw, &request, "r").unwrap();
        let b = sanitize_anthropic_request(&raw, &request, "r").unwrap();
        assert_eq!(
            a, b,
            "rewrite must be byte-stable to preserve the cache prefix"
        );
    }

    #[test]
    fn non_json_body_is_forwarded_verbatim() {
        let request = parse_request(
            br#"{"messages":[{"role":"assistant","content":[{"type":"thinking"}]}]}"#,
        );
        assert!(sanitize_anthropic_request(b"not json", &request, "req5").is_none());
    }

    #[test]
    fn rewrite_preserves_unknown_fields_and_handles_escaped_block_types() {
        let raw = br#"{
            "model": "claude-original",
            "unknown_root": {"keep": true},
            "messages": [
                {"role": "user", "unknown_message": 1, "content": [
                    {"type": "thinking", "thinking": "user block stays unchanged"}
                ]},
                {"role": "assistant", "unknown_message": {"keep": 2}, "content": [
                    {"type": "th\u0069nking", "thinking": "reasoning", "signature": ""},
                    {"type": "thinking", "thinking": "signed", "signature": "sig", "extra": 3},
                    {"type": "text", "text": "answer", "extra": 4}
                ]}
            ]
        }"#;
        let mut request = parse_request(raw);
        request.model = Some("normalized-model".to_string());
        let mut expected = parse(raw);
        expected["messages"][1]["content"][0] = serde_json::json!({
            "type": "text", "text": wrap_reasoning("reasoning")
        });
        let output = sanitize_anthropic_request(raw, &request, "escaped").unwrap();
        assert_eq!(parse(&output), expected);
    }

    #[test]
    fn non_string_signatures_are_treated_as_unsigned() {
        for signature in [Value::Null, Value::Bool(false), serde_json::json!(123)] {
            let raw = serde_json::to_vec(&serde_json::json!({
                "messages": [{"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "reasoning", "signature": signature}
                ]}]
            }))
            .unwrap();
            let out = sanitize_anthropic_request(&raw, &parse_request(&raw), "signature").unwrap();
            assert_eq!(
                parse(&out)["messages"][0]["content"][0],
                serde_json::json!({
                    "type": "text", "text": wrap_reasoning("reasoning")
                })
            );
        }
    }
}
