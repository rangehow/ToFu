//! Unified single-turn headless text completion through `tofu-server`'s shared
//! outbound network authority (`NativeNetworkBinding`, `docs/NETWORK.md`) and
//! `tofu-core-rs` protocol/stream decoders.
//!
//! Serves paper pipeline, podcast script generation, translation chunking,
//! My Day goal decomposition, and orchestration composition without direct
//! upstream HTTP bypasses in `tofu-front-host`.

use http::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use http::StatusCode;
use serde_json::{json, Map, Value};
use tofu_core_rs::stream::{self, StreamOutcome};
use tofu_core_rs::wire::Protocol;
use tofu_front_host::routes::execution::{
    HeadlessTextFuture, HeadlessTextRequest, HeadlessTextResponse, TaskExecutionFailure,
};

use super::NativeExecution;

/// Anthropic Messages API requires an explicit `max_tokens` integer in every
/// request body (protocol contract).
const ANTHROPIC_REQUIRED_MAX_TOKENS: u64 = 4096;

fn protocol_for_target(protocol: &str) -> Protocol {
    match protocol.trim().to_ascii_lowercase().as_str() {
        "anthropic" => Protocol::Anthropic,
        "responses" | "openai_responses" => Protocol::Responses,
        "gemini" | "google" => Protocol::Gemini,
        _ => Protocol::OpenAi,
    }
}

fn build_normalized_messages(
    system_prompt: Option<&str>,
    raw_messages: &[Value],
) -> (Option<String>, Vec<Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    if let Some(sys) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        system_parts.push(sys.to_owned());
    }
    let mut non_system = Vec::with_capacity(raw_messages.len());
    for msg in raw_messages {
        let role = msg
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .trim();
        let content = msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role.eq_ignore_ascii_case("system") {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                system_parts.push(trimmed.to_owned());
            }
        } else {
            let normalized_role = if role.eq_ignore_ascii_case("assistant") {
                "assistant"
            } else {
                "user"
            };
            non_system.push(json!({
                "role": normalized_role,
                "content": content,
            }));
        }
    }
    let combined_system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (combined_system, non_system)
}

fn build_provider_request(
    request: &HeadlessTextRequest,
    protocol: Protocol,
    wire_model: &str,
) -> Result<(String, HeaderMap, Vec<u8>), TaskExecutionFailure> {
    let base = request.target.base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(TaskExecutionFailure::new(
            StatusCode::BAD_REQUEST,
            "headless_text_missing_base_url",
            "Missing provider base URL",
            "Headless text target has an empty base_url.",
        ));
    }

    let (system_text, non_system) =
        build_normalized_messages(request.system_prompt.as_deref(), &request.messages);
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );

    for (name, value) in &request.target.extra_headers {
        let Ok(key) = HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        if matches!(
            key.as_str(),
            "host"
                | "content-length"
                | "connection"
                | "transfer-encoding"
                | "proxy-authorization"
                | "proxy-connection"
                | "upgrade"
        ) {
            continue;
        }
        if let Ok(val) = HeaderValue::from_str(value) {
            headers.append(key, val);
        }
    }

    let api_key = request.target.api_key.trim();
    let (url, body) = match protocol {
        Protocol::OpenAi => {
            if !api_key.is_empty() && !headers.contains_key(AUTHORIZATION) {
                if let Ok(val) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                    headers.insert(AUTHORIZATION, val);
                }
            }
            let mut msgs =
                Vec::with_capacity(non_system.len() + usize::from(system_text.is_some()));
            if let Some(sys) = system_text {
                msgs.push(json!({ "role": "system", "content": sys }));
            }
            msgs.extend(non_system);
            let mut body = Map::new();
            body.insert("model".into(), json!(wire_model));
            body.insert("messages".into(), Value::Array(msgs));
            body.insert("stream".into(), json!(false));
            if let Some(temp) = request.temperature {
                body.insert("temperature".into(), json!(temp));
            }
            if let Some(max_tokens) = request.max_output_tokens.filter(|&v| v > 0) {
                body.insert("max_tokens".into(), json!(max_tokens));
            }
            (
                tofu_core_utils::provider_endpoint::openai_chat(&request.target.base_url),
                Value::Object(body),
            )
        }
        Protocol::Anthropic => {
            if !headers.contains_key("anthropic-version") {
                headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
            }
            if !api_key.is_empty() && !headers.contains_key("x-api-key") {
                if let Ok(val) = HeaderValue::from_str(api_key) {
                    headers.insert("x-api-key", val);
                }
            }
            let mut body = Map::new();
            body.insert("model".into(), json!(wire_model));
            body.insert(
                "max_tokens".into(),
                json!(request
                    .max_output_tokens
                    .filter(|&v| v > 0)
                    .unwrap_or(ANTHROPIC_REQUIRED_MAX_TOKENS)),
            );
            if let Some(sys) = system_text {
                body.insert("system".into(), json!(sys));
            }
            body.insert("messages".into(), Value::Array(non_system));
            body.insert("stream".into(), json!(false));
            if let Some(temp) = request.temperature {
                body.insert("temperature".into(), json!(temp));
            }
            let url = if base.ends_with("/messages") {
                base.to_owned()
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            };
            (url, Value::Object(body))
        }
        Protocol::Responses => {
            if !api_key.is_empty() && !headers.contains_key(AUTHORIZATION) {
                if let Ok(val) = HeaderValue::from_str(&format!("Bearer {api_key}")) {
                    headers.insert(AUTHORIZATION, val);
                }
            }
            let mut body = Map::new();
            body.insert("model".into(), json!(wire_model));
            if let Some(sys) = system_text {
                body.insert("instructions".into(), json!(sys));
            }
            body.insert("input".into(), Value::Array(non_system));
            body.insert("stream".into(), json!(false));
            if let Some(temp) = request.temperature {
                body.insert("temperature".into(), json!(temp));
            }
            if let Some(max_tokens) = request.max_output_tokens.filter(|&v| v > 0) {
                body.insert("max_output_tokens".into(), json!(max_tokens));
            }
            let url = if base.ends_with("/responses") {
                base.to_owned()
            } else {
                format!("{base}/responses")
            };
            (url, Value::Object(body))
        }
        Protocol::Gemini => {
            if !api_key.is_empty() && !headers.contains_key("x-goog-api-key") {
                if let Ok(val) = HeaderValue::from_str(api_key) {
                    headers.insert("x-goog-api-key", val);
                }
            }
            let contents: Vec<Value> = non_system
                .into_iter()
                .map(|m| {
                    let role = if m.get("role").and_then(Value::as_str) == Some("assistant") {
                        "model"
                    } else {
                        "user"
                    };
                    let text = m.get("content").and_then(Value::as_str).unwrap_or_default();
                    json!({
                        "role": role,
                        "parts": [{ "text": text }],
                    })
                })
                .collect();
            let mut body = Map::new();
            body.insert("contents".into(), Value::Array(contents));
            if let Some(sys) = system_text {
                body.insert(
                    "systemInstruction".into(),
                    json!({ "parts": [{ "text": sys }] }),
                );
            }
            let mut gen_cfg = Map::new();
            if let Some(temp) = request.temperature {
                gen_cfg.insert("temperature".into(), json!(temp));
            }
            if let Some(max_tokens) = request.max_output_tokens.filter(|&v| v > 0) {
                gen_cfg.insert("maxOutputTokens".into(), json!(max_tokens));
            }
            if !gen_cfg.is_empty() {
                body.insert("generationConfig".into(), Value::Object(gen_cfg));
            }
            let model_path = wire_model.strip_prefix("models/").unwrap_or(wire_model);
            let url = if base.contains(":generateContent") {
                base.to_owned()
            } else if base.ends_with("/v1beta") || base.ends_with("/v1") {
                format!("{base}/models/{model_path}:generateContent")
            } else {
                format!("{base}/v1beta/models/{model_path}:generateContent")
            };
            (url, Value::Object(body))
        }
    };

    let payload = serde_json::to_vec(&body).map_err(|err| {
        TaskExecutionFailure::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "headless_text_serialize_failed",
            "Headless text request serialization failed",
            format!("Failed to serialize provider payload: {err}"),
        )
    })?;
    Ok((url, headers, payload))
}

fn extract_usage_tokens(usage: &Value) -> (i64, i64) {
    let input = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .or_else(|| usage.get("promptTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let output = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .or_else(|| usage.get("candidatesTokenCount"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    (input, output)
}

fn decode_json_completion(protocol: Protocol, raw: &Value) -> Result<(String, i64, i64), String> {
    match protocol {
        Protocol::Anthropic => {
            let mut text = String::new();
            if let Some(blocks) = raw.get("content").and_then(Value::as_array) {
                for block in blocks {
                    if block.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(part) = block.get("text").and_then(Value::as_str) {
                            text.push_str(part);
                        }
                    }
                }
            }
            let (in_tok, out_tok) = raw.get("usage").map(extract_usage_tokens).unwrap_or((0, 0));
            Ok((text, in_tok, out_tok))
        }
        Protocol::Responses => {
            let text = raw
                .get("output_text")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let mut out = String::new();
                    if let Some(items) = raw.get("output").and_then(Value::as_array) {
                        for item in items {
                            if let Some(content) = item.get("content").and_then(Value::as_array) {
                                for part in content {
                                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                                        out.push_str(t);
                                    }
                                }
                            }
                        }
                    }
                    out
                });
            let (in_tok, out_tok) = raw.get("usage").map(extract_usage_tokens).unwrap_or((0, 0));
            Ok((text, in_tok, out_tok))
        }
        Protocol::Gemini => {
            let mut text = String::new();
            if let Some(parts) = raw
                .get("candidates")
                .and_then(Value::as_array)
                .and_then(|c| c.first())
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
            }
            let (in_tok, out_tok) = raw
                .get("usageMetadata")
                .map(extract_usage_tokens)
                .unwrap_or((0, 0));
            Ok((text, in_tok, out_tok))
        }
        Protocol::OpenAi => {
            let choice = raw
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .ok_or_else(|| "OpenAI completion response is missing `choices`".to_owned())?;
            let content_val = choice
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| choice.get("text"));
            let text = match content_val {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(parts)) => {
                    let mut out = String::new();
                    for part in parts {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                    out
                }
                _ => String::new(),
            };
            let (in_tok, out_tok) = raw.get("usage").map(extract_usage_tokens).unwrap_or((0, 0));
            Ok((text, in_tok, out_tok))
        }
    }
}

fn decode_response_body(
    protocol: Protocol,
    logical_model: &str,
    max_tokens: Option<u64>,
    content_type: &str,
    bytes: &[u8],
) -> Result<(String, i64, i64), String> {
    let trimmed = std::str::from_utf8(bytes).unwrap_or_default().trim_start();
    let looks_sse = content_type
        .to_ascii_lowercase()
        .contains("text/event-stream")
        || trimmed.starts_with("data:")
        || trimmed.starts_with("event:");
    if looks_sse {
        let trace_id = format!("headless:{}", uuid::Uuid::new_v4());
        let outcome = stream::parse_request(
            protocol,
            logical_model,
            max_tokens.and_then(|v| i64::try_from(v).ok()),
            &trace_id,
            bytes,
        )
        .map_err(|err| format!("SSE completion parse error: {err}"))?;
        match outcome {
            StreamOutcome::Finished(done) => {
                let text = done
                    .message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let (in_tok, out_tok) = extract_usage_tokens(&Value::Object(done.usage));
                return Ok((text, in_tok, out_tok));
            }
            StreamOutcome::Raised(err) => {
                return Err(format!("Provider stream error: {}", err.message));
            }
        }
    }
    let raw: Value = serde_json::from_slice(bytes)
        .map_err(|err| format!("Provider returned invalid JSON: {err}"))?;
    decode_json_completion(protocol, &raw)
}

/// Typed failure for a non-success upstream provider response.
///
/// A rejected credential (Google `400 INVALID_ARGUMENT: Please pass a valid API
/// key`, OpenAI `401 invalid_api_key`, ...) is a non-retryable configuration
/// error; it carries its own code so callers stop retrying and mark the
/// provider unhealthy. Ordinary 400 request/payload errors remain gateway
/// errors and never trigger a provider cooldown.
fn upstream_failure(status: StatusCode, detail: &str) -> TaskExecutionFailure {
    if tofu_model_routing::health::is_credential_rejection_http_error(status.as_u16(), detail) {
        return TaskExecutionFailure::new(
            StatusCode::PRECONDITION_FAILED,
            "headless_text_credential_rejected",
            "Provider credential rejected",
            format!(
                "Upstream provider rejected the configured credential (HTTP {})",
                status.as_u16()
            ),
        );
    }
    let mapped = if status == StatusCode::TOO_MANY_REQUESTS
        || status == StatusCode::PAYMENT_REQUIRED
        || status == StatusCode::SERVICE_UNAVAILABLE
    {
        status
    } else {
        StatusCode::BAD_GATEWAY
    };
    TaskExecutionFailure::new(
        mapped,
        "headless_text_upstream_error",
        "Upstream provider error",
        format!("Upstream provider HTTP {}: {detail}", status.as_u16()),
    )
}

async fn wait_for_cancel(cancel: &mut Option<tokio::sync::watch::Receiver<bool>>) {
    match cancel {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            if rx.wait_for(|requested| *requested).await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

fn is_loopback_url(raw_url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(raw_url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.trim().to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    lower
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

fn build_direct_loopback_client(
    connect_timeout: std::time::Duration,
    read_timeout: std::time::Duration,
) -> Result<reqwest::Client, reqwest::Error> {
    tofu_front_host::ensure_tls_crypto_provider();
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(connect_timeout)
        .read_timeout(read_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
}

/// Loopback-only direct HTTP client matching `tofu_mcp::network::NetworkClient::exact`'s
/// connect and per-read timeouts (no total `.timeout()` cap so slow or streaming
/// local-model completions are not aborted while still making progress).
fn direct_loopback_client() -> Result<reqwest::Client, TaskExecutionFailure> {
    static LOOPBACK_CLIENT: std::sync::OnceLock<Result<reqwest::Client, String>> =
        std::sync::OnceLock::new();
    LOOPBACK_CLIENT
        .get_or_init(|| {
            build_direct_loopback_client(
                tofu_mcp::network::MCP_DEFAULT_TIMEOUT,
                tofu_mcp::network::MCP_DEFAULT_SSE_READ_TIMEOUT,
            )
            .map_err(|err| format!("Failed to build loopback HTTP client: {err}"))
        })
        .clone()
        .map_err(|detail| {
            TaskExecutionFailure::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "headless_text_client_failed",
                "Headless text HTTP client failed",
                detail,
            )
        })
}

impl NativeExecution {
    pub(super) fn execute_headless_text_impl(
        &self,
        owner_user_id: i64,
        mut request: HeadlessTextRequest,
    ) -> HeadlessTextFuture<'_> {
        Box::pin(async move {
            if request.cancel.as_ref().is_some_and(|rx| *rx.borrow()) {
                return Ok(None);
            }

            let logical_model = if request.target.model_id.trim().is_empty() {
                request.target.wire_model.clone()
            } else {
                request.target.model_id.clone()
            };
            let wire_model = if request.target.wire_model.trim().is_empty() {
                logical_model.clone()
            } else {
                request.target.wire_model.clone()
            };
            let protocol = protocol_for_target(&request.target.protocol);
            let (url, headers, payload) = build_provider_request(&request, protocol, &wire_model)?;
            let mut cancel_rx = request.cancel.take();

            let mut response = if is_loopback_url(&url) {
                let client = direct_loopback_client()?;
                let send_fut = client.post(&url).headers(headers).body(payload).send();
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => return Ok(None),
                    res = send_fut => res.map_err(|err| {
                        TaskExecutionFailure::new(
                            StatusCode::BAD_GATEWAY,
                            "headless_text_network_error",
                            "Upstream provider network error",
                            format!("Upstream local provider request failed: {err}"),
                        )
                    })?,
                }
            } else {
                if self
                    .compaction_storage
                    .as_ref()
                    .is_some_and(|(storage, _)| {
                        u64::try_from(owner_user_id).ok() != Some(storage.owner_id())
                    })
                {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::FORBIDDEN,
                        "headless_text_network_owner_mismatch",
                        "Headless text network owner mismatch",
                        "The provider network belongs to another owner.",
                    ));
                }
                let Some(network) = self.outbound_network() else {
                    return Err(TaskExecutionFailure::new(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "headless_text_network_unavailable",
                        "Headless text network unavailable",
                        "The native outbound network binding is unavailable.",
                    ));
                };
                let client = network.exact_client(Some("subscription".into()));
                let send_fut = client.send(&url, |http_client| {
                    http_client
                        .post(&url)
                        .headers(headers.clone())
                        .body(payload.clone())
                });
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => return Ok(None),
                    res = send_fut => res.map_err(|err| {
                        TaskExecutionFailure::new(
                            StatusCode::BAD_GATEWAY,
                            "headless_text_network_error",
                            "Upstream provider network error",
                            format!("Upstream provider request failed: {err}"),
                        )
                    })?,
                }
            };

            let status = response.status();
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let mut body_bytes = Vec::new();
            loop {
                let next = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel_rx) => {
                        drop(response);
                        return Ok(None);
                    }
                    chunk = response.chunk() => chunk,
                };
                match next {
                    Ok(Some(chunk)) => body_bytes.extend_from_slice(&chunk),
                    Ok(None) => break,
                    Err(err) => {
                        if cancel_rx.as_ref().is_some_and(|rx| *rx.borrow()) {
                            return Ok(None);
                        }
                        return Err(TaskExecutionFailure::new(
                            StatusCode::BAD_GATEWAY,
                            "headless_text_stream_error",
                            "Upstream response read failed",
                            format!("Upstream provider response read failed: {err}"),
                        ));
                    }
                }
            }

            if !status.is_success() {
                let detail = String::from_utf8_lossy(&body_bytes);
                return Err(upstream_failure(status, &detail));
            }

            let (text, input_tokens, output_tokens) = decode_response_body(
                protocol,
                &logical_model,
                request.max_output_tokens,
                &content_type,
                &body_bytes,
            )
            .map_err(|detail| {
                TaskExecutionFailure::new(
                    StatusCode::BAD_GATEWAY,
                    "headless_text_decode_error",
                    "Upstream response decode error",
                    detail,
                )
            })?;

            Ok(Some(HeadlessTextResponse {
                text,
                model: logical_model,
                input_tokens,
                output_tokens,
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::is_loopback_url;
    use http::StatusCode;

    #[test]
    fn upstream_failure_types_credential_rejection_without_leaking_or_flagging_payload_400() {
        let rejected = super::upstream_failure(
            StatusCode::BAD_REQUEST,
            r#"[{"error":{"code":400,"message":"Please pass a valid API key","status":"INVALID_ARGUMENT"}}]"#,
        );
        assert_eq!(rejected.code, "headless_text_credential_rejected");
        assert_eq!(rejected.status, StatusCode::PRECONDITION_FAILED);
        assert!(
            !rejected.detail.contains("valid API key"),
            "{}",
            rejected.detail
        );

        let payload_bug = super::upstream_failure(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":400,"message":"Invalid field","status":"INVALID_ARGUMENT"}}"#,
        );
        assert_eq!(payload_bug.code, "headless_text_upstream_error");
        assert_eq!(payload_bug.status, StatusCode::BAD_GATEWAY);

        let throttled = super::upstream_failure(StatusCode::TOO_MANY_REQUESTS, "slow down");
        assert_eq!(throttled.code, "headless_text_upstream_error");
        assert_eq!(throttled.status, StatusCode::TOO_MANY_REQUESTS);
    }

    #[test]
    fn is_loopback_url_recognizes_ipv4_mapped_loopback() {
        for url in [
            "http://127.0.0.1:8080/v1",
            "http://[::1]:8080/v1",
            "http://[::ffff:127.0.0.1]:8080/v1",
            "https://[::ffff:127.0.0.2]/v1",
            "http://localhost:11434/v1",
            "http://api.localhost/v1",
        ] {
            assert!(is_loopback_url(url), "expected loopback URL: {url}");
        }
        for url in [
            "http://[::ffff:10.0.0.1]/v1",
            "https://api.example.com/v1",
            "not-a-url",
        ] {
            assert!(!is_loopback_url(url), "expected non-loopback URL: {url}");
        }
    }

    #[tokio::test]
    async fn direct_loopback_client_times_out_against_silent_listener() {
        use std::time::Duration;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            let _ = done_rx.await;
        });

        let client = super::build_direct_loopback_client(
            Duration::from_millis(200),
            Duration::from_millis(150),
        )
        .unwrap();
        let url = format!("http://{addr}/v1/chat/completions");
        let outcome =
            tokio::time::timeout(Duration::from_secs(2), client.post(&url).body("{}").send()).await;
        let _ = done_tx.send(());
        let _ = server.await;

        let err = outcome
            .expect("client must time out promptly against an accepting-but-silent listener")
            .expect_err("silent listener must yield a request error");
        assert!(err.is_timeout(), "expected timeout error, got: {err}");
    }
}
