//! Comprehensive Phase 4 full production execution runtime & `tofu-pyhost`
//! integration test suite (`packages/tofu-core-rs`).
//!
//! Covers:
//! 1. Native Google Gemini SSE streaming (`streamGenerateContent?alt=sse`,
//!    thinking/thought parts, `thoughtSignature`, `functionCall`, `usageMetadata`,
//!    `SAFETY` content_filter refusal).
//! 2. Multi-vendor OpenAI-compatible routing & wire adaptation (OpenRouter headers,
//!    DeepSeek `reasoning_content`, Kimi, MiniMax `<think>`, Qwen, keyless
//!    `local_serve`).
//! 3. Per-owner OAuth token resolution, automatic RFC 6749 refresh, Fernet
//!    re-seal writeback into real `tofu-db`, and `Authorization: Bearer` headers.
//! 4. Shared `ProviderCircuitBreaker` opening on consecutive upstream failures,
//!    routing straight to healthy secondary endpoints, and half-open recovery.
//! 5. Context budget enforcement, L1 large tool-result offloading to real
//!    `tofu-db` `subagent_artifact_v1` (`tool_compacted` + `read_artifact`), and
//!    L2 automatic summary compaction (`compaction` -> archive -> `compaction_done`).
//! 6. Tool-input JSON repair & schema validation before mutating `tool_effect`
//!    entry (`tool_schema_rejected` + zero intents committed on schema violation).
//! 7. Concurrent streaming read-only tool pre-execution alongside intent-barriered
//!    mutating tools.
//! 8. Human-approval gates (`approval_required` + `human_guidance_request`) and
//!    interactive `ask_human` pause/resume/cancel over `PendingHumanGateRegistry`.
//! 9. Native filesystem patch/move/delete/multi_edit, git read-only tools,
//!    interactive `todo_write`/`todo_list`, and persistent `DomainCliPool` dispatch
//!    with automatic crash recovery.
//! 10. Live `tofu-engine serve` + real `tofu-db` + real out-of-process
//!     `tofu-pyhost` end-to-end multi-turn session exercising `pptx_create` /
//!     `pptx_read`, `apply_patch`, mid-turn `steer`, `round_usage` accounting,
//!     and `conversation_wake_v1` notifications.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::context::{ArtifactOffloadPort, ContextBudgetConfig};
use tofu_core_rs::engine::memory_store::MemoryStore;
use tofu_core_rs::engine::oauth::{
    OAuthHttpResponse, OAuthProviderKind, OAuthRefreshTransport, OAuthTokenManager,
};
use tofu_core_rs::engine::ports::{
    ApprovalDecision, ApprovalGatePort, EventSink, ProviderPort, ProviderRequest, StreamItem,
    ToolPort,
};
use tofu_core_rs::engine::provider_routing::{
    seal_secret, RouteLookup, SecretKeySource, StorageProviderResolver,
    MODEL_ROUTING_CONTRACT_VERSION,
};
use tofu_core_rs::engine::provider_wire::{
    CircuitState, HttpStreamingTransport, ProviderCircuitBreaker, ResilientStreamingProvider,
    RetryBackoffConfig, WireEndpointTarget,
};
use tofu_core_rs::engine::redaction::SettlementRedactor;
use tofu_core_rs::engine::resident::{
    ActiveTurnRegistration, ActiveTurnRegistry, CommandControlClient, ControlEndpoint,
    PendingHumanGateRegistry,
};
use tofu_core_rs::engine::session::{
    run_with_runtime, Ports, RuntimeOptions, SessionConfig, AUTO_TURN_RETRY_MAX,
};
use tofu_core_rs::engine::settlement::TerminalKind;
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, dispatch_attempt_worker, list_compaction_archives, read_all_task_events,
    read_turn_record, start_attempt, CheckpointArchive, PreparedTurnEvent, SteerRequeue,
    StorageIdentity, StorageProjection, StorageV2DurableStore, WorkerClaim,
};
use tofu_core_rs::engine::tools::{
    builtin_tool_schemas, DomainCliPool, DomainKind, ProductionToolPort, PyHostClient,
    PyHostClientConfig, ARTIFACT_NAMESPACE,
};
use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};
use tofu_core_rs::wire::Protocol;
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn unique_test_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "tofu-p4-{prefix}-{}-{seq}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct IsolatedTofuDb {
    lease: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(db_dir: &Path) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(db_dir).unwrap());
        }
        let config =
            DaemonConfig::new(db_dir, OWNER_ID, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                .unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(line.trim()).unwrap();
        let port = v["port"].as_u64().unwrap() as u16;
        Self {
            lease: Some(lease),
            worker: Some(worker),
            port,
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = StorageV2Client::new(ClientConfig::new(
            "127.0.0.1",
            self.port,
            AUTH_SECRET,
            OWNER_ID,
            Some(TENANT_ID),
        ))
        .unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::build(
            std::iter::empty::<(&str, Option<&str>)>(),
        )));
        Arc::new(client)
    }

    fn write_storage_config(&self, path: &Path) {
        let token_hex: String = AUTH_SECRET.iter().map(|b| format!("{b:02x}")).collect();
        fs::write(
            path,
            serde_json::to_string_pretty(&json!({
                "host": "127.0.0.1",
                "port": self.port,
                "owner_user_id": OWNER_ID,
                "tenant_id": TENANT_ID,
                "token_hex": token_hex,
            }))
            .unwrap(),
        )
        .unwrap();
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

#[derive(Debug, Clone)]
struct CapturedHttpRequest {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Option<CapturedHttpRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return None;
    }
    let path = parts[1].to_owned();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            let vl = v.trim().to_owned();
            if kl == "content-length" {
                content_length = vl.parse().unwrap_or(0);
            }
            headers.insert(kl, vl);
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body_bytes).ok()?;
    }
    Some(CapturedHttpRequest {
        path,
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

fn spawn_scripted_http_server(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<CapturedHttpRequest>>>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_bg = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        for raw_resp in responses {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            if let Some(req) = read_http_request(&mut stream) {
                captured_bg.lock().unwrap().push(req);
            }
            let _ = stream.write_all(raw_resp.as_bytes());
            let _ = stream.flush();
        }
    });
    (
        format!("http://127.0.0.1:{}", addr.port()),
        captured,
        handle,
    )
}

fn sse_response(chunks: &[&str]) -> String {
    let mut body = String::new();
    for chunk in chunks {
        body.push_str("data: ");
        body.push_str(chunk);
        body.push_str("\n\n");
    }
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

fn status_json_response(status: u16, reason: &str, body: &Value) -> String {
    let text = body.to_string();
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    )
}

struct NoopRedactor;
impl SettlementRedactor for NoopRedactor {
    fn redact_value(&self, _owner_user_id: u64, v: &Value) -> Value {
        v.clone()
    }
}

fn make_resilient(
    model: &str,
    targets: Vec<WireEndpointTarget>,
    tools: Option<Vec<Value>>,
    breaker: Option<Arc<ProviderCircuitBreaker>>,
) -> ResilientStreamingProvider<Arc<HttpStreamingTransport>> {
    let mut routes = HashMap::new();
    routes.insert(model.to_owned(), targets);
    ResilientStreamingProvider {
        routes,
        transport: Arc::new(HttpStreamingTransport::new().unwrap()),
        retry: RetryBackoffConfig {
            max_retries_per_endpoint: 1,
            max_total_attempts: 4,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(5),
        },
        temperature: None,
        tools,
        reasoning: None,
        lineage: "phase4-test".into(),
        working_dir: "/tmp".into(),
        trace_id: "phase4-trace".into(),
        sleep_fn: Some(Arc::new(|_, _| true)),
        circuit_breaker: breaker,
    }
}

fn write_fernet_key(config_dir: &Path) -> Vec<u8> {
    fs::create_dir_all(config_dir).unwrap();
    let key = [0x5Au8; 32];
    let encoded = URL_SAFE.encode(key);
    fs::write(config_dir.join(".secret_encryption.key"), &encoded).unwrap();
    encoded.into_bytes()
}

fn put_routing_doc(client: &StorageV2Client, doc: &Value) {
    let payload = json!({
        "owner_user_id": OWNER_ID,
        "tenant_id": "",
        "expected_revision": 0,
        "document": doc,
        "updated_at": 11.0,
    });
    client
        .command(
            "model_routing.commit",
            payload.as_object(),
            Some(&format!("put-routing-{}", now_unix_ms())),
            None,
        )
        .unwrap();
}

fn put_routing_secret(client: &StorageV2Client, secret_ref: &str, key_b64: &[u8], plaintext: &str) {
    let ct = seal_secret(
        plaintext,
        OWNER_ID,
        secret_ref,
        key_b64,
        [0x11u8; 16],
        1_700_000_000,
    )
    .unwrap();
    let payload = json!({
        "owner_user_id": OWNER_ID,
        "tenant_id": "",
        "secret_reference": secret_ref,
        "ciphertext": ct,
        "key_hint": "test",
        "updated_at": 1_700_000_000.0,
    });
    client
        .command(
            "model_routing.secret.put",
            payload.as_object(),
            Some(&format!("put-secret-{secret_ref}-{}", now_unix_ms())),
            None,
        )
        .unwrap();
}

fn create_turn_pair(
    client: &StorageV2Client,
    conv_id: &str,
    prompt: &str,
    config: Value,
    cmd_id: &str,
) -> (String, String) {
    let now = now_unix_ms();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": cmd_id,
                "input_projection": {"content": prompt},
                "config": config,
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": conv_id,
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(cmd_id),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    (turn_id, attempt_id)
}

// ── 1. Native Google Gemini SSE streaming & SAFETY refusal ───────────────────

#[test]
fn gemini_native_streaming_thoughts_function_calls_usage_and_safety_refusal() {
    let thought_chunk = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"text": "Let me inspect the workspace.", "thought": true, "thoughtSignature": "sig-gem-1"},
                    {"text": "Checking now."}
                ]
            }
        }]
    })
    .to_string();
    let call_chunk = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [
                    {"functionCall": {"name": "read_file", "args": {"path": "README.md"}}}
                ]
            },
            "finishReason": "STOP"
        }],
        "usageMetadata": {
            "promptTokenCount": 320,
            "candidatesTokenCount": 64,
            "thoughtsTokenCount": 42,
            "cachedContentTokenCount": 120
        }
    })
    .to_string();
    let safety_chunk = json!({
        "candidates": [{
            "content": {"role": "model", "parts": []},
            "finishReason": "SAFETY",
            "finishMessage": "Blocked by safety filter"
        }]
    })
    .to_string();

    let (base_url, captured, server) = spawn_scripted_http_server(vec![
        sse_response(&[&thought_chunk, &call_chunk]),
        sse_response(&[&safety_chunk]),
    ]);

    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "read_file",
            "description": "Read a file",
            "parameters": {
                "$schema": "http://json-schema.org/draft-07/schema#",
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }
        }
    })];
    let provider = make_resilient(
        "gemini-2.5-pro",
        vec![WireEndpointTarget {
            wire_model_id: "gemini-2.5-pro".into(),
            base_url,
            api_key: "AIzaTestKey123".into(),
            protocol: Protocol::Gemini,
            extra_headers: Vec::new(),
            inference_profile: None,
            max_tokens: 2048,
        }],
        Some(tools),
        None,
    );

    let req = ProviderRequest {
        model: "gemini-2.5-pro".into(),
        messages: vec![
            Message::text(Role::System, "Be concise."),
            Message::text(Role::User, "Read README.md"),
        ],
        round: 1,
    };
    let mut items = Vec::new();
    let out1 = provider.stream(&req, &mut |it| items.push(it), &CancelToken::new());
    match out1 {
        ProviderOutcome::Completed {
            text,
            tool_calls,
            finish_reason,
            usage,
        } => {
            assert_eq!(text, "Checking now.");
            assert_eq!(finish_reason, "tool_calls");
            assert_eq!(tool_calls.len(), 1);
            assert_eq!(tool_calls[0].name, "read_file");
            let args: Value = serde_json::from_str(&tool_calls[0].arguments).unwrap();
            assert_eq!(args["path"], "README.md");
            assert_eq!(usage["prompt_tokens"], 320);
            // Gemini total completion tokens = candidatesTokenCount (64) + thoughtsTokenCount (42) = 106.
            assert_eq!(usage["completion_tokens"], 106);
            assert_eq!(usage["thinking_tokens"], 42);
            assert_eq!(usage["cached_content_token_count"], 120);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    assert!(items
        .iter()
        .any(|it| matches!(it, StreamItem::Thinking(t) if t.contains("inspect the workspace"))));
    assert!(items
        .iter()
        .any(|it| matches!(it, StreamItem::Text(t) if t == "Checking now.")));

    // Second call tests SAFETY refusal -> ContentFilter!
    let out2 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(
        matches!(out2, ProviderOutcome::ContentFilter { .. }),
        "expected ContentFilter for SAFETY, got {out2:?}"
    );

    server.join().unwrap();
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0]
            .path
            .contains("/models/gemini-2.5-pro:streamGenerateContent?alt=sse"),
        "unexpected Gemini path: {}",
        reqs[0].path
    );
    assert_eq!(
        reqs[0].headers.get("x-goog-api-key").map(String::as_str),
        Some("AIzaTestKey123")
    );
    assert!(!reqs[0].headers.contains_key("authorization"));
    let body_json: Value = serde_json::from_str(&reqs[0].body).unwrap();
    assert!(body_json.get("systemInstruction").is_some());
    let decl = &body_json["tools"][0]["functionDeclarations"][0];
    assert_eq!(decl["name"], "read_file");
    // Gemini schema sanitization strips `$schema` and `additionalProperties`.
    assert!(decl["parameters"].get("$schema").is_none());
    assert!(decl["parameters"].get("additionalProperties").is_none());
}

// ── 2. OpenAI-compat vendors (OpenRouter, DeepSeek, MiniMax, keyless local) ──

#[test]
fn openai_compat_vendors_openrouter_deepseek_minimax_and_keyless_local_serve() {
    let dir = unique_test_dir("vendors");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let cfg_dir = dir.join("config");
    let key = write_fernet_key(&cfg_dir);

    let openrouter_chunk = json!({
        "choices": [{"delta": {"content": "or-ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5}
    })
    .to_string();
    let deepseek_chunk = json!({
        "choices": [{"delta": {"reasoning_content": "ds-thought", "content": "ds-ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 20, "completion_tokens": 10, "prompt_cache_hit_tokens": 8}
    })
    .to_string();
    let minimax_chunk = json!({
        "choices": [{"delta": {"content": "<think>mm-thought</think>mm-ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 15, "completion_tokens": 7}
    })
    .to_string();
    let local_chunk = json!({
        "choices": [{"delta": {"content": "local-ok"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 12, "completion_tokens": 4}
    })
    .to_string();

    let (base_url, captured, server) = spawn_scripted_http_server(vec![
        sse_response(&[&openrouter_chunk, "[DONE]"]),
        sse_response(&[&deepseek_chunk, "[DONE]"]),
        sse_response(&[&minimax_chunk, "[DONE]"]),
        sse_response(&[&local_chunk, "[DONE]"]),
    ]);

    put_routing_secret(&client, "sec_or", &key, "sk-or-test");
    put_routing_secret(&client, "sec_ds", &key, "sk-ds-test");
    put_routing_secret(&client, "sec_mm", &key, "sk-mm-test");

    let doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [
            {"creator_id": "openrouter", "name": "OpenRouter"},
            {"creator_id": "deepseek", "name": "DeepSeek"},
            {"creator_id": "minimax", "name": "MiniMax"},
            {"creator_id": "local", "name": "Local"}
        ],
        "models": [
            {"creator_id": "openrouter", "model_id": "or-model", "display_name": "OR", "capabilities": ["text"], "context_window": 128000, "quality_rank": 90.0},
            {"creator_id": "deepseek", "model_id": "deepseek-reasoner", "display_name": "DS", "capabilities": ["text"], "context_window": 128000, "quality_rank": 90.0},
            {"creator_id": "minimax", "model_id": "MiniMax-M1", "display_name": "MM", "capabilities": ["text"], "context_window": 128000, "quality_rank": 90.0},
            {"creator_id": "local", "model_id": "qwen2.5-coder:32b", "display_name": "Local", "capabilities": ["text"], "context_window": 32768, "quality_rank": 80.0}
        ],
        "providers": [
            {"provider_id": "openrouter", "name": "OpenRouter", "scope": "public"},
            {"provider_id": "deepseek", "name": "DeepSeek", "scope": "public"},
            {"provider_id": "minimax", "name": "MiniMax", "scope": "public"},
            {"provider_id": "ollama", "name": "Ollama", "scope": "local"}
        ],
        "provider_accesses": [
            {"provider_access_id": "acc-or", "provider_id": "openrouter", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "acc-ds", "provider_id": "deepseek", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "acc-mm", "provider_id": "minimax", "enabled": true, "quota_policy": {}},
            {"provider_access_id": "acc-loc", "provider_id": "ollama", "enabled": true, "quota_policy": {}}
        ],
        "connections": [
            {"connection_id": "conn-or", "provider_access_id": "acc-or", "base_url": format!("{base_url}/v1"), "protocol": "openrouter", "priority": 1, "enabled": true},
            {"connection_id": "conn-ds", "provider_access_id": "acc-ds", "base_url": format!("{base_url}/v1"), "protocol": "deepseek", "priority": 1, "enabled": true},
            {"connection_id": "conn-mm", "provider_access_id": "acc-mm", "base_url": format!("{base_url}/v1"), "protocol": "minimax", "priority": 1, "enabled": true},
            {"connection_id": "conn-loc", "provider_access_id": "acc-loc", "base_url": format!("{base_url}/v1"), "protocol": "local_serve", "priority": 1, "enabled": true}
        ],
        "credentials": [
            {"credential_id": "cred-or", "provider_access_id": "acc-or", "kind": "api_key", "enabled": true, "secret_reference": "sec_or", "authorization": {"connection_ids": ["conn-or"], "models": [{"creator_id": "openrouter", "model_id": "or-model"}]}, "quota_policy": {}},
            {"credential_id": "cred-ds", "provider_access_id": "acc-ds", "kind": "api_key", "enabled": true, "secret_reference": "sec_ds", "authorization": {"connection_ids": ["conn-ds"], "models": [{"creator_id": "deepseek", "model_id": "deepseek-reasoner"}]}, "quota_policy": {}},
            {"credential_id": "cred-mm", "provider_access_id": "acc-mm", "kind": "api_key", "enabled": true, "secret_reference": "sec_mm", "authorization": {"connection_ids": ["conn-mm"], "models": [{"creator_id": "minimax", "model_id": "MiniMax-M1"}]}, "quota_policy": {}},
            {"credential_id": "cred-loc", "provider_access_id": "acc-loc", "kind": "local_identity", "enabled": true, "secret_reference": "", "authorization": {"connection_ids": ["conn-loc"], "models": [{"creator_id": "local", "model_id": "qwen2.5-coder:32b"}]}, "quota_policy": {}}
        ],
        "offerings": [
            {"offering_id": "off-or", "provider_access_id": "acc-or", "identity_state": "confirmed", "model": {"creator_id": "openrouter", "model_id": "or-model"}, "capabilities": ["text"], "context_window": 128000, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "off-ds", "provider_access_id": "acc-ds", "identity_state": "confirmed", "model": {"creator_id": "deepseek", "model_id": "deepseek-reasoner"}, "capabilities": ["text"], "context_window": 128000, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "off-mm", "provider_access_id": "acc-mm", "identity_state": "confirmed", "model": {"creator_id": "minimax", "model_id": "MiniMax-M1"}, "capabilities": ["text"], "context_window": 128000, "enabled": true, "stale": false, "priority": 1},
            {"offering_id": "off-loc", "provider_access_id": "acc-loc", "identity_state": "confirmed", "model": {"creator_id": "local", "model_id": "qwen2.5-coder:32b"}, "capabilities": ["text"], "context_window": 32768, "enabled": true, "stale": false, "priority": 1}
        ],
        "deployments": [
            {"deployment_id": "dep-or", "offering_id": "off-or", "connection_id": "conn-or", "wire_model_id": "anthropic/claude-sonnet-4", "priority": 1, "max_output_tokens": 4096, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "dep-ds", "offering_id": "off-ds", "connection_id": "conn-ds", "wire_model_id": "deepseek-reasoner", "priority": 1, "max_output_tokens": 4096, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "dep-mm", "offering_id": "off-mm", "connection_id": "conn-mm", "wire_model_id": "MiniMax-M1", "priority": 1, "max_output_tokens": 4096, "identity_confidence": "high", "probe_status": "passed"},
            {"deployment_id": "dep-loc", "offering_id": "off-loc", "connection_id": "conn-loc", "wire_model_id": "qwen2.5-coder:32b", "priority": 1, "max_output_tokens": 2048, "identity_confidence": "high", "probe_status": "passed"}
        ],
        "revocation_history": []
    });
    put_routing_doc(&client, &doc);

    let resolver = StorageProviderResolver::for_storage_client(Arc::clone(&client), cfg_dir);

    for (model_id, expected_text) in [
        ("or-model", "or-ok"),
        ("deepseek-reasoner", "ds-ok"),
        ("MiniMax-M1", "mm-ok"),
        ("qwen2.5-coder:32b", "local-ok"),
    ] {
        let resolved = resolver
            .resolve(&RouteLookup::for_model(OWNER_ID, model_id))
            .unwrap();
        let target = WireEndpointTarget::from_resolved(resolved, 1024);
        let provider = make_resilient(model_id, vec![target], None, None);
        let mut thoughts = String::new();
        let out = provider.stream(
            &ProviderRequest {
                model: model_id.into(),
                messages: vec![Message::text(Role::User, "hi")],
                round: 1,
            },
            &mut |it| {
                if let StreamItem::Thinking(t) = it {
                    thoughts.push_str(&t);
                }
            },
            &CancelToken::new(),
        );
        match out {
            ProviderOutcome::Completed { text, .. } => {
                assert_eq!(text, expected_text, "model={model_id}");
            }
            other => panic!("model={model_id} failed: {other:?}"),
        }
        if model_id == "deepseek-reasoner" {
            assert!(thoughts.contains("ds-thought"));
        }
    }

    server.join().unwrap();
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 4);
    // OpenRouter auto-attaches HTTP-Referer and X-Title headers!
    assert_eq!(
        reqs[0].headers.get("x-title").map(String::as_str),
        Some("Tofu")
    );
    assert!(reqs[0].headers.contains_key("http-referer"));
    // Local serve keyless route works cleanly without an API key!
    assert!(
        reqs[3]
            .headers
            .get("authorization")
            .is_none_or(|v| v == "Bearer "),
        "local_serve should not require a real bearer key: {:?}",
        reqs[3].headers.get("authorization")
    );

    let _ = fs::remove_dir_all(&dir);
}

// ── 3. OAuth token resolution, automatic refresh & Fernet re-seal writeback ──

struct MockOAuthRefresh {
    calls: AtomicUsize,
}

impl OAuthRefreshTransport for MockOAuthRefresh {
    fn post_refresh(
        &self,
        _url: &str,
        _content_type: &str,
        _body: &[u8],
    ) -> Result<OAuthHttpResponse, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(OAuthHttpResponse {
            status: 200,
            body: json!({
                "access_token": "oauth-fresh-access-999",
                "refresh_token": "oauth-rotated-refresh-999",
                "token_type": "Bearer",
                "expires_in": 7200
            })
            .to_string(),
        })
    }
}

#[test]
fn oauth_token_resolution_auto_refreshes_and_reseals_into_tofudb() {
    let dir = unique_test_dir("oauth");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let cfg_dir = dir.join("config");
    let key = write_fernet_key(&cfg_dir);

    let expired_oauth = json!({
        "provider": "codex",
        "access_token": "oauth-stale-token",
        "refresh_token": "oauth-initial-refresh",
        "expire": 1_700_000_050.0,
        "client_id": "test-client",
        "token_url": "https://auth.example.test/oauth/token"
    })
    .to_string();
    put_routing_secret(&client, "oauth_codex_1", &key, &expired_oauth);
    put_routing_doc(
        &client,
        &json!({
            "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
            "revision": 1,
            "creators": [{"creator_id": "openai", "name": "OpenAI"}],
            "models": [{"creator_id": "openai", "model_id": "gpt-5.4", "display_name": "GPT-5.4", "capabilities": ["text"], "context_window": 200000, "quality_rank": 98.0}],
            "providers": [{"provider_id": "codex-sub", "name": "Codex", "scope": "public"}],
            "provider_accesses": [{"provider_access_id": "acc-codex", "provider_id": "codex-sub", "enabled": true, "quota_policy": {}}],
            "connections": [{"connection_id": "conn-codex", "provider_access_id": "acc-codex", "base_url": "http://127.0.0.1:9/v1", "protocol": "openai", "priority": 1, "enabled": true}],
            "credentials": [{
                "credential_id": "cred-codex",
                "provider_access_id": "acc-codex",
                "kind": "oauth",
                "enabled": true,
                "secret_reference": "oauth_codex_1",
                "authorization": {
                    "connection_ids": ["conn-codex"],
                    "models": [{"creator_id": "openai", "model_id": "gpt-5.4"}]
                },
                "quota_policy": {}
            }],
            "offerings": [{"offering_id": "off-codex", "provider_access_id": "acc-codex", "identity_state": "confirmed", "model": {"creator_id": "openai", "model_id": "gpt-5.4"}, "capabilities": ["text"], "context_window": 200000, "enabled": true, "stale": false, "priority": 1}],
            "deployments": [{"deployment_id": "dep-codex", "offering_id": "off-codex", "connection_id": "conn-codex", "wire_model_id": "gpt-5.4", "priority": 1, "max_output_tokens": 4096, "identity_confidence": "high", "probe_status": "passed"}],
            "revocation_history": []
        }),
    );

    let transport = Arc::new(MockOAuthRefresh {
        calls: AtomicUsize::new(0),
    });
    let mgr = OAuthTokenManager::with_clock(
        Arc::new(Arc::clone(&client)),
        Arc::clone(&transport) as Arc<dyn OAuthRefreshTransport>,
        SecretKeySource::Explicit(key),
        Arc::new(|| 1_700_000_000.0),
    );
    let resolver = StorageProviderResolver::for_storage_client(Arc::clone(&client), cfg_dir)
        .with_oauth_manager(mgr);

    // 1st resolve: within 300s buffer -> refreshes via MockOAuthRefresh and re-seals into tofu-db!
    let route1 = resolver
        .resolve(&RouteLookup::for_model(OWNER_ID, "gpt-5.4"))
        .unwrap();
    assert!(route1.oauth_bearer);
    assert_eq!(route1.api_key, "oauth-fresh-access-999");
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

    let target = WireEndpointTarget::from_resolved(route1, 1024);
    assert_eq!(target.api_key, "");
    assert!(target.extra_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("authorization") && v == "Bearer oauth-fresh-access-999"
    }));

    // 2nd resolve: reads the newly re-sealed token from tofu-db -> ZERO second refresh!
    let route2 = resolver
        .resolve(&RouteLookup::for_model(OWNER_ID, "gpt-5.4"))
        .unwrap();
    assert_eq!(route2.api_key, "oauth-fresh-access-999");
    assert_eq!(transport.calls.load(Ordering::SeqCst), 1);

    // Also verify OAuthProviderKind parser covers all 4 families.
    assert_eq!(
        OAuthProviderKind::parse("claude"),
        Some(OAuthProviderKind::Claude)
    );
    assert_eq!(
        OAuthProviderKind::parse("gemini"),
        Some(OAuthProviderKind::Gemini)
    );
    assert_eq!(
        OAuthProviderKind::parse("kimi"),
        Some(OAuthProviderKind::Kimi)
    );

    let _ = fs::remove_dir_all(&dir);
}

// ── 4. ProviderCircuitBreaker open -> failover -> half-open recovery ─────────

#[test]
fn circuit_breaker_opens_routes_around_primary_and_recovers_after_cooldown() {
    let err_503 = status_json_response(
        503,
        "Service Unavailable",
        &json!({"error": {"message": "down"}}),
    );
    let ok_primary = sse_response(&[
        &json!({"choices": [{"delta": {"content": "from-primary"}, "finish_reason": "stop"}]})
            .to_string(),
        "[DONE]",
    ]);
    let ok_secondary = sse_response(&[
        &json!({"choices": [{"delta": {"content": "from-secondary"}, "finish_reason": "stop"}]})
            .to_string(),
        "[DONE]",
    ]);

    let (primary_url, primary_reqs, s1) =
        spawn_scripted_http_server(vec![err_503.clone(), err_503, ok_primary]);
    let (secondary_url, secondary_reqs, s2) = spawn_scripted_http_server(vec![
        ok_secondary.clone(),
        ok_secondary.clone(),
        ok_secondary,
    ]);

    let clock_ms = Arc::new(AtomicU64::new(1_000_000));
    let clock_ref = Arc::clone(&clock_ms);
    let breaker = ProviderCircuitBreaker::with_clock(
        2,
        Duration::from_secs(30),
        Arc::new(move || clock_ref.load(Ordering::SeqCst)),
    );

    let primary_target = WireEndpointTarget {
        wire_model_id: "gpt-4.1".into(),
        base_url: format!("{primary_url}/v1"),
        api_key: "sk-1".into(),
        protocol: Protocol::OpenAi,
        extra_headers: Vec::new(),
        inference_profile: None,
        max_tokens: 256,
    };
    let primary_key = primary_target.endpoint_key();
    let secondary_target = WireEndpointTarget {
        wire_model_id: "gpt-4.1".into(),
        base_url: format!("{secondary_url}/v1"),
        api_key: "sk-2".into(),
        protocol: Protocol::OpenAi,
        extra_headers: Vec::new(),
        inference_profile: None,
        max_tokens: 256,
    };

    let provider = make_resilient(
        "gpt-4.1",
        vec![primary_target, secondary_target],
        None,
        Some(Arc::clone(&breaker)),
    );
    let req = ProviderRequest {
        model: "gpt-4.1".into(),
        messages: vec![Message::text(Role::User, "ping")],
        round: 1,
    };

    // Call 1: primary fails once (count=1 < 2), immediately fails over to secondary.
    let r1 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(r1, ProviderOutcome::Completed { ref text, .. } if text == "from-secondary"));
    assert_eq!(breaker.state(&primary_key), CircuitState::Closed);
    assert_eq!(primary_reqs.lock().unwrap().len(), 1);

    // Call 2: primary fails a 2nd consecutive time -> trips circuit OPEN -> fails over to secondary!
    let r2 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(r2, ProviderOutcome::Completed { ref text, .. } if text == "from-secondary"));
    assert_eq!(breaker.state(&primary_key), CircuitState::Open);
    assert_eq!(primary_reqs.lock().unwrap().len(), 2);

    // Call 3 (within cooldown): primary is SKIPPED completely (still 2 requests!), hits secondary directly!
    let r3 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(r3, ProviderOutcome::Completed { ref text, .. } if text == "from-secondary"));
    assert_eq!(primary_reqs.lock().unwrap().len(), 2);
    assert_eq!(secondary_reqs.lock().unwrap().len(), 3);

    // Advance clock past 30s cooldown -> HalfOpen probe hits primary, succeeds, and closes circuit!
    clock_ms.fetch_add(35_000, Ordering::SeqCst);
    assert_eq!(breaker.state(&primary_key), CircuitState::HalfOpen);
    let r4 = provider.stream(&req, &mut |_| {}, &CancelToken::new());
    assert!(matches!(r4, ProviderOutcome::Completed { ref text, .. } if text == "from-primary"));
    assert_eq!(breaker.state(&primary_key), CircuitState::Closed);

    s1.join().unwrap();
    s2.join().unwrap();
}

// ── 5. Context L1 artifact offload + L2 auto-compaction against real tofu-db ─

struct ScriptedProvider {
    responses: Mutex<Vec<ProviderOutcome>>,
    seen_requests: Mutex<Vec<ProviderRequest>>,
}

impl ProviderPort for ScriptedProvider {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        self.seen_requests.lock().unwrap().push(request.clone());
        let mut queue = self.responses.lock().unwrap();
        let outcome = if queue.is_empty() {
            ProviderOutcome::Completed {
                text: "Completed.".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({}),
            }
        } else {
            queue.remove(0)
        };
        drop(queue);
        if let ProviderOutcome::Completed {
            ref text,
            ref tool_calls,
            ..
        } = outcome
        {
            if !text.is_empty() {
                on_item(StreamItem::Text(text.clone()));
            }
            for call in tool_calls {
                on_item(StreamItem::ToolCall(call.clone()));
            }
        }
        outcome
    }
}

struct TestStorageOffloader {
    client: Arc<StorageV2Client>,
    conversation_id: String,
    seq: AtomicU64,
}

impl ArtifactOffloadPort for TestStorageOffloader {
    fn offload_tool_result(
        &self,
        tool_call_id: &str,
        tool_name: &str,
        content: &str,
    ) -> Result<String, String> {
        let idx = self.seq.fetch_add(1, Ordering::Relaxed);
        let key = format!("offload-{tool_name}-{tool_call_id}-{idx}");
        let storage_key = format!("{}:{key}", self.conversation_id);
        let payload = json!({
            "namespace": ARTIFACT_NAMESPACE,
            "key": storage_key,
            "value": {
                "key": key,
                "owner_user_id": OWNER_ID,
                "conversation_id": self.conversation_id,
                "content": content,
                "tags": ["tool_offload"],
                "updated_at_ms": now_unix_ms(),
            }
        });
        self.client
            .command(
                "record.put",
                payload.as_object(),
                Some(&format!("test-offload-{idx}")),
                None,
            )
            .map_err(|e| e.message)?;
        Ok(key)
    }
}

struct SimpleProjection {
    seq: AtomicU64,
    rev: AtomicU64,
}
impl StorageProjection for SimpleProjection {
    fn prepare(
        &self,
        _id: &StorageIdentity,
        event: &Value,
        terminal: Option<&Value>,
    ) -> Result<PreparedTurnEvent, tofu_core_rs::engine::ports::StoreError> {
        let status = if terminal.is_some() {
            "completed"
        } else {
            "running"
        };
        Ok(PreparedTurnEvent {
            projection: json!({"content": ""}).as_object().unwrap().clone(),
            base_revision: self.rev.fetch_add(1, Ordering::SeqCst),
            status: status.to_owned(),
            settlement: if terminal.is_some() {
                json!({"outcome": "completed"}).as_object().unwrap().clone()
            } else {
                serde_json::Map::new()
            },
            error: Value::Null,
            event_type: if terminal.is_some() {
                "terminal_settlement".into()
            } else {
                "projection_updated".into()
            },
            event_payload: json!({"updateKind": event["type"]})
                .as_object()
                .unwrap()
                .clone(),
            sequence: self.seq.fetch_add(1, Ordering::SeqCst),
            now_ms: now_unix_ms(),
        })
    }
}

struct DummyRequeue;
impl SteerRequeue for DummyRequeue {
    fn confirm(
        &self,
        _: &StorageIdentity,
        _: &[Value],
    ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
        Ok(())
    }
    fn requeue(
        &self,
        _: &StorageIdentity,
        _: &Value,
        _: &str,
    ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
        Ok(())
    }
}

struct CollectSink(Mutex<Vec<Value>>);
impl EventSink for CollectSink {
    fn publish(&self, event: &Value) {
        self.0.lock().unwrap().push(event.clone());
    }
}

#[test]
fn context_l1_artifact_offload_and_l2_summary_compaction_with_real_tofudb() {
    let dir = unique_test_dir("context");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let big_file = format!("HEAD-MARKER-{}TAIL-MARKER", "Z".repeat(14_000));
    fs::write(ws.join("big.txt"), &big_file).unwrap();

    // Seed conversation, turn, and attempt in real tofu-db via `turn.create_pair`.
    let conv_id = "conv-ctx-1";
    let (turn_id, attempt_id) = create_turn_pair(
        &client,
        conv_id,
        "Read big.txt now.",
        json!({"model": "claude-sonnet-4"}),
        "pair-ctx-1",
    );
    let task_id = format!("conversation-attempt:{attempt_id}");
    // Dispatch, claim, and start the attempt so StorageV2DurableStore has a real live running attempt!
    dispatch_attempt_worker(
        &client,
        OWNER_ID,
        &attempt_id,
        now_unix_ms(),
        "dispatch-ctx-1",
    )
    .unwrap();
    let job = claim_next_worker_job(
        &client,
        "test-ctx-worker",
        &["conversation-attempt"],
        now_unix_ms(),
        60_000,
        "claim-ctx-1",
    )
    .unwrap();
    let claim = WorkerClaim::from_job_document(&job, "test-ctx-worker").unwrap();
    start_attempt(
        &client,
        OWNER_ID,
        &attempt_id,
        &task_id,
        &claim,
        None,
        "start-ctx-1",
    )
    .unwrap();

    let identity = StorageIdentity {
        owner_user_id: OWNER_ID,
        conversation_id: conv_id.into(),
        task_id: task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let turn_doc = read_turn_record(&client, OWNER_ID, conv_id, &turn_id).unwrap();
    let base_rev = turn_doc["projectionRevision"].as_u64().unwrap_or(0);
    let store = StorageV2DurableStore::new(
        Arc::clone(&client),
        identity,
        CheckpointArchive {
            archive_id: format!("ckpt-{attempt_id}"),
            created_at_ms: now_unix_ms(),
        },
        Arc::new(SimpleProjection {
            seq: AtomicU64::new(1),
            rev: AtomicU64::new(base_rev),
        }),
        Arc::new(DummyRequeue),
    )
    .unwrap()
    .with_publication_fence(claim.to_json(), None);

    // Provider sequence:
    // 1. Round 1 -> calls `read_file` on big.txt (triggers L1 offload to subagent_artifact_v1!).
    // 2. Round 2 preflight exceeds tight context_window -> summary request returns compact summary!
    // 3. Round 2 actual -> settles final answer with usage!
    let provider = ScriptedProvider {
        responses: Mutex::new(vec![
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![ToolCall {
                    id: "tc-big".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "big.txt"}).to_string(),
                }],
                finish_reason: "tool_calls".into(),
                usage: json!({"prompt_tokens": 500, "completion_tokens": 50}),
            },
            ProviderOutcome::Completed {
                text: "Summary: inspected big.txt and offloaded full content to artifact.".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 200, "completion_tokens": 30}),
            },
            ProviderOutcome::Completed {
                text: "Compacted and done.".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 180, "completion_tokens": 20}),
            },
        ]),
        seen_requests: Mutex::new(Vec::new()),
    };

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, &task_id, None, None)
        .with_storage(Arc::clone(&client), conv_id);
    let offloader = TestStorageOffloader {
        client: Arc::clone(&client),
        conversation_id: conv_id.into(),
        seq: AtomicU64::new(1),
    };
    let sink = CollectSink(Mutex::new(Vec::new()));
    let mut ctx_cfg = ContextBudgetConfig::new(conv_id, 1800, 200);
    ctx_cfg.max_inline_tool_chars = 3000;

    let initial_messages = vec![
        Message::text(Role::System, "System prompt."),
        Message::text(
            Role::User,
            format!("Older context: {}", "word ".repeat(350)),
        ),
        Message::text(
            Role::Assistant,
            format!("Older reply: {}", "fact ".repeat(350)),
        ),
        Message::text(Role::User, "Read big.txt now."),
    ];

    let outcome = run_with_runtime(
        &SessionConfig {
            task_id: task_id.clone(),
            attempt_id,
            turn_id,
            owner_user_id: OWNER_ID,
            primary_model: "claude-sonnet-4".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        },
        initial_messages,
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &NoopRedactor,
            pause: &|_| {},
        },
        &RuntimeOptions {
            context_budget: Some(ctx_cfg),
            artifact_offloader: Some(&offloader),
            enable_tool_input_repair: true,
            tool_schemas: Some(&tools.tool_schemas),
            enable_streaming_tool_exec: false,
            emit_round_usage: true,
            approval_gate: None,
        },
        &CancelToken::new(),
    );

    assert_eq!(outcome.kind, TerminalKind::Done);
    assert!(outcome.terminal_committed);
    assert_eq!(outcome.content, "Compacted and done.");

    // Verify `tool_compacted` was emitted and the full artifact is retrievable via `read_artifact`!
    let compacted_ev = outcome
        .events
        .iter()
        .find(|e| e["type"] == "tool_compacted")
        .expect("expected tool_compacted event");
    assert_eq!(compacted_ev["compactionLayer"], "L1");
    let preview = compacted_ev["compactedContent"].as_str().unwrap();
    assert!(preview.contains("HEAD-MARKER-"));
    assert!(preview.contains("TAIL-MARKER"));
    assert!(preview.contains("offload-read_file-tc-big-1"));

    let read_back = tools.run(
        &ToolCall {
            id: "check-art".into(),
            name: "read_artifact".into(),
            arguments: json!({"artifact_id": "offload-read_file-tc-big-1"}).to_string(),
        },
        &CancelToken::new(),
    );
    match read_back {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            assert!(output.contains("HEAD-MARKER-"));
            assert!(output.contains("TAIL-MARKER"));
        }
        other => panic!("unexpected read_artifact result: {other:?}"),
    }

    // Verify L2 compaction emitted `compaction` + `compaction_done` AND persisted archive to tofu-db!
    assert!(outcome.events.iter().any(|e| e["type"] == "compaction"));
    assert!(outcome
        .events
        .iter()
        .any(|e| e["type"] == "compaction_done"));
    assert!(outcome.events.iter().any(|e| e["type"] == "round_usage"));
    assert_eq!(outcome.usage_totals.rounds, 2);
    assert_eq!(outcome.usage_totals.input_tokens, 680);
    assert_eq!(outcome.usage_totals.output_tokens, 70);
    assert!(outcome.usage_totals.estimated_cost_usd > 0.0);

    let archives = list_compaction_archives(&client, OWNER_ID, conv_id).unwrap();
    let archive_rows = archives
        .as_array()
        .or_else(|| archives.get("archives").and_then(Value::as_array))
        .expect("archives array");
    assert!(
        archive_rows.iter().any(|row| row["trigger"] == "window"),
        "expected window compaction archive in tofu-db: {archives}"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ── 6. Tool-input JSON repair & schema rejection before mutating intent ──────

#[test]
fn tool_input_repair_salvages_malformed_json_and_blocks_schema_violation_before_intent() {
    let dir = unique_test_dir("repair");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("hello.txt"), "hello world").unwrap();

    let provider = ScriptedProvider {
        responses: Mutex::new(vec![
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![
                    // Malformed JSON (markdown fence + single quotes + trailing comma) -> salvaged!
                    ToolCall {
                        id: "c-read".into(),
                        name: "read_file".into(),
                        arguments: "```json\n{'path': 'hello.txt',}\n```".into(),
                    },
                    // Schema-invalid mutating write_file (missing required `content`) -> refused BEFORE intent!
                    ToolCall {
                        id: "c-bad-write".into(),
                        name: "write_file".into(),
                        arguments: r#"{"path": "should_not_exist.txt"}"#.into(),
                    },
                ],
                finish_reason: "tool_calls".into(),
                usage: json!({"prompt_tokens": 40, "completion_tokens": 20}),
            },
            ProviderOutcome::Completed {
                text: "done".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({"prompt_tokens": 60, "completion_tokens": 10}),
            },
        ]),
        seen_requests: Mutex::new(Vec::new()),
    };

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, "t-rep", None, None);
    let schemas = builtin_tool_schemas();
    let store = MemoryStore::default();
    let sink = CollectSink(Mutex::new(Vec::new()));

    let outcome = run_with_runtime(
        &SessionConfig {
            task_id: "t-rep".into(),
            attempt_id: "a-rep".into(),
            turn_id: "turn-rep".into(),
            owner_user_id: OWNER_ID,
            primary_model: "gpt-4.1".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        },
        vec![Message::text(Role::User, "test repair")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &NoopRedactor,
            pause: &|_| {},
        },
        &RuntimeOptions {
            context_budget: None,
            artifact_offloader: None,
            enable_tool_input_repair: true,
            tool_schemas: Some(&schemas),
            enable_streaming_tool_exec: false,
            emit_round_usage: false,
            approval_gate: None,
        },
        &CancelToken::new(),
    );

    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(outcome.tools.len(), 2);
    assert!(!outcome.tools[0].is_error);
    assert_eq!(outcome.tools[0].result, "hello world");
    assert!(outcome.tools[1].is_error);
    assert!(outcome.tools[1].result.contains("content"));
    assert!(!ws.join("should_not_exist.txt").exists());
    // Refused BEFORE durable `tool_effect` intent commit!
    assert!(outcome
        .events
        .iter()
        .any(|e| e["type"] == "tool_schema_rejected" && e["toolName"] == "write_file"));
    assert!(
        !outcome.events.iter().any(|e| e["type"] == "tool_effect"),
        "schema-invalid mutating call must commit ZERO tool_effect intents"
    );

    let _ = fs::remove_dir_all(&dir);
}

// ── 7. Concurrent streaming read-only tool pre-execution ─────────────────────

struct ConcurrentStreamProvider {
    read_started: Arc<Barrier>,
    round_count: AtomicUsize,
}

impl ProviderPort for ConcurrentStreamProvider {
    fn stream(
        &self,
        _request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        let n = self.round_count.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            let ro_call = ToolCall {
                id: "ro-1".into(),
                name: "slow_read".into(),
                arguments: r#"{"k":"v"}"#.into(),
            };
            let mut_call = ToolCall {
                id: "mut-1".into(),
                name: "write_item".into(),
                arguments: r#"{"k":"w"}"#.into(),
            };
            // Announce read-only call mid-stream, then wait on barrier proving
            // the engine started running `slow_read` BEFORE the stream finished!
            on_item(StreamItem::ToolCall(ro_call.clone()));
            self.read_started.wait();
            on_item(StreamItem::ToolCall(mut_call.clone()));
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![ro_call, mut_call],
                finish_reason: "tool_calls".into(),
                usage: json!({}),
            }
        } else {
            ProviderOutcome::Completed {
                text: "all-done".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({}),
            }
        }
    }
}

struct BarrierToolPort {
    read_started: Arc<Barrier>,
    ro_invocations: AtomicUsize,
    mut_ran_after_stream: Arc<AtomicBool>,
    stream_done_flag: Arc<AtomicBool>,
}

impl ToolPort for BarrierToolPort {
    fn effect_class(&self, name: &str) -> EffectClass {
        if name == "slow_read" {
            EffectClass::ReadOnly
        } else {
            EffectClass::Mutating
        }
    }

    fn run(&self, call: &ToolCall, _cancel: &CancelToken) -> ToolRun {
        if call.name == "slow_read" {
            let count = self.ro_invocations.fetch_add(1, Ordering::SeqCst);
            if count == 0 {
                self.read_started.wait();
            }
            ToolRun::Finished {
                output: "pre-exec-read-ok".into(),
                is_error: false,
            }
        } else {
            // Mutating tool must NEVER run while streaming; only after stream finished!
            self.mut_ran_after_stream.store(
                self.stream_done_flag.load(Ordering::SeqCst),
                Ordering::SeqCst,
            );
            ToolRun::Finished {
                output: "mut-ok".into(),
                is_error: false,
            }
        }
    }
}

#[test]
fn concurrent_streaming_executes_readonly_during_stream_and_barriers_mutating() {
    let barrier = Arc::new(Barrier::new(2));
    let stream_done = Arc::new(AtomicBool::new(false));
    let mut_after = Arc::new(AtomicBool::new(false));

    struct FlagWrapper {
        inner: ConcurrentStreamProvider,
        done_flag: Arc<AtomicBool>,
    }
    impl ProviderPort for FlagWrapper {
        fn stream(
            &self,
            request: &ProviderRequest,
            on_item: &mut dyn FnMut(StreamItem),
            cancel: &CancelToken,
        ) -> ProviderOutcome {
            let out = self.inner.stream(request, on_item, cancel);
            self.done_flag.store(true, Ordering::SeqCst);
            out
        }
    }

    let provider = FlagWrapper {
        inner: ConcurrentStreamProvider {
            read_started: Arc::clone(&barrier),
            round_count: AtomicUsize::new(0),
        },
        done_flag: Arc::clone(&stream_done),
    };
    let tools = BarrierToolPort {
        read_started: barrier,
        ro_invocations: AtomicUsize::new(0),
        mut_ran_after_stream: Arc::clone(&mut_after),
        stream_done_flag: stream_done,
    };
    let store = MemoryStore::default();
    let sink = CollectSink(Mutex::new(Vec::new()));

    let outcome = run_with_runtime(
        &SessionConfig {
            task_id: "t-conc".into(),
            attempt_id: "a-conc".into(),
            turn_id: "turn-conc".into(),
            owner_user_id: OWNER_ID,
            primary_model: "gpt-4.1".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        },
        vec![Message::text(Role::User, "go")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &NoopRedactor,
            pause: &|_| {},
        },
        &RuntimeOptions {
            context_budget: None,
            artifact_offloader: None,
            enable_tool_input_repair: true,
            tool_schemas: None,
            enable_streaming_tool_exec: true,
            emit_round_usage: false,
            approval_gate: None,
        },
        &CancelToken::new(),
    );

    assert_eq!(outcome.kind, TerminalKind::Done);
    // `slow_read` ran ONCE (during streaming, NOT re-executed after stream!).
    assert_eq!(tools.ro_invocations.load(Ordering::SeqCst), 1);
    // `write_item` ran strictly AFTER stream ended and behind its `tool_effect` intent!
    assert!(mut_after.load(Ordering::SeqCst));
    assert_eq!(outcome.tools[0].result, "pre-exec-read-ok");
    assert_eq!(outcome.tools[1].result, "mut-ok");
    assert!(outcome
        .events
        .iter()
        .any(|e| e["type"] == "tool_effect" && e["toolName"] == "write_item"));
}

// ── 8. Human approval gate + ask_human pause/resume/cancel ───────────────────

struct TestApprovalGate {
    required: HashSet<String>,
    gates: Arc<PendingHumanGateRegistry>,
    registry: Arc<ActiveTurnRegistry>,
    task_id: String,
}

impl ApprovalGatePort for TestApprovalGate {
    fn requires_approval(&self, call: &ToolCall) -> bool {
        self.required.contains(&call.name)
    }

    fn await_approval(
        &self,
        guidance_id: &str,
        call: &ToolCall,
        cancel: &CancelToken,
    ) -> ApprovalDecision {
        let waiter = self.gates.open_gate(OWNER_ID, guidance_id, cancel).unwrap();
        self.registry.set_status(&self.task_id, "waiting_human");
        let ans = loop {
            if cancel.is_cancelled() {
                break None;
            }
            if let Some(a) = waiter.wait_timeout(Duration::from_millis(20)) {
                break Some(a);
            }
        };
        self.registry.set_status(&self.task_id, "running");
        match ans {
            None => ApprovalDecision::Cancelled,
            Some(r) if r.eq_ignore_ascii_case("approve") => ApprovalDecision::Approved,
            Some(r) => ApprovalDecision::Denied(format!("denied {}: {r}", call.name)),
        }
    }
}

#[test]
fn human_approval_gate_and_ask_human_pause_resume_and_cancel() {
    let dir = unique_test_dir("human-gate");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();

    let registry = ActiveTurnRegistry::new();
    let gates = PendingHumanGateRegistry::new();
    let cancel = CancelToken::new();
    let _guard = registry
        .register(ActiveTurnRegistration {
            owner_user_id: OWNER_ID,
            task_id: "t-gate".into(),
            conversation_id: "c-gate".into(),
            turn_id: "turn-gate".into(),
            attempt_id: "a-gate".into(),
            status: "running".into(),
            cancel: cancel.clone(),
            pid: None,
        })
        .unwrap();

    let provider = ScriptedProvider {
        responses: Mutex::new(vec![
            ProviderOutcome::Completed {
                text: String::new(),
                tool_calls: vec![
                    ToolCall {
                        id: "w-ok".into(),
                        name: "write_file".into(),
                        arguments: json!({"path": "approved.txt", "content": "yes"}).to_string(),
                    },
                    ToolCall {
                        id: "w-no".into(),
                        name: "write_file".into(),
                        arguments: json!({"path": "denied.txt", "content": "no"}).to_string(),
                    },
                ],
                finish_reason: "tool_calls".into(),
                usage: json!({}),
            },
            ProviderOutcome::Completed {
                text: "finished".into(),
                tool_calls: Vec::new(),
                finish_reason: "stop".into(),
                usage: json!({}),
            },
        ]),
        seen_requests: Mutex::new(Vec::new()),
    };

    let gates_bg = Arc::clone(&gates);
    let resolver_thread = thread::spawn(move || {
        // Resolve gate 0 with approve, then gate 1 with deny!
        let deadline = Instant::now() + Duration::from_secs(5);
        while gates_bg
            .resolve_owned(OWNER_ID, "approve:a-gate:1:0", "approve")
            .is_none()
        {
            assert!(Instant::now() < deadline, "timed out waiting for gate 0");
            thread::sleep(Duration::from_millis(10));
        }
        while gates_bg
            .resolve_owned(OWNER_ID, "approve:a-gate:1:1", "nope")
            .is_none()
        {
            assert!(Instant::now() < deadline, "timed out waiting for gate 1");
            thread::sleep(Duration::from_millis(10));
        }
    });

    let tools = ProductionToolPort::new(
        ws.clone(),
        OWNER_ID,
        "t-gate",
        Some(Arc::clone(&registry)),
        None,
    )
    .with_human_gates(Arc::clone(&gates));
    let gate = TestApprovalGate {
        required: HashSet::from(["write_file".to_owned()]),
        gates: Arc::clone(&gates),
        registry: Arc::clone(&registry),
        task_id: "t-gate".into(),
    };
    let store = MemoryStore::default();
    let sink = CollectSink(Mutex::new(Vec::new()));

    let outcome = run_with_runtime(
        &SessionConfig {
            task_id: "t-gate".into(),
            attempt_id: "a-gate".into(),
            turn_id: "turn-gate".into(),
            owner_user_id: OWNER_ID,
            primary_model: "gpt-4.1".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: AUTO_TURN_RETRY_MAX,
        },
        vec![Message::text(Role::User, "write two files")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &NoopRedactor,
            pause: &|_| {},
        },
        &RuntimeOptions {
            approval_gate: Some(&gate),
            ..Default::default()
        },
        &cancel,
    );
    resolver_thread.join().unwrap();

    assert_eq!(outcome.kind, TerminalKind::Done);
    assert_eq!(fs::read_to_string(ws.join("approved.txt")).unwrap(), "yes");
    assert!(!ws.join("denied.txt").exists());
    assert!(outcome
        .events
        .iter()
        .any(|e| e["type"] == "approval_required"));
    assert!(outcome
        .events
        .iter()
        .any(|e| e["type"] == "human_guidance_request"));

    // Now test `ask_human` directly: resolve via PendingHumanGateRegistry, then test cancel.
    let gates_ask = Arc::clone(&gates);
    let ask_thread = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(3);
        while gates_ask
            .resolve_owned(OWNER_ID, "custom-gid-1", "Use PostgreSQL")
            .is_none()
        {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    });
    let ask_res = tools.run(
        &ToolCall {
            id: "ask-1".into(),
            name: "ask_human".into(),
            arguments: json!({"guidance_id": "custom-gid-1", "question": "Which DB?"}).to_string(),
        },
        &CancelToken::new(),
    );
    ask_thread.join().unwrap();
    match ask_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error);
            assert!(output.contains("Use PostgreSQL"));
        }
        other => panic!("unexpected ask_human result: {other:?}"),
    }

    // Cancellation while waiting in `ask_human` wakes promptly as Cancelled.
    let c2 = CancelToken::new();
    let c2_bg = c2.clone();
    let cancel_thread = thread::spawn(move || {
        thread::sleep(Duration::from_millis(60));
        c2_bg.cancel("user_abort");
    });
    let cancelled_res = tools.run(
        &ToolCall {
            id: "ask-2".into(),
            name: "ask_human".into(),
            arguments: json!({"guidance_id": "never-answered", "question": "Wait?"}).to_string(),
        },
        &c2,
    );
    cancel_thread.join().unwrap();
    assert!(matches!(
        cancelled_res,
        ToolRun::Cancelled { entered: true }
    ));

    let _ = fs::remove_dir_all(&dir);
}

// ── 9. Native patch/move/delete/git/todo + DomainCliPool dispatch ────────────

#[test]
fn native_patch_git_todo_and_domain_cli_pool_dispatch() {
    let dir = unique_test_dir("native-domain");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("alpha.txt"), "line1\nline2\nline3\n").unwrap();

    // Fake domain CLI speaking `<bin> jsonl`.
    let fake_browser = dir.join("fake-browser-cli.sh");
    fs::write(
        &fake_browser,
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  printf '{"id":%s,"ok":true,"result":{"navigated":true,"domain":"browser"}}\n' "$id"
done
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_browser, fs::Permissions::from_mode(0o755)).unwrap();

    let mut bins = HashMap::new();
    bins.insert(DomainKind::Browser, fake_browser);
    let pool = DomainCliPool::new(bins, Vec::new());

    let port = ProductionToolPort::new(ws.clone(), OWNER_ID, "t-nat", None, None)
        .with_domain_cli(Arc::clone(&pool));
    let cancel = CancelToken::new();

    // 1. apply_patch
    let patch =
        "--- a/alpha.txt\n+++ b/alpha.txt\n@@ -1,3 +1,3 @@\n line1\n-line2\n+LINE_TWO\n line3\n";
    let res = port.run(
        &ToolCall {
            id: "p1".into(),
            name: "apply_patch".into(),
            arguments: json!({"patch": patch}).to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(
            res,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{res:?}"
    );
    assert_eq!(
        fs::read_to_string(ws.join("alpha.txt")).unwrap(),
        "line1\nLINE_TWO\nline3\n"
    );

    // 2. move_file & delete_file
    let mv = port.run(
        &ToolCall {
            id: "m1".into(),
            name: "move_file".into(),
            arguments: json!({"source": "alpha.txt", "destination": "beta.txt"}).to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        mv,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));
    assert!(!ws.join("alpha.txt").exists());
    assert!(ws.join("beta.txt").exists());

    let del = port.run(
        &ToolCall {
            id: "d1".into(),
            name: "delete_file".into(),
            arguments: json!({"path": "beta.txt"}).to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        del,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));
    assert!(!ws.join("beta.txt").exists());

    // 3. todo_write & todo_list
    let tw = port.run(
        &ToolCall {
            id: "td1".into(),
            name: "todo_write".into(),
            arguments: json!({"items": [{"id": "1", "text": "Ship Phase 4", "done": true}]})
                .to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        tw,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));
    let tl = port.run(
        &ToolCall {
            id: "td2".into(),
            name: "todo_list".into(),
            arguments: "{}".into(),
        },
        &cancel,
    );
    match tl {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error);
            assert!(output.contains("Ship Phase 4"));
        }
        other => panic!("unexpected todo_list: {other:?}"),
    }

    // 4. Domain CLI pool dispatch (`browser_navigate`)
    let br = port.run(
        &ToolCall {
            id: "br1".into(),
            name: "browser_navigate".into(),
            arguments: json!({"url": "https://example.com"}).to_string(),
        },
        &cancel,
    );
    match br {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            assert!(output.contains("\"navigated\": true"));
        }
        other => panic!("unexpected browser_navigate: {other:?}"),
    }

    pool.close();
    let _ = fs::remove_dir_all(&dir);
}

// ── 10. Live `tofu-engine serve` + real `tofu-db` + real `tofu-pyhost` ───────

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn ensure_pyhost_binary(out_target: &Path) -> PathBuf {
    let pyhost_dir = repo_root().join("packages").join("tofu-pyhost");
    let status = Command::new("cargo")
        .args(["build", "--locked", "--offline", "--bin", "tofu-pyhost"])
        .current_dir(&pyhost_dir)
        .env("CARGO_TARGET_DIR", out_target)
        .status()
        .expect("failed invoking cargo build for tofu-pyhost");
    assert!(status.success(), "cargo build tofu-pyhost failed");
    out_target.join("debug").join("tofu-pyhost")
}

#[test]
fn live_tofu_engine_serve_end_to_end_with_tofudb_pyhost_documents_and_steer() {
    let dir = unique_test_dir("live-serve-p4");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let storage_cfg = dir.join("storage.json");
    db.write_storage_config(&storage_cfg);
    let data_root = dir.join("data");
    fs::create_dir_all(&data_root).unwrap();
    let control_file = dir.join("control.json");

    // Build real `tofu-pyhost` binary into isolated temp target dir (cleaned on test exit).
    let pyhost_target = dir.join("pyhost-target");
    let pyhost_bin = ensure_pyhost_binary(&pyhost_target);
    let pyhost_worker = repo_root().join("packages/tofu-pyhost/worker.py");
    let venv_python = repo_root().join(".venv/bin/python3");
    let python_bin = if venv_python.is_file() {
        venv_python
    } else {
        PathBuf::from("python3")
    };

    // Quick direct smoke of `PyHostClient` verifying out-of-process `plugins.list`.
    let py_client = PyHostClient::new(PyHostClientConfig {
        pyhost_bin: pyhost_bin.clone(),
        python_bin: Some(python_bin.clone()),
        worker_script: Some(pyhost_worker.clone()),
        workspace: Some(data_root.clone()),
        allow_plugins: Vec::new(),
        plugin_dirs: Vec::new(),
        plugin_modules: Vec::new(),
        request_timeout_ms: 20_000,
    });
    let smoke_res = py_client
        .invoke_plugins(OWNER_ID, "plugins.list", &json!({}), &CancelToken::new())
        .unwrap();
    assert!(smoke_res["tools"].is_array());
    py_client.close();

    // Scripted loopback OpenAI SSE server driving a 3-round Turn inside live `tofu-engine serve`:
    // Round 1: calls `pptx_create` via out-of-process `tofu-pyhost`!
    // Round 2: calls `pptx_read` via out-of-process `tofu-pyhost` (and receives our live steer!).
    // Round 3: returns final answer echoing both PPTX slide content and steer notice.
    let (r1_tx, r1_rx) = mpsc::channel::<()>();
    let (steer_tx, steer_rx) = mpsc::channel::<()>();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let provider_addr = listener.local_addr().unwrap();
    let captured_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured_bg = Arc::clone(&captured_bodies);

    let server_thread = thread::spawn(move || {
        // Round 1: pptx_create
        let (mut s1, _) = listener.accept().unwrap();
        if let Some(req) = read_http_request(&mut s1) {
            captured_bg.lock().unwrap().push(req.body);
        }
        let r1 = sse_response(&[
            &json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-pptx-create",
                            "type": "function",
                            "function": {
                                "name": "pptx_create",
                                "arguments": json!({
                                    "path": "deck.pptx",
                                    "slides": [{"title": "Phase 4 Rust Runtime", "body": "Zero libpython"}]
                                }).to_string()
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 120, "completion_tokens": 45}
            })
            .to_string(),
            "[DONE]",
        ]);
        s1.write_all(r1.as_bytes()).unwrap();
        drop(s1);
        let _ = r1_tx.send(());
        // Wait for live `steer` RPC to land before delivering Round 2!
        let _ = steer_rx.recv_timeout(Duration::from_secs(10));

        // Round 2: pptx_read
        let (mut s2, _) = listener.accept().unwrap();
        if let Some(req) = read_http_request(&mut s2) {
            captured_bg.lock().unwrap().push(req.body);
        }
        let r2 = sse_response(&[
            &json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call-pptx-read",
                            "type": "function",
                            "function": {
                                "name": "pptx_read",
                                "arguments": json!({"path": "deck.pptx"}).to_string()
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {"prompt_tokens": 220, "completion_tokens": 35}
            })
            .to_string(),
            "[DONE]",
        ]);
        s2.write_all(r2.as_bytes()).unwrap();
        drop(s2);

        // Round 3: final answer
        let (mut s3, _) = listener.accept().unwrap();
        if let Some(req) = read_http_request(&mut s3) {
            captured_bg.lock().unwrap().push(req.body);
        }
        let r3 = sse_response(&[
            &json!({
                "choices": [{
                    "delta": {"content": "PPTX created, verified via tofu-pyhost, and steered."},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 310, "completion_tokens": 25}
            })
            .to_string(),
            "[DONE]",
        ]);
        s3.write_all(r3.as_bytes()).unwrap();
    });

    // Spawn real `tofu-engine serve` wired with `--pyhost-bin`, `--pyhost-worker`, `--pyhost-python`!
    let engine_bin = PathBuf::from(env!("CARGO_BIN_EXE_tofu-engine"));
    let mut engine: Child = Command::new(&engine_bin)
        .args([
            "serve",
            "--storage-config",
            storage_cfg.to_str().unwrap(),
            "--data-root",
            data_root.to_str().unwrap(),
            "--control-file",
            control_file.to_str().unwrap(),
            "--provider-base-url",
            &format!("http://127.0.0.1:{}/v1", provider_addr.port()),
            "--pyhost-bin",
            pyhost_bin.to_str().unwrap(),
            "--pyhost-worker",
            pyhost_worker.to_str().unwrap(),
            "--pyhost-python",
            python_bin.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();

    let mut stdout_reader = BufReader::new(engine.stdout.take().unwrap());
    let mut ready_line = String::new();
    stdout_reader.read_line(&mut ready_line).unwrap();
    let ready_json: Value = serde_json::from_str(ready_line.trim()).unwrap();
    assert_eq!(ready_json["event"], "execution.ready");
    let endpoint = ControlEndpoint::from_file(&control_file).unwrap();

    // Seed Conversation + Turn + pending Attempt + worker job in real tofu-db.
    let conv_id = "conv-p4-live";
    let (turn_id, attempt_id) = create_turn_pair(
        &client,
        conv_id,
        "Create deck.pptx and verify its contents.",
        json!({
            "model": "gpt-4.1",
            "protocol": "openai",
            "apiKey": "sk-live-test",
        }),
        "live-pair-p4",
    );
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        &client,
        OWNER_ID,
        &attempt_id,
        now_unix_ms(),
        "live-dispatch",
    )
    .unwrap();

    // Wake engine immediately and wait for Round 1 to hit provider.
    let _ = CommandControlClient::call(&endpoint, "wake", "", OWNER_ID, json!({}), None);
    r1_rx
        .recv_timeout(Duration::from_secs(15))
        .expect("timed out waiting for round 1");

    // Enqueue a mid-turn live steer over authenticated `command_control_v1`!
    let steer_res = CommandControlClient::call(
        &endpoint,
        "steer",
        &task_id,
        OWNER_ID,
        json!({"commandId": "steer-live-1", "text": "Also mention Phase 4 steer!"}),
        None,
    )
    .unwrap();
    assert_eq!(steer_res["steered"], true);
    let _ = steer_tx.send(());

    // Poll `tofu-db` until the Turn settles `completed`.
    let deadline = Instant::now() + Duration::from_secs(20);
    let final_turn = loop {
        let rec = read_turn_record(&client, OWNER_ID, conv_id, &turn_id).unwrap();
        if rec["status"] == "completed" {
            break rec;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for turn completion, last state: {rec}"
        );
        thread::sleep(Duration::from_millis(50));
    };

    server_thread.join().unwrap();

    // Verify deck.pptx was actually created on disk by real python-pptx via tofu-pyhost!
    assert!(data_root.join("deck.pptx").is_file());
    assert_eq!(
        final_turn["projection"]["content"],
        "PPTX created, verified via tofu-pyhost, and steered."
    );
    // Verify usage accounting landed in BOTH live projection and terminal settlement!
    assert_eq!(final_turn["projection"]["usage"]["rounds"], 3);
    assert_eq!(final_turn["projection"]["usage"]["inputTokens"], 650);
    assert_eq!(final_turn["projection"]["usage"]["outputTokens"], 105);
    assert_eq!(final_turn["settlement"]["usage"]["totalTokens"], 755);

    // Verify Round 3 saw the `pptx_read` slide text AND our mid-turn steer text!
    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3);
    assert!(
        bodies[2].contains("Phase 4 Rust Runtime"),
        "Round 3 should contain pptx_read output: {}",
        bodies[2]
    );
    assert!(
        bodies[1].contains("Also mention Phase 4 steer!")
            || bodies[2].contains("Also mention Phase 4 steer!"),
        "Mid-turn steer should be injected into model prompt"
    );

    // Verify durable events include `tool_effect`, `round_usage`, and terminal `done`!
    let events = read_all_task_events(&client, &task_id).unwrap();
    assert!(
        events.iter().any(|e| e["event"]["type"] == "tool_effect"),
        "expected durable tool_effect event in {events:?}"
    );
    assert!(
        events.iter().any(|e| e["event"]["type"] == "round_usage"),
        "expected durable round_usage event in {events:?}"
    );
    assert!(
        events.iter().any(|e| e["event"]["type"] == "done"),
        "expected durable terminal done event in {events:?}"
    );

    // Verify `conversation_wake_v1` wake record was published in tofu-db (it is
    // published immediately after `settle_terminal` commits, so wait briefly).
    let wake_deadline = Instant::now() + Duration::from_secs(5);
    let wake_row = loop {
        let row = client
            .query(
                "record.get",
                json!({"namespace": "conversation_wake_v1", "key": conv_id}).as_object(),
                None,
                None,
            )
            .unwrap();
        if row["value"]["event_type"] == "done" || Instant::now() >= wake_deadline {
            break row;
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(wake_row["value"]["conversation_id"], conv_id);
    assert_eq!(wake_row["value"]["event_type"], "done");

    // Clean shutdown over `command_control_v1` `shutdown` RPC -> exit 0!
    let shutdown_res =
        CommandControlClient::call(&endpoint, "shutdown", "", OWNER_ID, json!({}), None).unwrap();
    assert_eq!(shutdown_res["draining"], true);
    let status = engine.wait().unwrap();
    assert!(status.success(), "tofu-engine exited with {status}");

    let _ = fs::remove_dir_all(&dir);
}
