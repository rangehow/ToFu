//! End-to-end integration tests for ToFu's third-party platform & ecosystem
//! extensibility suite:
//! 1. Unified ToFu MCP Server over Streamable HTTP (`/mcp`) with PAT + scope gating
//! 2. Full `/v1/*` gateway: Anthropic tools + system block arrays + thinking + params,
//!    cross-protocol streaming (`tool_use↔tool_calls`, `thinking_delta`), `POST /v1/responses`
//!    (blocking & SSE), v2 `/v1/models`, and real `usage.json` accounting
//! 3. `AuthContext.rate_limit_rpm` & `rate_limit_tpd` enforcement + `X-RateLimit-*` / `Retry-After`
//! 4. Real outbound signed Webhook delivery engine (`X-Tofu-Signature: v1=<hmac-sha256>`)
//!    triggered by `PATCH`/`test`/`deliveries` AND `PushHub` (even with 0 WS clients!)
//! 5. Unified 722+ path `/api/v4/openapi.json`, 100% offline `/api/docs` & `/api/redoc`,
//!    and opt-in `TOFU_CORS_ORIGINS` preflight + response headers.

use bytes::Bytes;
use http::StatusCode;
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::cors::CorsPolicy;
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::webhooks_engine::sign_webhook_payload;
use tofu_front_host::{serve, Config, FrontHost};
use tokio::net::TcpListener;

struct MockRoutingStore {
    routing_doc: Mutex<Value>,
    records: Mutex<std::collections::BTreeMap<(String, String), (Value, i64)>>,
}

impl MockRoutingStore {
    fn new(doc: Value) -> Self {
        Self {
            routing_doc: Mutex::new(doc),
            records: Mutex::new(std::collections::BTreeMap::new()),
        }
    }
}

impl ApiStoragePort for MockRoutingStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "model_routing.get" => {
                let doc = self.routing_doc.lock().unwrap().clone();
                Ok(json!({ "revision": 1, "document": doc }))
            }
            "record.get" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .records
                    .lock()
                    .unwrap()
                    .get(&(ns.to_owned(), key.to_owned()))
                    .map(|(val, ver)| json!({ "key": key, "value": val, "version": ver }))
                    .unwrap_or(Value::Null))
            }
            "record.list" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let include_value = payload
                    .get("include_value")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let guard = self.records.lock().unwrap();
                let mut rows: Vec<Value> = guard
                    .iter()
                    .filter(|((row_ns, key), _)| {
                        row_ns == ns
                            && key.starts_with(prefix)
                            && (after.is_empty() || key.as_str() > after)
                    })
                    .map(|((_, key), (val, ver))| {
                        if include_value {
                            json!({ "key": key, "value": val, "version": ver })
                        } else {
                            json!({ "key": key, "version": ver })
                        }
                    })
                    .collect();
                rows.truncate(limit);
                Ok(Value::Array(rows))
            }
            _ => Ok(json!({ "items": [] })),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        match operation {
            "record.put" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let expected = payload
                    .get("expected_version")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                let mut guard = self.records.lock().unwrap();
                let cur = guard
                    .get(&(ns.clone(), key.clone()))
                    .map(|(_, v)| *v)
                    .unwrap_or(0);
                if cur != expected {
                    return Err(RouteStorageError::new(
                        "database_conflict",
                        "version mismatch",
                        false,
                        None,
                        None,
                    ));
                }
                let next = cur + 1;
                guard.insert((ns, key.clone()), (val.clone(), next));
                Ok(json!({ "key": key, "value": val, "version": next }))
            }
            "record.delete" => {
                let ns = payload
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let key = payload
                    .get("key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                self.records.lock().unwrap().remove(&(ns, key));
                Ok(json!({ "deleted": true }))
            }
            _ => Ok(json!({ "ok": true })),
        }
    }
}

struct TokenMapValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for TokenMapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn make_ctx(key_id: &str, scopes: &[&str], rpm: u64, tpd: u64) -> AuthContext {
    AuthContext {
        key_id: key_id.to_owned(),
        name: key_id.to_owned(),
        scopes: scopes
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<BTreeSet<_>>(),
        rate_limit_rpm: rpm,
        rate_limit_tpd: tpd,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: "1".to_owned(),
        tenant_id: Some("default".to_owned()),
    }
}

struct TestServer {
    addr: SocketAddr,
    push_hub: Arc<PushHub>,
    data_dir: tempfile::TempDir,
    project_dir: tempfile::TempDir,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn start_test_host(
    routing_doc: Value,
    tokens: HashMap<String, AuthContext>,
    cors: Option<CorsPolicy>,
) -> TestServer {
    tofu_front_host::ensure_tls_crypto_provider();
    let data_dir = tempfile::tempdir().unwrap();
    let project_dir = tempfile::tempdir().unwrap();
    let static_dir = data_dir.path().join("static");
    std::fs::create_dir_all(&static_dir).unwrap();
    let index_file = static_dir.join("index.html");
    std::fs::write(&index_file, "<!doctype html><html><body>ok</body></html>").unwrap();

    let store = Arc::new(MockRoutingStore::new(routing_doc));
    let push_hub = Arc::new(PushHub::new());
    let routes = NativeRoutes::with_store(store)
        .with_data_dir(data_dir.path())
        .with_project_root(project_dir.path())
        .with_push_hub(Arc::clone(&push_hub));
    let validator: Arc<dyn CredentialValidator> = Arc::new(TokenMapValidator { tokens });
    let gate = Arc::new(AuthGate::with_policy(validator, AuthMode::MultiUser, false));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: addr,
        static_root: static_dir,
        index_file,
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes)
    .with_native_push(Arc::clone(&push_hub))
    .with_cors_policy(cors);

    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(listener, host, rx).await;
    });
    TestServer {
        addr,
        push_hub,
        data_dir,
        project_dir,
        shutdown: Some(tx),
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn mcp_streamable_http_auth_profiles_scopes_and_sessions() {
    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_no_mcp".into(),
        make_ctx("k-nomcp", &["chat"], 0, 0),
    );
    tokens.insert(
        "tofu_live_mem_only".into(),
        make_ctx("k-mem", &["mcp:serve", "mcp:memory"], 0, 0),
    );
    tokens.insert(
        "tofu_live_full_mcp".into(),
        make_ctx("k-full", &["mcp:serve"], 0, 0),
    );

    let srv = start_test_host(json!({}), tokens, None).await;
    let client = http_client();
    let url = format!("http://{}/mcp", srv.addr);

    // 1. Unauthenticated -> 401
    let r = client
        .post(&url)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

    // 2. Authenticated without mcp:serve -> 403
    let r = client
        .post(&url)
        .bearer_auth("tofu_live_no_mcp")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);

    // 3. GET /mcp without Accept: text/event-stream -> 406 (fast, no hang)
    let r = client
        .get(&url)
        .bearer_auth("tofu_live_full_mcp")
        .header("Accept", "application/json")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_ACCEPTABLE);

    // 4. Full MCP initialize -> issues Mcp-Session-Id + protocol header
    let r = client
        .post(format!("{url}?profile=memory,search"))
        .bearer_auth("tofu_live_full_mcp")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let session_id = r
        .headers()
        .get("mcp-session-id")
        .expect("Mcp-Session-Id header")
        .to_str()
        .unwrap()
        .to_owned();
    let init_body: Value = r.json().await.unwrap();
    assert_eq!(init_body["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init_body["result"]["serverInfo"]["name"], "tofu-mcp");

    // 5. tools/list inside session respects profile=memory,search
    let r = client
        .post(&url)
        .bearer_auth("tofu_live_full_mcp")
        .header("Mcp-Session-Id", &session_id)
        .json(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    let names: Vec<&str> = body["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(names.contains(&"memory_search"));
    assert!(names.contains(&"web_search"));
    assert!(!names.contains(&"office_board"));

    // 6. Propose & search Project Memory via MCP tools/call + read resource
    let r = client
        .post(&url)
        .bearer_auth("tofu_live_mem_only")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "memory_propose",
                "arguments": {
                    "scope": "project",
                    "kind": "decision",
                    "title": "MCP Protocol Choice",
                    "body": "Use Streamable HTTP on /mcp with rmcp."
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let proposed: Value = r.json().await.unwrap();
    assert!(proposed["error"].is_null(), "unexpected error: {proposed}");
    assert!(srv.project_dir.path().join(".tofu/memory").exists());

    // 7. Domain scope enforcement: mem_only key cannot call search tool
    let r = client
        .post(&url)
        .bearer_auth("tofu_live_mem_only")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "web_search", "arguments": { "query": "rust" } }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let denied: Value = r.json().await.unwrap();
    assert_eq!(denied["error"]["code"], -32003);

    // 8. resources/read health://status on full key succeeds
    let r = client
        .post(&url)
        .bearer_auth("tofu_live_full_mcp")
        .header("Mcp-Session-Id", &session_id)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "resources/read",
            "params": { "uri": "health://status" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let health: Value = r.json().await.unwrap();
    assert!(health["result"]["contents"][0]["text"].is_string());

    // 9. DELETE /mcp terminates session -> subsequent call returns 404
    let r = client
        .delete(&url)
        .bearer_auth("tofu_live_full_mcp")
        .header("Mcp-Session-Id", &session_id)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NO_CONTENT);

    let r = client
        .post(&url)
        .bearer_auth("tofu_live_full_mcp")
        .header("Mcp-Session-Id", &session_id)
        .json(&json!({"jsonrpc":"2.0","id":6,"method":"ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn compat_v1_preserves_anthropic_tools_system_array_and_serves_v1_responses() {
    // Spawn a local mock upstream server capturing exact outbound requests.
    let captured: Arc<Mutex<Vec<(String, HashMap<String, String>, Value)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);

    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = mock_listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let cap = Arc::clone(&cap);
                    async move {
                        let path = req.uri().path().to_owned();
                        let mut hdrs = HashMap::new();
                        for (k, v) in req.headers() {
                            if let Ok(vs) = v.to_str() {
                                hdrs.insert(k.as_str().to_ascii_lowercase(), vs.to_owned());
                            }
                        }
                        let bytes = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        let body_json: Value =
                            serde_json::from_slice(&bytes).unwrap_or(Value::Null);
                        let is_stream = body_json["stream"].as_bool().unwrap_or(false);
                        cap.lock().unwrap().push((path.clone(), hdrs, body_json));

                        let resp = if path.ends_with("/messages") && is_stream {
                            let sse = concat!(
                                "event: message_start\n",
                                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"step 1\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                                "event: content_block_start\n",
                                "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_42\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
                                "event: content_block_delta\n",
                                "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Beijing\\\"}\"}}\n\n",
                                "event: content_block_stop\n",
                                "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
                                "event: message_delta\n",
                                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":18}}\n\n",
                                "event: message_stop\n",
                                "data: {\"type\":\"message_stop\"}\n\n"
                            );
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap()
                        } else if path.ends_with("/messages") {
                            let payload = json!({
                                "id": "msg_upstream_1",
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-5",
                                "content": [
                                    { "type": "thinking", "thinking": "checking tools" },
                                    { "type": "tool_use", "id": "toolu_1", "name": "read_file", "input": { "path": "Cargo.toml" } }
                                ],
                                "stop_reason": "tool_use",
                                "usage": { "input_tokens": 25, "output_tokens": 15 }
                            });
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(
                                    serde_json::to_vec(&payload).unwrap(),
                                )))
                                .unwrap()
                        } else if is_stream {
                            let sse = concat!(
                                "data: {\"id\":\"cmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hello \"},\"finish_reason\":null}]}\n\n",
                                "data: {\"id\":\"cmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Codex!\"},\"finish_reason\":null}]}\n\n",
                                "data: {\"id\":\"cmpl_1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
                                "data: [DONE]\n\n"
                            );
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "text/event-stream")
                                .body(Full::new(Bytes::from(sse)))
                                .unwrap()
                        } else {
                            let payload = json!({
                                "id": "cmpl_upstream_1",
                                "object": "chat.completion",
                                "created": 1700000000,
                                "model": "gpt-4o",
                                "choices": [{
                                    "index": 0,
                                    "message": {
                                        "role": "assistant",
                                        "content": "Codex response ok",
                                        "tool_calls": [{
                                            "id": "call_99",
                                            "type": "function",
                                            "function": { "name": "shell", "arguments": "{\"cmd\":\"ls\"}" }
                                        }]
                                    },
                                    "finish_reason": "tool_calls"
                                }],
                                "usage": { "prompt_tokens": 20, "completion_tokens": 40, "total_tokens": 60 }
                            });
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(
                                    serde_json::to_vec(&payload).unwrap(),
                                )))
                                .unwrap()
                        };
                        Ok::<_, Infallible>(resp)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let base = format!("http://{mock_addr}/v1");
    let routing_doc = json!({
        "providers": [
            { "provider_id": "anthropic", "protocol": "anthropic", "base_url": base },
            { "provider_id": "openai", "protocol": "openai", "base_url": base }
        ],
        "connections": [
            { "connection_id": "conn-ant", "provider_id": "anthropic", "protocol": "anthropic", "base_url": base },
            { "connection_id": "conn-oai", "provider_id": "openai", "protocol": "openai", "base_url": base }
        ],
        "credentials": [],
        "offerings": [
            {
                "offering_id": "off-ant",
                "model_id": "claude-sonnet-4-5",
                "wire_model": "claude-sonnet-4-5",
                "provider_id": "anthropic",
                "connection_id": "conn-ant",
                "enabled": true,
                "capabilities": ["chat"]
            },
            {
                "offering_id": "off-oai",
                "model_id": "gpt-4o",
                "wire_model": "gpt-4o",
                "provider_id": "openai",
                "connection_id": "conn-oai",
                "enabled": true,
                "capabilities": ["chat"]
            }
        ]
    });

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_chat".into(),
        make_ctx("k-chat", &["chat", "usage"], 0, 0),
    );
    let srv = start_test_host(routing_doc, tokens, None).await;
    let client = http_client();

    // 1. Anthropic /v1/messages with Claude Code payload: system block array + cache_control + tools + thinking + anthropic-beta
    let r = client
        .post(format!("http://{}/v1/messages", srv.addr))
        .header("x-api-key", "tofu_live_chat")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .json(&json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 8192,
            "system": [
                { "type": "text", "text": "You are Claude Code.", "cache_control": { "type": "ephemeral" } }
            ],
            "tools": [
                {
                    "name": "read_file",
                    "description": "Read a file",
                    "input_schema": { "type": "object", "properties": { "path": { "type": "string" } } }
                }
            ],
            "tool_choice": { "type": "auto" },
            "thinking": { "type": "enabled", "budget_tokens": 4096 },
            "top_p": 0.9,
            "top_k": 40,
            "stop_sequences": ["STOP_HERE"],
            "messages": [{ "role": "user", "content": "Read Cargo.toml" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let resp_body: Value = r.json().await.unwrap();
    assert_eq!(resp_body["stop_reason"], "tool_use");
    assert_eq!(resp_body["content"][1]["name"], "read_file");

    {
        let caps = captured.lock().unwrap();
        let (path, hdrs, req_body) = &caps[0];
        assert!(path.ends_with("/messages"));
        assert_eq!(
            hdrs.get("anthropic-beta").map(String::as_str),
            Some("prompt-caching-2024-07-31")
        );
        assert_eq!(req_body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(req_body["tools"][0]["name"], "read_file");
        assert_eq!(req_body["tool_choice"]["type"], "auto");
        assert_eq!(req_body["thinking"]["budget_tokens"], 4096);
        assert_eq!(req_body["top_p"], 0.9);
        assert_eq!(req_body["top_k"], 40);
        assert_eq!(req_body["stop_sequences"][0], "STOP_HERE");
    }

    // 2. Cross-protocol streaming: OpenAI client -> Anthropic upstream (thinking_delta + tool_use -> reasoning_content + tool_calls)
    let r = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_chat")
        .json(&json!({
            "model": "claude-sonnet-4-5",
            "stream": true,
            "reasoning_effort": "high",
            "parallel_tool_calls": false,
            "tools": [{
                "type": "function",
                "function": { "name": "get_weather", "parameters": { "type": "object" } }
            }],
            "messages": [{ "role": "user", "content": "Weather in Beijing?" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let sse_text = r.text().await.unwrap();
    assert!(
        sse_text.contains("\"reasoning_content\":\"step 1\""),
        "sse={sse_text}"
    );
    assert!(
        sse_text.contains("\"name\":\"get_weather\""),
        "sse={sse_text}"
    );
    assert!(sse_text.contains("Beijing"), "sse={sse_text}");
    assert!(
        sse_text.contains("\"finish_reason\":\"tool_calls\""),
        "sse={sse_text}"
    );
    assert!(sse_text.contains("data: [DONE]"), "sse={sse_text}");

    // 3. POST /v1/responses (blocking) with flat tools & instructions
    let r = client
        .post(format!("http://{}/v1/responses", srv.addr))
        .bearer_auth("tofu_live_chat")
        .json(&json!({
            "model": "gpt-4o",
            "instructions": "Be concise",
            "input": "List files",
            "max_output_tokens": 1024,
            "reasoning": { "effort": "medium" },
            "tools": [{
                "type": "function",
                "name": "shell",
                "parameters": { "type": "object", "properties": { "cmd": { "type": "string" } } }
            }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let resp_obj: Value = r.json().await.unwrap();
    assert_eq!(resp_obj["object"], "response");
    assert_eq!(resp_obj["status"], "completed");
    assert_eq!(resp_obj["output_text"], "Codex response ok");
    assert_eq!(resp_obj["usage"]["total_tokens"], 60);
    assert!(resp_obj["output"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["type"] == "function_call" && item["name"] == "shell"));

    // 4. POST /v1/responses (streaming SSE)
    let r = client
        .post(format!("http://{}/v1/responses", srv.addr))
        .bearer_auth("tofu_live_chat")
        .json(&json!({
            "model": "gpt-4o",
            "input": "Say hi",
            "stream": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let resp_sse = r.text().await.unwrap();
    assert!(
        resp_sse.contains("event: response.created"),
        "sse={resp_sse}"
    );
    assert!(
        resp_sse.contains("event: response.output_text.delta"),
        "sse={resp_sse}"
    );
    assert!(resp_sse.contains("Codex!"), "sse={resp_sse}");
    assert!(
        resp_sse.contains("event: response.completed"),
        "sse={resp_sse}"
    );

    // 5. Real usage accounting written to <config_dir>/usage.json
    let usage_path = srv.data_dir.path().join("config/usage.json");
    let mut usage_json = Value::Null;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&usage_path) {
            if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
                let reqs = parsed["days"]
                    .as_object()
                    .and_then(|d| d.values().next())
                    .and_then(|day| day["k-chat"]["requests"].as_u64())
                    .unwrap_or(0);
                usage_json = parsed;
                if reqs >= 4 {
                    break;
                }
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let days = usage_json["days"]
        .as_object()
        .expect("usage.json written with days object");
    assert!(!days.is_empty());
    let key_usage = days.values().next().unwrap()["k-chat"].clone();
    assert_eq!(
        key_usage["requests"].as_u64().unwrap(),
        4,
        "key_usage={key_usage}"
    );
    assert_eq!(
        key_usage["tokens"].as_u64().unwrap(),
        145,
        "key_usage={key_usage}"
    );
}

#[tokio::test]
async fn compat_v1_forwards_and_seals_opencode_session_header() {
    let captured: Arc<Mutex<Vec<(String, HashMap<String, String>)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let captured_srv = Arc::clone(&captured);

    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = mock_listener.accept().await else {
                break;
            };
            let cap = Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let cap = Arc::clone(&cap);
                            async move {
                                let path = req.uri().path().to_owned();
                                let mut hdrs = HashMap::new();
                                for (k, v) in req.headers() {
                                    if let Ok(s) = v.to_str() {
                                        hdrs.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
                                    }
                                }
                                let _ = req.into_body().collect().await;
                                cap.lock().unwrap().push((path, hdrs));
                                let body = json!({
                                    "id": "chatcmpl-oc",
                                    "object": "chat.completion",
                                    "created": 1,
                                    "model": "deepseek-v4.1-flash",
                                    "choices": [{
                                        "index": 0,
                                        "message": { "role": "assistant", "content": "OK" },
                                        "finish_reason": "stop"
                                    }],
                                    "usage": { "prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12 }
                                });
                                Ok::<_, std::convert::Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(body.to_string())))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let base = format!("http://{mock_addr}/v1");
    let routing_doc = json!({
        "providers": [
            { "provider_id": "opencode_go", "protocol": "openai", "base_url": base }
        ],
        "connections": [
            { "connection_id": "conn-oc", "provider_id": "opencode_go", "protocol": "openai", "base_url": base }
        ],
        "credentials": [],
        "offerings": [
            {
                "offering_id": "off-oc",
                "model_id": "deepseek-v4.1-flash",
                "wire_model": "deepseek-v4.1-flash",
                "provider_id": "opencode_go",
                "connection_id": "conn-oc",
                "enabled": true,
                "capabilities": ["chat"]
            }
        ]
    });

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_oc".into(), make_ctx("k-oc", &["chat"], 0, 0));
    let srv = start_test_host(routing_doc, tokens, None).await;
    let client = http_client();

    // 1. Explicit x-opencode-session forwarded verbatim on /v1/chat/completions
    let r = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_oc")
        .header("x-opencode-session", "bench-session-42")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // 2. Missing x-opencode-session automatically sealed for opencode_go target
    let r = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_oc")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "user": "bench-user-7",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    // 3. Explicit x-opencode-session forwarded on /v1/messages too
    let r = client
        .post(format!("http://{}/v1/messages", srv.addr))
        .header("x-api-key", "tofu_live_oc")
        .header("x-opencode-session", "bench-msg-99")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);

    let caps = captured.lock().unwrap();
    assert_eq!(caps.len(), 3);
    assert_eq!(
        caps[0].1.get("x-opencode-session").map(String::as_str),
        Some("bench-session-42")
    );
    let sealed = caps[1]
        .1
        .get("x-opencode-session")
        .expect("opencode_go must receive synthesized x-opencode-session when omitted");
    assert_eq!(sealed.len(), 36, "sealed={sealed}");
    assert_eq!(&sealed[14..15], "5", "sealed={sealed}");
    assert_eq!(
        caps[2].1.get("x-opencode-session").map(String::as_str),
        Some("bench-msg-99")
    );
}

#[tokio::test]
async fn rate_limit_rpm_and_tpd_enforce_429_and_headers() {
    // Spawn tiny mock OpenAI upstream for TPD accounting test.
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = mock_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(
                    move |_req: hyper::Request<hyper::body::Incoming>| async move {
                        let payload = json!({
                            "id": "cmpl_tpd",
                            "object": "chat.completion",
                            "created": 1700000000,
                            "model": "gpt-4o",
                            "choices": [{
                                "index": 0,
                                "message": { "role": "assistant", "content": "ok" },
                                "finish_reason": "stop"
                            }],
                            "usage": { "prompt_tokens": 20, "completion_tokens": 40, "total_tokens": 60 }
                        });
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(200)
                                .header("content-type", "application/json")
                                .body(Full::new(Bytes::from(
                                    serde_json::to_vec(&payload).unwrap(),
                                )))
                                .unwrap(),
                        )
                    },
                );
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    // Also validate v2 routing document in GET /v1/models (enabled vs disabled provider_access).
    let base = format!("http://{mock_addr}/v1");
    let v2_doc = json!({
        "schema": "tofu.model-routing/v2",
        "providers": [
            { "provider_id": "openai", "protocol": "openai", "base_url": base }
        ],
        "connections": [
            { "connection_id": "conn-oai", "provider_id": "openai", "protocol": "openai", "base_url": base }
        ],
        "provider_accesses": [
            { "id": "pa-active", "provider_id": "openai", "enabled": true },
            { "id": "pa-disabled", "provider_id": "anthropic", "enabled": false }
        ],
        "offerings": [
            {
                "offering_id": "off-1",
                "provider_access_id": "pa-active",
                "provider_id": "openai",
                "connection_id": "conn-oai",
                "model": { "creator_id": "openai", "model_id": "gpt-4o" },
                "model_id": "gpt-4o",
                "wire_model": "gpt-4o",
                "wire_model_id": "gpt-4o",
                "enabled": true,
                "capabilities": ["chat"]
            },
            {
                "offering_id": "off-disabled",
                "provider_access_id": "pa-disabled",
                "model": { "creator_id": "anthropic", "model_id": "claude-disabled" },
                "enabled": true
            }
        ]
    });

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_rpm2".into(), make_ctx("k-rpm2", &["chat"], 2, 0));
    tokens.insert(
        "tofu_live_tpd30".into(),
        make_ctx("k-tpd30", &["chat"], 0, 30),
    );
    let srv = start_test_host(v2_doc, tokens, None).await;
    let client = http_client();
    let url = format!("http://{}/v1/models", srv.addr);

    let r1 = client
        .get(&url)
        .bearer_auth("tofu_live_rpm2")
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(r1.headers().get("x-ratelimit-limit-requests").unwrap(), "2");
    assert_eq!(
        r1.headers().get("x-ratelimit-remaining-requests").unwrap(),
        "1"
    );
    let models_body: Value = r1.json().await.unwrap();
    let ids: Vec<&str> = models_body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|m| m["id"].as_str())
        .collect();
    assert!(
        ids.contains(&"gpt-4o"),
        "v2 active offering missing: {ids:?}"
    );
    assert!(
        !ids.contains(&"claude-disabled"),
        "disabled provider_access leaked: {ids:?}"
    );

    let r2 = client
        .get(&url)
        .bearer_auth("tofu_live_rpm2")
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        r2.headers().get("x-ratelimit-remaining-requests").unwrap(),
        "0"
    );

    let r3 = client
        .get(&url)
        .bearer_auth("tofu_live_rpm2")
        .send()
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        r3.headers().get("x-ratelimit-remaining-requests").unwrap(),
        "0"
    );
    assert!(r3.headers().get("retry-after").is_some());

    // TPD enforcement: first call consumes 60 tokens (> 30 daily cap), second call rejected with 429.
    let t1 = client
        .post(format!("http://{}/v1/responses", srv.addr))
        .bearer_auth("tofu_live_tpd30")
        .json(&json!({ "model": "gpt-4o", "input": "hello" }))
        .send()
        .await
        .unwrap();
    assert_eq!(t1.status(), StatusCode::OK);
    assert_eq!(t1.headers().get("x-ratelimit-limit-tokens").unwrap(), "30");

    let t2 = client
        .get(&url)
        .bearer_auth("tofu_live_tpd30")
        .send()
        .await
        .unwrap();
    assert_eq!(t2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        t2.headers().get("x-ratelimit-remaining-tokens").unwrap(),
        "0"
    );
    assert!(t2.headers().get("retry-after").is_some());

    // Let background usage write settle before TempDir drops.
    let usage_path = srv.data_dir.path().join("config/usage.json");
    for _ in 0..40 {
        if usage_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn webhooks_engine_delivers_hmac_signed_test_and_push_events_with_zero_ws_clients() {
    // Allow loopback webhook target strictly for this test process.
    std::env::set_var("TOFU_WEBHOOK_ALLOW_HOSTS", "127.0.0.1");

    let received: Arc<Mutex<Vec<(HashMap<String, String>, Bytes)>>> =
        Arc::new(Mutex::new(Vec::new()));
    let received_srv = Arc::clone(&received);
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = hook_listener.accept().await else {
                break;
            };
            let rec = Arc::clone(&received_srv);
            tokio::spawn(async move {
                let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    let rec = Arc::clone(&rec);
                    async move {
                        let mut hdrs = HashMap::new();
                        for (k, v) in req.headers() {
                            if let Ok(vs) = v.to_str() {
                                hdrs.insert(k.as_str().to_ascii_lowercase(), vs.to_owned());
                            }
                        }
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| c.to_bytes())
                            .unwrap_or_default();
                        rec.lock().unwrap().push((hdrs, body));
                        Ok::<_, Infallible>(
                            hyper::Response::builder()
                                .status(200)
                                .body(Full::new(Bytes::from_static(b"{\"received\":true}")))
                                .unwrap(),
                        )
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_wh".into(), make_ctx("k-wh", &["webhooks"], 0, 0));
    let srv = start_test_host(json!({}), tokens, None).await;
    let client = http_client();
    let base = format!("http://{}/api/v4/webhooks", srv.addr);

    // 1. Create webhook subscription
    let created: Value = client
        .post(&base)
        .bearer_auth("tofu_live_wh")
        .json(&json!({
            "url": format!("http://{hook_addr}/hook"),
            "channel": "task",
            "event_types": ["task.completed"]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sub_id = created["data"]["subscription"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let secret = created["data"]["subscription"]["secret"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!secret.is_empty());

    // 2. PATCH subscription
    let patched: Value = client
        .patch(format!("{base}/{sub_id}"))
        .bearer_auth("tofu_live_wh")
        .json(&json!({ "event_types": ["task.completed", "deliverable.completed"] }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        patched["data"]["subscription"]["event_types"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // 3. POST /api/v4/webhooks/{id}/test -> synchronous signed delivery
    let test_res: Value = client
        .post(format!("{base}/{sub_id}/test"))
        .bearer_auth("tofu_live_wh")
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(test_res["data"]["delivery"]["ok"], true);
    assert_eq!(test_res["data"]["delivery"]["status_code"], 200);

    // 4. PushHub live event with 0 WS clients connected -> triggers real signed delivery!
    assert_eq!(srv.push_hub.client_count(), 0);
    srv.push_hub.deliver(
        "task",
        "task-abc",
        "1",
        None,
        Arc::from(json!({"type": "task.completed", "task_id": "task-abc"}).to_string()),
    );

    // Wait up to 2s for async PushHub delivery
    for _ in 0..40 {
        if received.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let deliveries_seen = received.lock().unwrap().clone();
    assert_eq!(
        deliveries_seen.len(),
        2,
        "expected test + PushHub webhook deliveries"
    );
    for (hdrs, body) in &deliveries_seen {
        let ts: u64 = hdrs["x-tofu-timestamp"].parse().unwrap();
        let expected_sig = sign_webhook_payload(&secret, ts, body);
        assert_eq!(hdrs["x-tofu-signature"], expected_sig);
        assert_eq!(hdrs["x-tofu-subscription-id"], sub_id);
        assert!(hdrs.contains_key("x-tofu-delivery"));
    }
    assert_eq!(deliveries_seen[1].0["x-tofu-event"], "task.completed");

    // 5. GET /api/v4/webhooks/{id}/deliveries returns both receipts
    let mut delivery_count = 0usize;
    for _ in 0..40 {
        let hist: Value = client
            .get(format!("{base}/{sub_id}/deliveries"))
            .bearer_auth("tofu_live_wh")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        delivery_count = hist["data"]["deliveries"].as_array().map_or(0, Vec::len);
        if delivery_count >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        delivery_count >= 2,
        "expected >= 2 recorded deliveries, got {delivery_count}"
    );
}

#[tokio::test]
async fn unified_openapi_offline_docs_and_opt_in_cors() {
    let cors = CorsPolicy::parse("https://app.example.com");
    let srv = start_test_host(json!({}), HashMap::new(), cors).await;
    let client = http_client();

    // 1. Unified /api/v4/openapi.json has 700+ paths including new ecosystem routes
    let spec: Value = client
        .get(format!("http://{}/api/v4/openapi.json", srv.addr))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let paths = spec["paths"].as_object().unwrap();
    assert!(paths.len() >= 700, "got {} paths", paths.len());
    assert!(paths.contains_key("/mcp"));
    assert!(paths.contains_key("/v1/responses"));
    assert!(paths.contains_key("/api/v4/webhooks/{sub_id}/test"));
    assert!(paths.contains_key("/api/v4/webhooks/{sub_id}/deliveries"));

    // 2. /api/docs and /api/redoc are 100% offline (zero external CDN references)
    for doc_path in ["/api/docs", "/api/redoc"] {
        let html = client
            .get(format!("http://{}{doc_path}", srv.addr))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(
            !html.contains("unpkg.com"),
            "{doc_path} must not use unpkg.com"
        );
        assert!(
            !html.contains("cdn.redoc.ly"),
            "{doc_path} must not use cdn.redoc.ly"
        );
        assert!(
            !html.contains("https://"),
            "{doc_path} must have zero external HTTPS asset links"
        );
        assert!(html.contains("/api/v4/openapi.json"));
    }

    // 3. Opt-in CORS preflight OPTIONS works BEFORE AuthGate
    let preflight = client
        .request(
            reqwest::Method::OPTIONS,
            format!("http://{}/v1/responses", srv.addr),
        )
        .header("Origin", "https://app.example.com")
        .header("Access-Control-Request-Method", "POST")
        .header(
            "Access-Control-Request-Headers",
            "Authorization, Content-Type",
        )
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "https://app.example.com"
    );
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-credentials")
            .unwrap(),
        "true"
    );

    // 4. Actual response on allowed origin carries CORS headers; disallowed origin does not
    let ok_cors = client
        .get(format!("http://{}/api/v4/meta", srv.addr))
        .header("Origin", "https://app.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(
        ok_cors
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "https://app.example.com"
    );

    let bad_cors = client
        .get(format!("http://{}/api/v4/meta", srv.addr))
        .header("Origin", "https://untrusted.example.com")
        .send()
        .await
        .unwrap();
    assert!(bad_cors
        .headers()
        .get("access-control-allow-origin")
        .is_none());
}

#[tokio::test]
async fn compat_v1_explicit_model_forbids_silent_cross_model_fallback_but_allows_same_model_failover_and_opt_in(
) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let channel_b_rate_limited = Arc::new(AtomicBool::new(false));
    let seen_calls: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));

    let ch_b_rl_srv = Arc::clone(&channel_b_rate_limited);
    let seen_srv = Arc::clone(&seen_calls);

    // Mock upstream routes by path prefix:
    // - /chan_a/v1/... -> deepseek-v4.1-flash primary channel (always 429)
    // - /chan_b/v1/... -> deepseek-v4.1-flash backup channel (200 or 429 toggled by ch_b_rl_srv)
    // - /gemini/v1/... -> gemini-3.5-flash-lite (always 200)
    let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = mock_listener.accept().await else {
                break;
            };
            let rl_b = Arc::clone(&ch_b_rl_srv);
            let seen = Arc::clone(&seen_srv);
            tokio::spawn(async move {
                let io = TokioIo::new(stream);
                let _ = http1::Builder::new()
                    .serve_connection(
                        io,
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let rl_b = Arc::clone(&rl_b);
                            let seen = Arc::clone(&seen);
                            async move {
                                let path = req.uri().path().to_owned();
                                let body_bytes =
                                    req.into_body().collect().await.unwrap().to_bytes();
                                let parsed: Value =
                                    serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
                                let wire_model = parsed["model"]
                                    .as_str()
                                    .unwrap_or("unknown")
                                    .to_owned();
                                let is_stream =
                                    parsed.get("stream").and_then(Value::as_bool).unwrap_or(false);
                                seen.lock().unwrap().push((path.clone(), wire_model.clone()));

                                if path.starts_with("/chan_a/")
                                    || (path.starts_with("/chan_b/")
                                        && rl_b.load(Ordering::SeqCst))
                                {
                                    let err = json!({
                                        "error": {
                                            "message": "rate limited upstream",
                                            "type": "rate_limit_error"
                                        }
                                    });
                                    return Ok::<_, std::convert::Infallible>(
                                        hyper::Response::builder()
                                            .status(StatusCode::TOO_MANY_REQUESTS)
                                            .header("content-type", "application/json")
                                            .body(Full::new(Bytes::from(err.to_string())))
                                            .unwrap(),
                                    );
                                }

                                if is_stream {
                                    let chunk = json!({
                                        "id": "chatcmpl-stream",
                                        "object": "chat.completion.chunk",
                                        "created": 1,
                                        "model": wire_model,
                                        "choices": [{
                                            "index": 0,
                                            "delta": { "role": "assistant", "content": format!("from:{wire_model}") },
                                            "finish_reason": "stop"
                                        }],
                                        "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
                                    });
                                    let sse = format!("data: {chunk}\n\ndata: [DONE]\n\n");
                                    return Ok::<_, std::convert::Infallible>(
                                        hyper::Response::builder()
                                            .status(StatusCode::OK)
                                            .header("content-type", "text/event-stream")
                                            .body(Full::new(Bytes::from(sse)))
                                            .unwrap(),
                                    );
                                }

                                let ok_body = json!({
                                    "id": "chatcmpl-ok",
                                    "object": "chat.completion",
                                    "created": 1,
                                    "model": wire_model,
                                    "choices": [{
                                        "index": 0,
                                        "message": { "role": "assistant", "content": format!("from:{wire_model}") },
                                        "finish_reason": "stop"
                                    }],
                                    "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
                                });
                                Ok::<_, std::convert::Infallible>(
                                    hyper::Response::builder()
                                        .status(StatusCode::OK)
                                        .header("content-type", "application/json")
                                        .body(Full::new(Bytes::from(ok_body.to_string())))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });

    let doc = json!({
        "contract_version": "tofu.model-routing/v2",
        "revision": 1,
        "creators": [
            { "creator_id": "deepseek", "name": "DeepSeek" },
            { "creator_id": "google", "name": "Google" }
        ],
        "models": [
            {
                "creator_id": "deepseek",
                "model_id": "deepseek-v4.1-flash",
                "display_name": "DeepSeek V4.1 Flash",
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 90,
                "lifecycle": "stable"
            },
            {
                "creator_id": "google",
                "model_id": "gemini-3.5-flash-lite",
                "display_name": "Gemini 3.5 Flash Lite",
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 80,
                "lifecycle": "stable"
            }
        ],
        "providers": [
            { "provider_id": "opencode_go", "name": "OpenCode Go", "scope": "owner" },
            { "provider_id": "deepseek_direct", "name": "DeepSeek Direct", "scope": "owner" },
            { "provider_id": "google_ai", "name": "Google AI", "scope": "owner" }
        ],
        "provider_accesses": [
            { "provider_access_id": "pa-a", "provider_id": "opencode_go", "enabled": true, "quota_policy": {} },
            { "provider_access_id": "pa-b", "provider_id": "deepseek_direct", "enabled": true, "quota_policy": {} },
            { "provider_access_id": "pa-g", "provider_id": "google_ai", "enabled": true, "quota_policy": {} }
        ],
        "connections": [
            {
                "connection_id": "conn-a",
                "provider_access_id": "pa-a",
                "base_url": format!("http://{mock_addr}/chan_a/v1"),
                "protocol": "openai",
                "enabled": true,
                "priority": 1,
                "extra_headers": {}
            },
            {
                "connection_id": "conn-b",
                "provider_access_id": "pa-b",
                "base_url": format!("http://{mock_addr}/chan_b/v1"),
                "protocol": "openai",
                "enabled": true,
                "priority": 2,
                "extra_headers": {}
            },
            {
                "connection_id": "conn-g",
                "provider_access_id": "pa-g",
                "base_url": format!("http://{mock_addr}/gemini/v1"),
                "protocol": "openai",
                "enabled": true,
                "priority": 3,
                "extra_headers": {}
            }
        ],
        "credentials": [
            {
                "credential_id": "cred-a",
                "provider_access_id": "pa-a",
                "kind": "local_identity",
                "secret_reference": "",
                "key_hint": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["conn-a"],
                    "models": [{ "creator_id": "deepseek", "model_id": "deepseek-v4.1-flash" }]
                },
                "quota_policy": {}
            },
            {
                "credential_id": "cred-b",
                "provider_access_id": "pa-b",
                "kind": "local_identity",
                "secret_reference": "",
                "key_hint": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["conn-b"],
                    "models": [{ "creator_id": "deepseek", "model_id": "deepseek-v4.1-flash" }]
                },
                "quota_policy": {}
            },
            {
                "credential_id": "cred-g",
                "provider_access_id": "pa-g",
                "kind": "local_identity",
                "secret_reference": "",
                "key_hint": "",
                "enabled": true,
                "authorization": {
                    "connection_ids": ["conn-g"],
                    "models": [{ "creator_id": "google", "model_id": "gemini-3.5-flash-lite" }]
                },
                "quota_policy": {}
            }
        ],
        "offerings": [
            {
                "offering_id": "off-a",
                "provider_access_id": "pa-a",
                "identity_state": "confirmed",
                "model": { "creator_id": "deepseek", "model_id": "deepseek-v4.1-flash" },
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128000,
                "stale": false,
                "priority": 1
            },
            {
                "offering_id": "off-b",
                "provider_access_id": "pa-b",
                "identity_state": "confirmed",
                "model": { "creator_id": "deepseek", "model_id": "deepseek-v4.1-flash" },
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128000,
                "stale": false,
                "priority": 2
            },
            {
                "offering_id": "off-g",
                "provider_access_id": "pa-g",
                "identity_state": "confirmed",
                "model": { "creator_id": "google", "model_id": "gemini-3.5-flash-lite" },
                "enabled": true,
                "capabilities": ["text"],
                "context_window": 128000,
                "stale": false,
                "priority": 3
            }
        ],
        "deployments": [
            {
                "deployment_id": "dep-a",
                "offering_id": "off-a",
                "connection_id": "conn-a",
                "wire_model_id": "deepseek-v4.1-flash",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 1
            },
            {
                "deployment_id": "dep-b",
                "offering_id": "off-b",
                "connection_id": "conn-b",
                "wire_model_id": "deepseek-v4.1-flash",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 2
            },
            {
                "deployment_id": "dep-g",
                "offering_id": "off-g",
                "connection_id": "conn-g",
                "wire_model_id": "gemini-3.5-flash-lite",
                "identity_confidence": "high",
                "probe_status": "passed",
                "priority": 3
            }
        ]
    });

    let mut tokens = HashMap::new();
    tokens.insert("tofu_live_fb".into(), make_ctx("k-fb", &["chat"], 0, 0));
    let srv = start_test_host(doc, tokens, None).await;
    let client = http_client();

    // 1. Same-model multi-channel failover: chan_a returns 429 -> seamlessly fails over to chan_b (SAME model).
    let r = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["model"], "deepseek-v4.1-flash");
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "from:deepseek-v4.1-flash"
    );
    assert!(
        seen_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| !p.starts_with("/gemini/")),
        "same-model failover must never touch gemini: {:?}",
        seen_calls.lock().unwrap()
    );

    // 2. Now ALL same-model channels return 429. Explicit model requests on
    //    /v1/chat/completions (blocking + stream), /v1/responses, and /v1/messages
    //    MUST return 429 and NEVER silently fall back to gemini-3.5-flash-lite!
    channel_b_rate_limited.store(true, Ordering::SeqCst);
    seen_calls.lock().unwrap().clear();

    let r_chat = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_chat.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "blocking /v1/chat/completions must NOT silently cross-model fallback on 429"
    );

    let r_chat_stream = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "stream": true,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_chat_stream.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "streaming /v1/chat/completions must NOT silently cross-model fallback on 429"
    );

    let r_resp = client
        .post(format!("http://{}/v1/responses", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "input": "hi"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_resp.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "/v1/responses must NOT silently cross-model fallback on 429"
    );

    let r_msg = client
        .post(format!("http://{}/v1/messages", srv.addr))
        .header("x-api-key", "tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "max_tokens": 32,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_msg.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "/v1/messages must NOT silently cross-model fallback on 429"
    );

    assert!(
        seen_calls
            .lock()
            .unwrap()
            .iter()
            .all(|(p, m)| !p.starts_with("/gemini/") && m == "deepseek-v4.1-flash"),
        "gemini must receive ZERO traffic on explicit deepseek-v4.1-flash requests: {:?}",
        seen_calls.lock().unwrap()
    );

    // 3. Explicit opt-in header OR body flag OR abstract alias `auto` ALLOWS cross-model fallback.
    let r_hdr = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .header("x-tofu-allow-model-fallback", "true")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        r_hdr.status(),
        StatusCode::OK,
        "explicit X-Tofu-Allow-Model-Fallback header must enable cross-model fallback"
    );
    let body_hdr: Value = r_hdr.json().await.unwrap();
    assert_eq!(body_hdr["model"], "gemini-3.5-flash-lite");

    let r_body_opt = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "deepseek-v4.1-flash",
            "tofu": { "allow_cross_model_fallback": true },
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_body_opt.status(), StatusCode::OK);
    let body_opt: Value = r_body_opt.json().await.unwrap();
    assert_eq!(body_opt["model"], "gemini-3.5-flash-lite");

    let r_auto = client
        .post(format!("http://{}/v1/chat/completions", srv.addr))
        .bearer_auth("tofu_live_fb")
        .json(&json!({
            "model": "auto",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(r_auto.status(), StatusCode::OK);
    let body_auto: Value = r_auto.json().await.unwrap();
    assert_eq!(body_auto["model"], "gemini-3.5-flash-lite");
}
