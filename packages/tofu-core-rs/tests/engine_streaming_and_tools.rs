//! Comprehensive unit & integration tests for Wave 6B `tofu-core-rs` capabilities:
//! 1. Provider streaming parity across OpenAI Chat Completions, OpenAI Responses API,
//!    and Anthropic Messages API (incremental text + thinking/reasoning deltas,
//!    multi-chunk & zero-arg tool_use/function_call assembly, usage token accounting).
//! 2. Bounded transient HTTP 429 (`Retry-After`) / 5xx retry & ranked multi-endpoint
//!    failover via `ResilientStreamingProvider` + `StorageProviderResolver::resolve_all`,
//!    non-retryable fail-fast, zero retry after partial deltas, and instant cancellation.
//! 3. Native Rust `web_fetch` / `fetch_url` & `web_search` built-in tool adapters
//!    (SSRF fail-closed refusal on initial URL & redirects, HTTP & HTTPS/TLS with
//!    rustls + gzip + 302 redirects + HTML extraction + concurrent batch + cancellation +
//!    native `tofu_search_native` pipeline integration).
//! 4. Owner-scoped storage-backed `memory`, `schedule`, and `subagent`/`swarm` +
//!    artifact tool adapters tested against a real isolated `tofu-db` daemon.
//! 5. Full end-to-end multi-turn `tofu-engine serve` integration test streaming
//!    Anthropic thinking + tool calls (`create_memory`, `schedule_create`, `web_fetch`)
//!    behind durable `tool_effect` barriers without Python.

#![cfg(unix)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::URL_SAFE;
use base64::Engine as _;
use flate2::write::GzEncoder;
use flate2::Compression;
use serde_json::{json, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{ProviderPort, ProviderRequest, StreamItem, ToolPort};
use tofu_core_rs::engine::provider_routing::{
    seal_secret, RouteLookup, StorageProviderResolver, MODEL_ROUTING_CONTRACT_VERSION,
};
use tofu_core_rs::engine::provider_wire::{
    HttpStreamingTransport, ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use tofu_core_rs::engine::storage_v2::{
    dispatch_attempt_worker, read_all_task_events, read_turn_record,
};
use tofu_core_rs::engine::tools::storage_tools::{tool_spawn_agents, StorageToolContext};
use tofu_core_rs::engine::tools::{
    http_fetch, is_forbidden_ip, ProductionToolPort, SearchProviderKind, WebToolConfig,
    ARTIFACT_NAMESPACE, MEMORY_NAMESPACE, WEB_SEARCH_MAX_QUERY_CHARS,
};
use tofu_core_rs::engine::types::{EffectClass, Message, ProviderOutcome, Role, ToolCall, ToolRun};
use tofu_core_rs::wire::Protocol;
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;
const WATCHDOG: Duration = Duration::from_secs(60);

// RFC 5280 test Root CA (CA:TRUE) and signed leaf cert (SAN: DNS:localhost, IP:127.0.0.1).
const TEST_TLS_CA_CERT_B64: &str = "MIIBazCCARGgAwIBAgIBATAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFUb2Z1IFRlc3QgUm9vdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MTIzMTIzNTk1OVowHDEaMBgGA1UEAwwRVG9mdSBUZXN0IFJvb3QgQ0EwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAARd9X9SBjHwcefCxbF9BQi5s8i79EuAnWdwHV2bnAEJtE05H3LGIU+mfh6N2W2uK1IY9rC/8KsLf3Or0dyk7zExo0IwQDAPBgNVHRMBAf8EBTADAQH/MA4GA1UdDwEB/wQEAwIBBjAdBgNVHQ4EFgQU0zzzJJ3OmhejeqJ2c/U1zu09ibQwCgYIKoZIzj0EAwIDSAAwRQIhAOkA9w92N2S1NYelx5ic+EWFG86k2NZVvwI4pgsy2hHvAiAI2ijTo5Mcvul0p9jGf08J6h8VvBjMcWCniAjDP+vnZw==";
const TEST_TLS_LEAF_CERT_B64: &str = "MIIBtDCCAVqgAwIBAgIBAjAKBggqhkjOPQQDAjAcMRowGAYDVQQDDBFUb2Z1IFRlc3QgUm9vdCBDQTAgFw0yMDAxMDEwMDAwMDBaGA8yMDk5MTIzMTIzNTk1OVowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEkUdOeFFNFcBGl23eTNriydPqWTU9VlpQjYUqN/sT1hegS5MktgrN1aWDOZwDBz1tpdyheSYKxMkgSJRAQzA/h6OBkjCBjzAMBgNVHRMBAf8EAjAAMA4GA1UdDwEB/wQEAwIHgDATBgNVHSUEDDAKBggrBgEFBQcDATAaBgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwHQYDVR0OBBYEFFdA9j4pnwUTG+3ivo/5huDwMNTjMB8GA1UdIwQYMBaAFNM88ySdzpoXo3qidnP1Nc7tPYm0MAoGCCqGSM49BAMCA0gAMEUCIE2g+0LKYAI4DNZHwEoszXQY2SbPgOPsDRCf0zy7dNeoAiEAuHGerFkz8fRojzULWGiCaepYoBreP5K/ylB3Szx2iQc=";
const TEST_TLS_LEAF_KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgOjsAyDF7y/zZnfMUC/BzlCZPiAzRV81Yha3i0mvdQoShRANCAASRR054UU0VwEaXbd5M2uLJ0+pZNT1WWlCNhSo3+xPWF6BLkyS2Cs3VpYM5nAMHPW2l3KF5JgrEySBIlEBDMD+H";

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
        "tofu-w6b-{prefix}-{}-{seq}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn test_tls_configs() -> (Arc<rustls::ServerConfig>, Arc<rustls::ClientConfig>) {
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    let ca_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_CA_CERT_B64)
        .unwrap();
    let leaf_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_LEAF_CERT_B64)
        .unwrap();
    let key_der = base64::engine::general_purpose::STANDARD
        .decode(TEST_TLS_LEAF_KEY_B64)
        .unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(leaf_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der)).unwrap();
    let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (Arc::new(server_cfg), Arc::new(client_cfg))
}

struct IsolatedTofuDb {
    lease: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(db_dir: &Path) -> Self {
        Self::start_with_config(db_dir, false)
    }

    fn start_normal_durability(db_dir: &Path) -> Self {
        Self::start_with_config(db_dir, true)
    }

    fn start_with_config(db_dir: &Path, normal_durability: bool) -> Self {
        if !db_dir.exists() {
            drop(Engine::initialize(db_dir).unwrap());
        }
        let mut config =
            DaemonConfig::new(db_dir, OWNER_ID, Some(TENANT_ID), &mut AUTH_SECRET.to_vec())
                .unwrap();
        if normal_durability {
            config = config
                .with_wal_durability(
                    tofu_db::wal::WalDurability::Normal,
                    Duration::from_millis(500),
                )
                .unwrap();
        }
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn write_storage_config(&self, path: &Path) {
        let cfg = json!({
            "backend": "tofudb",
            "host": "127.0.0.1",
            "port": self.port,
            "owner_user_id": OWNER_ID,
            "tenant_id": TENANT_ID,
            "token": std::str::from_utf8(AUTH_SECRET).unwrap(),
            "authority_id": format!("tofudb:127.0.0.1:{}", self.port),
        });
        fs::write(path, serde_json::to_vec_pretty(&cfg).unwrap()).unwrap();
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let client = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                OWNER_ID,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        client
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct RawHttpRequest {
    request_line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_http_request<S: Read>(stream: &mut S) -> RawHttpRequest {
    let mut raw = Vec::new();
    let mut byte = [0u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).unwrap();
        if n == 0 {
            break;
        }
        raw.push(byte[0]);
    }
    let header_text = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("").to_owned();
    let mut headers = HashMap::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_owned();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            }
            headers.insert(key, val);
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body).unwrap();
    }
    RawHttpRequest {
        request_line,
        headers,
        body,
    }
}

fn write_chunked_sse(stream: &mut impl Write, chunks: &[&str]) {
    let head = "HTTP/1.1 200 OK\r\n\
                Content-Type: text/event-stream\r\n\
                Transfer-Encoding: chunked\r\n\
                Connection: close\r\n\r\n";
    stream.write_all(head.as_bytes()).unwrap();
    stream.flush().unwrap();
    for chunk in chunks {
        write!(stream, "{:x}\r\n{}\r\n", chunk.len(), chunk).unwrap();
        stream.flush().unwrap();
    }
    stream.write_all(b"0\r\n\r\n").unwrap();
    stream.flush().unwrap();
}

type SleepFn = Arc<dyn Fn(Duration, &CancelToken) -> bool + Send + Sync>;

fn make_resilient_provider(
    model: &str,
    targets: Vec<WireEndpointTarget>,
    retry: RetryBackoffConfig,
    sleep_log: Option<Arc<Mutex<Vec<Duration>>>>,
) -> ResilientStreamingProvider<Arc<HttpStreamingTransport>> {
    let mut routes = HashMap::new();
    routes.insert(model.to_owned(), targets);
    let sleep_fn: Option<SleepFn> = sleep_log.map(|log| {
        Arc::new(move |d: Duration, cancel: &CancelToken| -> bool {
            log.lock().unwrap().push(d);
            !cancel.is_cancelled()
        }) as SleepFn
    });
    ResilientStreamingProvider {
        routes,
        transport: Arc::new(HttpStreamingTransport::new().unwrap()),
        retry,
        temperature: None,
        tools: None,
        reasoning: None,
        lineage: "test-conv".into(),
        working_dir: "/tmp".into(),
        trace_id: "trace-w6b".into(),
        sleep_fn,
        circuit_breaker: None,
        wire_extras: None,
        oauth_manager: None,
        owner_user_id: 0,
        lazy_fallback_routes: None,
    }
}

fn simple_request(model: &str) -> ProviderRequest {
    ProviderRequest::new(
        model.to_owned(),
        vec![Message::text(Role::User, "hello")],
        1,
        true,
    )
}

// ── 1. Provider streaming parity across all 3 protocols ──────────────────────

#[test]
fn openai_chat_streams_thinking_text_tool_calls_and_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let req = read_http_request(&mut sock);
        assert!(req.request_line.starts_with("POST /v1/chat/completions "));
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer sk-chat-test")
        );
        let c1 = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"reasoning_content":"step 1; "}}]})
        );
        let c2 = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"reasoning_content":"step 2","content":"Checking "}}]})
        );
        let c3 = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"content":"now.","tool_calls":[{"index":0,"id":"call_oai_1","type":"function","function":{"name":"web_search","arguments":"{\"query\":"}}]}}]})
        );
        let c4 = format!(
            "data: {}\n\n",
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"rust tls\"}"}}]}}]})
        );
        let c5 = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({
                "choices":[{"delta":{},"finish_reason":"tool_calls"}],
                "usage":{
                    "prompt_tokens": 120,
                    "completion_tokens": 45,
                    "prompt_tokens_details": {"cached_tokens": 30}
                }
            })
        );
        write_chunked_sse(&mut sock, &[&c1, &c2, &c3, &c4, &c5]);
    });

    let provider = make_resilient_provider(
        "gpt-4.1",
        vec![WireEndpointTarget {
            wire_model_id: "gpt-4.1".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-chat-test".into(),
            protocol: Protocol::OpenAi,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
        RetryBackoffConfig::default(),
        None,
    );

    let mut items = Vec::new();
    let outcome = provider.stream(
        &simple_request("gpt-4.1"),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    server.join().unwrap();

    assert_eq!(
        items,
        vec![
            StreamItem::Thinking("step 1; ".into()),
            StreamItem::Thinking("step 2".into()),
            StreamItem::Text("Checking ".into()),
            StreamItem::Text("now.".into()),
            StreamItem::ToolCall(ToolCall {
                id: "call_oai_1".into(),
                name: "web_search".into(),
                arguments: r#"{"query":"rust tls"}"#.into(),
            }),
        ]
    );
    match outcome {
        ProviderOutcome::Completed {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "tool_calls");
            assert_eq!(usage["prompt_tokens"], 120);
            assert_eq!(usage["completion_tokens"], 45);
            assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 30);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn openai_responses_streams_reasoning_text_zero_arg_tool_and_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let req = read_http_request(&mut sock);
        assert!(req.request_line.starts_with("POST /v1/responses "));
        let chunks = [
            format!(
                "event: response.reasoning_summary_text.delta\ndata: {}\n\n",
                json!({"type":"response.reasoning_summary_text.delta","delta":"thinking deeply"})
            ),
            format!(
                "event: response.output_text.delta\ndata: {}\n\n",
                json!({"type":"response.output_text.delta","delta":"Running tools."})
            ),
            format!(
                "event: response.output_item.added\ndata: {}\n\n",
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_resp_1","name":"create_memory","arguments":""}})
            ),
            format!(
                "event: response.function_call_arguments.delta\ndata: {}\n\n",
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"content\":"})
            ),
            format!(
                "event: response.function_call_arguments.delta\ndata: {}\n\n",
                json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"\"fact\"}"})
            ),
            format!(
                "event: response.function_call_arguments.done\ndata: {}\n\n",
                json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"{\"content\":\"fact\"}"})
            ),
            format!(
                "event: response.output_item.added\ndata: {}\n\n",
                json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_resp_zero","name":"schedule_list","arguments":""}})
            ),
            format!(
                "event: response.function_call_arguments.done\ndata: {}\n\n",
                json!({"type":"response.function_call_arguments.done","output_index":1,"arguments":""})
            ),
            format!(
                "event: response.completed\ndata: {}\n\n",
                json!({"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":80,"output_tokens":25,"input_tokens_details":{"cached_tokens":10}}}})
            ),
        ];
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        write_chunked_sse(&mut sock, &refs);
    });

    let provider = make_resilient_provider(
        "o3-mini",
        vec![WireEndpointTarget {
            wire_model_id: "o3-mini".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-resp-test".into(),
            protocol: Protocol::Responses,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
        RetryBackoffConfig::default(),
        None,
    );

    let mut items = Vec::new();
    let outcome = provider.stream(
        &simple_request("o3-mini"),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    server.join().unwrap();

    assert_eq!(
        items,
        vec![
            StreamItem::Thinking("thinking deeply".into()),
            StreamItem::Text("Running tools.".into()),
            StreamItem::ToolCall(ToolCall {
                id: "call_resp_1".into(),
                name: "create_memory".into(),
                arguments: r#"{"content":"fact"}"#.into(),
            }),
            StreamItem::ToolCall(ToolCall {
                id: "call_resp_zero".into(),
                name: "schedule_list".into(),
                arguments: "{}".into(),
            }),
        ]
    );
    match outcome {
        ProviderOutcome::Completed {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "tool_calls");
            assert_eq!(usage["prompt_tokens"], 80);
            assert_eq!(usage["completion_tokens"], 25);
            assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 10);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

#[test]
fn anthropic_messages_streams_thinking_signature_text_tool_use_and_usage() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let req = read_http_request(&mut sock);
        assert!(req.request_line.starts_with("POST /v1/messages "));
        assert_eq!(
            req.headers.get("x-api-key").map(String::as_str),
            Some("sk-ant-test")
        );
        let chunks = [
            format!(
                "event: message_start\ndata: {}\n\n",
                json!({"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":100,"cache_read_input_tokens":40,"cache_creation_input_tokens":10}}})
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan A; "}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan B"}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_abc123"}})
            ),
            format!(
                "event: content_block_stop\ndata: {}\n\n",
                json!({"type":"content_block_stop","index":0})
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Working..."}})
            ),
            format!(
                "event: content_block_stop\ndata: {}\n\n",
                json!({"type":"content_block_stop","index":1})
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"web_fetch","input":{}}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"url\":"}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"https://example.com\"}"}})
            ),
            format!(
                "event: content_block_stop\ndata: {}\n\n",
                json!({"type":"content_block_stop","index":2})
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_zero","name":"list_artifacts","input":{}}})
            ),
            format!(
                "event: content_block_stop\ndata: {}\n\n",
                json!({"type":"content_block_stop","index":3})
            ),
            format!(
                "event: message_delta\ndata: {}\n\n",
                json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":55}})
            ),
            format!(
                "event: message_stop\ndata: {}\n\n",
                json!({"type":"message_stop"})
            ),
        ];
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        write_chunked_sse(&mut sock, &refs);
    });

    let provider = make_resilient_provider(
        "claude-sonnet-4",
        vec![WireEndpointTarget {
            wire_model_id: "claude-sonnet-4".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-ant-test".into(),
            protocol: Protocol::Anthropic,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
        RetryBackoffConfig::default(),
        None,
    );

    let mut items = Vec::new();
    let outcome = provider.stream(
        &simple_request("claude-sonnet-4"),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    server.join().unwrap();

    assert_eq!(
        items,
        vec![
            StreamItem::Thinking("plan A; ".into()),
            StreamItem::Thinking("plan B".into()),
            StreamItem::Text("Working...".into()),
            StreamItem::ToolCall(ToolCall {
                id: "toolu_1".into(),
                name: "web_fetch".into(),
                arguments: r#"{"url":"https://example.com"}"#.into(),
            }),
            StreamItem::ToolCall(ToolCall {
                id: "toolu_zero".into(),
                name: "list_artifacts".into(),
                arguments: "{}".into(),
            }),
        ]
    );
    match outcome {
        ProviderOutcome::Completed {
            finish_reason,
            usage,
            ..
        } => {
            assert_eq!(finish_reason, "tool_calls");
            assert_eq!(usage["prompt_tokens"], 150); // 100 + 40 + 10
            assert_eq!(usage["completion_tokens"], 55);
            assert_eq!(usage["cache_read_input_tokens"], 40);
            assert_eq!(usage["cache_creation_input_tokens"], 10);
        }
        other => panic!("expected Completed, got {other:?}"),
    }
}

// ── 2. Bounded transient retry, Retry-After, failover, no-retry invariants ───

#[test]
fn resilient_provider_retries_429_with_retry_after_and_503_then_succeeds() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = Arc::clone(&hits);

    let server = thread::spawn(move || {
        for attempt in 0..3 {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut sock);
            hits_srv.fetch_add(1, Ordering::SeqCst);
            match attempt {
                0 => {
                    sock.write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwait",
                    )
                    .unwrap();
                }
                1 => {
                    sock.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
                    )
                    .unwrap();
                }
                _ => {
                    let ok = format!(
                        "data: {}\n\ndata: [DONE]\n\n",
                        json!({"choices":[{"delta":{"content":"recovered!"},"finish_reason":"stop"}]})
                    );
                    write_chunked_sse(&mut sock, &[&ok]);
                }
            }
        }
    });

    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let provider = make_resilient_provider(
        "gpt-4.1",
        vec![WireEndpointTarget {
            wire_model_id: "gpt-4.1".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk-retry".into(),
            protocol: Protocol::OpenAi,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        }],
        RetryBackoffConfig {
            max_retries_per_endpoint: 2,
            max_total_attempts: 4,
            initial_backoff: Duration::from_millis(250),
            max_backoff: Duration::from_secs(10),
        },
        Some(Arc::clone(&sleeps)),
    );

    let mut items = Vec::new();
    let outcome = provider.stream(
        &simple_request("gpt-4.1"),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    server.join().unwrap();

    assert_eq!(hits.load(Ordering::SeqCst), 3);
    assert_eq!(items, vec![StreamItem::Text("recovered!".into())]);
    assert!(matches!(outcome, ProviderOutcome::Completed { .. }));
    let recorded = sleeps.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![Duration::from_secs(3), Duration::from_millis(500)]
    );
}

#[test]
fn resilient_provider_fails_over_across_ranked_endpoints_from_storage_resolver() {
    let dir = unique_test_dir("failover");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let config_dir = dir.join("config");
    fs::create_dir_all(&config_dir).unwrap();

    // Primary returns 503; secondary succeeds on Anthropic SSE.
    let primary_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let primary_addr = primary_listener.local_addr().unwrap();
    let secondary_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let secondary_addr = secondary_listener.local_addr().unwrap();

    let primary_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = Arc::clone(&primary_hits);
    let primary_srv = thread::spawn(move || {
        let (mut sock, _) = primary_listener.accept().unwrap();
        let _ = read_http_request(&mut sock);
        p_hits.fetch_add(1, Ordering::SeqCst);
        sock.write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndown",
        )
        .unwrap();
    });

    let secondary_seen_key = Arc::new(Mutex::new(None::<String>));
    let sec_key = Arc::clone(&secondary_seen_key);
    let secondary_srv = thread::spawn(move || {
        let (mut sock, _) = secondary_listener.accept().unwrap();
        let req = read_http_request(&mut sock);
        *sec_key.lock().unwrap() = req.headers.get("x-api-key").cloned();
        let chunks = [
            format!(
                "event: message_start\ndata: {}\n\n",
                json!({"type":"message_start","message":{"id":"msg_fo","usage":{"input_tokens":12}}})
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"secondary-ok"}})
            ),
            format!(
                "event: message_delta\ndata: {}\n\n",
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}})
            ),
            format!(
                "event: message_stop\ndata: {}\n\n",
                json!({"type":"message_stop"})
            ),
        ];
        let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
        write_chunked_sse(&mut sock, &refs);
    });

    // Seed Fernet key + 2 secrets + 2 ranked deployments in real `tofu-db`.
    let fernet_key = URL_SAFE.encode([0x42u8; 32]).into_bytes();
    fs::write(config_dir.join(".secret_encryption.key"), &fernet_key).unwrap();
    for (idx, (sec_ref, key_val)) in [
        ("sec-primary", "sk-primary-key"),
        ("sec-secondary", "sk-secondary-key"),
    ]
    .into_iter()
    .enumerate()
    {
        let env_plain =
            json!({"format": "tofu.credential-secret/v1", "api_key": key_val}).to_string();
        let sealed = seal_secret(
            &env_plain,
            OWNER_ID,
            sec_ref,
            &fernet_key,
            [0x10u8 + idx as u8; 16],
            1_700_000_000,
        )
        .unwrap();
        client
            .command(
                "model_routing.secret.put",
                json!({
                    "owner_user_id": OWNER_ID,
                    "tenant_id": "",
                    "secret_reference": sec_ref,
                    "ciphertext": sealed,
                    "key_hint": "…key",
                    "updated_at": 10.0,
                })
                .as_object(),
                Some(&format!("seed-sec-{idx}")),
                None,
            )
            .unwrap();
    }

    let routing_doc = json!({
        "contract_version": MODEL_ROUTING_CONTRACT_VERSION,
        "revision": 1,
        "creators": [{"creator_id": "anthropic", "name": "Anthropic"}],
        "models": [{
            "creator_id": "anthropic",
            "model_id": "claude-sonnet-4",
            "display_name": "Claude Sonnet 4",
            "capabilities": ["text"],
            "context_window": 200000,
            "quality_rank": 95.0,
        }],
        "providers": [{"provider_id": "p_mock", "name": "Mock", "scope": "public"}],
        "provider_accesses": [{
            "provider_access_id": "acc-1",
            "provider_id": "p_mock",
            "enabled": true,
            "quota_policy": {},
        }],
        "connections": [
            {
                "connection_id": "conn-primary",
                "provider_access_id": "acc-1",
                "base_url": format!("http://{primary_addr}/v1"),
                "protocol": "anthropic",
                "priority": 1,
                "enabled": true,
            },
            {
                "connection_id": "conn-secondary",
                "provider_access_id": "acc-1",
                "base_url": format!("http://{secondary_addr}/v1"),
                "protocol": "anthropic",
                "priority": 2,
                "enabled": true,
            }
        ],
        "credentials": [
            {
                "credential_id": "cred-primary",
                "provider_access_id": "acc-1",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "sec-primary",
                "authorization": {
                    "connection_ids": ["conn-primary"],
                    "models": [{"creator_id": "anthropic", "model_id": "claude-sonnet-4"}],
                },
                "quota_policy": {},
            },
            {
                "credential_id": "cred-secondary",
                "provider_access_id": "acc-1",
                "kind": "api_key",
                "enabled": true,
                "secret_reference": "sec-secondary",
                "authorization": {
                    "connection_ids": ["conn-secondary"],
                    "models": [{"creator_id": "anthropic", "model_id": "claude-sonnet-4"}],
                },
                "quota_policy": {},
            }
        ],
        "offerings": [{
            "offering_id": "off-1",
            "provider_access_id": "acc-1",
            "identity_state": "confirmed",
            "model": {"creator_id": "anthropic", "model_id": "claude-sonnet-4"},
            "capabilities": ["text"],
            "context_window": 200000,
            "enabled": true,
            "stale": false,
            "priority": 1,
        }],
        "deployments": [
            {
                "deployment_id": "dep-primary",
                "offering_id": "off-1",
                "connection_id": "conn-primary",
                "wire_model_id": "claude-sonnet-4",
                "priority": 1,
                "max_output_tokens": 4096,
                "identity_confidence": "high",
                "probe_status": "passed",
            },
            {
                "deployment_id": "dep-secondary",
                "offering_id": "off-1",
                "connection_id": "conn-secondary",
                "wire_model_id": "claude-sonnet-4",
                "priority": 2,
                "max_output_tokens": 4096,
                "identity_confidence": "high",
                "probe_status": "passed",
            }
        ],
        "revocation_history": [],
    });
    client
        .command(
            "model_routing.commit",
            json!({
                "owner_user_id": OWNER_ID,
                "tenant_id": "",
                "expected_revision": 0,
                "document": routing_doc,
                "updated_at": 11.0,
            })
            .as_object(),
            Some("seed-routing-failover"),
            None,
        )
        .unwrap();

    let resolver = StorageProviderResolver::for_storage_client(Arc::clone(&client), config_dir);
    let resolved = resolver
        .resolve_all(&RouteLookup::for_model(OWNER_ID, "claude-sonnet-4"))
        .unwrap();
    assert_eq!(resolved.len(), 2, "must resolve both ranked endpoints");
    assert_eq!(resolved[0].deployment_id, "dep-primary");
    assert_eq!(resolved[1].deployment_id, "dep-secondary");

    let targets: Vec<WireEndpointTarget> = resolved
        .into_iter()
        .map(|r| WireEndpointTarget {
            wire_model_id: r.wire_model_id,
            base_url: r.base_url,
            api_key: r.api_key,
            protocol: r.dialect.to_protocol(),
            extra_headers: r.extra_headers,
            inference_profile: r.inference_profile,
            max_tokens: r.max_output_tokens.unwrap_or(1024),
            provider_id: r.provider_id,
            credential_id: r.credential_id,
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        })
        .collect();

    let provider = make_resilient_provider(
        "claude-sonnet-4",
        targets,
        RetryBackoffConfig {
            max_retries_per_endpoint: 0, // immediate failover to next ranked endpoint
            max_total_attempts: 4,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_secs(1),
        },
        None,
    );

    let mut items = Vec::new();
    let outcome = provider.stream(
        &simple_request("claude-sonnet-4"),
        &mut |item| items.push(item),
        &CancelToken::new(),
    );
    primary_srv.join().unwrap();
    secondary_srv.join().unwrap();

    assert_eq!(primary_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        secondary_seen_key.lock().unwrap().as_deref(),
        Some("sk-secondary-key")
    );
    assert_eq!(items, vec![StreamItem::Text("secondary-ok".into())]);
    assert!(matches!(outcome, ProviderOutcome::Completed { .. }));
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn resilient_provider_does_not_retry_400_or_mid_stream_drop_and_cancels_during_backoff() {
    // Sub-case A: HTTP 400 fails fast without retries.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut sock);
            h.fetch_add(1, Ordering::SeqCst);
            sock.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad",
            )
            .unwrap();
        });
        let provider = make_resilient_provider(
            "gpt-4.1",
            vec![WireEndpointTarget {
                wire_model_id: "gpt-4.1".into(),
                base_url: format!("http://{addr}/v1"),
                api_key: "sk".into(),
                protocol: Protocol::OpenAi,
                extra_headers: vec![],
                inference_profile: None,
                max_tokens: 1024,
                provider_id: String::new(),
                credential_id: String::new(),
                key_tail: String::new(),
                ..WireEndpointTarget::default()
            }],
            RetryBackoffConfig {
                max_retries_per_endpoint: 3,
                max_total_attempts: 6,
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(20),
            },
            None,
        );
        let outcome = provider.stream(&simple_request("gpt-4.1"), &mut |_| {}, &CancelToken::new());
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(matches!(
            outcome,
            ProviderOutcome::HttpError { status: 400, .. }
        ));
    }

    // Sub-case B: mid-stream drop AFTER first emitted delta MUST NOT retry or failover.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = Arc::clone(&hits);
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut sock);
            h.fetch_add(1, Ordering::SeqCst);
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            sock.write_all(head.as_bytes()).unwrap();
            let first = format!(
                "data: {}\n\n",
                json!({"choices":[{"delta":{"content":"partial-"}}]})
            );
            write!(sock, "{:x}\r\n{}\r\n", first.len(), first).unwrap();
            sock.flush().unwrap();
            // Drop socket abruptly without terminating chunked encoding.
            drop(sock);
        });
        let target = WireEndpointTarget {
            wire_model_id: "gpt-4.1".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: "sk".into(),
            protocol: Protocol::OpenAi,
            extra_headers: vec![],
            inference_profile: None,
            max_tokens: 1024,
            provider_id: String::new(),
            credential_id: String::new(),
            key_tail: String::new(),
            ..WireEndpointTarget::default()
        };
        let provider = make_resilient_provider(
            "gpt-4.1",
            vec![target.clone(), target],
            RetryBackoffConfig {
                max_retries_per_endpoint: 2,
                max_total_attempts: 6,
                initial_backoff: Duration::from_millis(5),
                max_backoff: Duration::from_millis(20),
            },
            None,
        );
        let mut items = Vec::new();
        let outcome = provider.stream(
            &simple_request("gpt-4.1"),
            &mut |i| items.push(i),
            &CancelToken::new(),
        );
        srv.join().unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(items, vec![StreamItem::Text("partial-".into())]);
        assert!(matches!(outcome, ProviderOutcome::Dropped { .. }));
    }

    // Sub-case C: cancellation during retry backoff wakes immediately.
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut sock);
            sock.write_all(
                b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy",
            )
            .unwrap();
        });
        let (backoff_entered_tx, backoff_entered_rx) = std::sync::mpsc::channel();
        let mut provider = make_resilient_provider(
            "gpt-4.1",
            vec![WireEndpointTarget {
                wire_model_id: "gpt-4.1".into(),
                base_url: format!("http://{addr}/v1"),
                api_key: "sk".into(),
                protocol: Protocol::OpenAi,
                extra_headers: vec![],
                inference_profile: None,
                max_tokens: 1024,
                provider_id: String::new(),
                credential_id: String::new(),
                key_tail: String::new(),
                ..WireEndpointTarget::default()
            }],
            RetryBackoffConfig {
                max_retries_per_endpoint: 2,
                max_total_attempts: 4,
                initial_backoff: Duration::from_secs(15),
                max_backoff: Duration::from_secs(30),
            },
            None,
        );
        provider.sleep_fn = Some(
            Arc::new(move |dur: Duration, cancel: &CancelToken| -> bool {
                let _ = backoff_entered_tx.send(dur);
                tofu_core_rs::engine::provider_wire::interruptible_sleep(dur, cancel)
            }) as SleepFn,
        );
        let cancel = CancelToken::new();
        let cancel_bg = cancel.clone();
        let trigger = thread::spawn(move || {
            let observed_backoff = backoff_entered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("provider must enter retry backoff after 503");
            assert_eq!(observed_backoff, Duration::from_secs(15));
            cancel_bg.cancel("user_abort");
        });
        let started = Instant::now();
        let outcome = provider.stream(&simple_request("gpt-4.1"), &mut |_| {}, &cancel);
        trigger.join().unwrap();
        srv.join().unwrap();
        assert!(matches!(
            outcome,
            ProviderOutcome::Cancelled { ref partial_text } if partial_text.is_empty()
        ));
        assert_eq!(cancel.reason().as_deref(), Some("user_abort"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "backoff sleep must wake immediately on cancel"
        );
    }
}

// ── 3. Native Rust `web_fetch` / `fetch_url` & `web_search` built-in tools ───

#[test]
fn web_fetch_refuses_ssrf_targets_and_disallowed_schemes_fail_closed() {
    // Direct IP classification invariants.
    for blocked in [
        "127.0.0.1",
        "10.0.0.1",
        "172.16.0.5",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "0.0.0.0",
        "::1",
        "fc00::1",
        "fe80::1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
    ] {
        let ip: IpAddr = blocked.parse().unwrap();
        assert!(is_forbidden_ip(ip), "{blocked} must be forbidden");
    }
    for allowed in [
        "93.184.216.34",
        "1.1.1.1",
        "2606:2800:220:1:248:1893:25c8:1946",
    ] {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(!is_forbidden_ip(ip), "{allowed} should be allowed");
    }

    // Production default WebToolConfig (`allow_private_ips: false`) refuses private/metadata URLs.
    let ws = unique_test_dir("web-ssrf");
    let port = ProductionToolPort::new(ws.clone(), OWNER_ID, "t-ssrf", None, None);
    let cancel = CancelToken::new();

    for url in [
        "http://127.0.0.1:8080/secret",
        "http://[::1]:8080/secret",
        "http://169.254.169.254/latest/meta-data/iam",
        "http://10.0.0.1/internal",
        "http://192.168.1.1/admin",
        "file:///etc/passwd",
        "ftp://example.com/file",
    ] {
        let res = port.run(
            &ToolCall {
                id: "ssrf-1".into(),
                name: "web_fetch".into(),
                arguments: json!({"url": url}).to_string(),
            },
            &cancel,
        );
        match res {
            ToolRun::RefusedBeforeEntry { .. } => {}
            ToolRun::Finished { output, is_error } => {
                assert!(is_error, "expected SSRF/scheme refusal for {url}: {output}");
            }
            other => panic!("unexpected result for {url}: {other:?}"),
        }
    }

    // Redirect to a disallowed scheme (`file:///etc/passwd`) must also fail closed!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        let _ = read_http_request(&mut sock);
        sock.write_all(
            b"HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .unwrap();
    });
    let cfg = WebToolConfig {
        allow_private_ips: true,
        ..WebToolConfig::default()
    };
    let err = http_fetch(
        &cfg,
        "GET",
        &format!("http://{addr}/hop"),
        &[],
        None,
        false,
        &cancel,
    )
    .unwrap_err();
    srv.join().unwrap();
    assert!(
        err.to_string().contains("unsupported URL scheme") || err.to_string().contains("invalid"),
        "unexpected redirect error: {err}"
    );
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_fetch_supports_http_https_tls_gzip_redirects_batch_and_cancellation() {
    let ws = unique_test_dir("web-fetch");

    // 1. Plain HTTP server serving redirect + gzip HTML + slow stall endpoint.
    let http_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let (slow_entered_tx, slow_entered_rx) = std::sync::mpsc::channel();
    let http_srv = thread::spawn(move || {
        // /redirect -> /article, /focused, batch /article, /slow
        for _ in 0..5 {
            let (mut sock, _) = http_listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            if req.request_line.starts_with("GET /redirect ") {
                let resp = format!(
                    "HTTP/1.1 302 Found\r\nLocation: http://{http_addr}/article\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                sock.write_all(resp.as_bytes()).unwrap();
            } else if req.request_line.starts_with("GET /article ") {
                let html = "<html><head><title>Rust Native Fetch</title><style>body{color:red}</style></head>\
                            <body><script>evil()</script><article><h1>Hello</h1><p>Zero-GIL &amp; fast!</p></article></body></html>";
                let mut enc = GzEncoder::new(Vec::new(), Compression::default());
                enc.write_all(html.as_bytes()).unwrap();
                let gz = enc.finish().unwrap();
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    gz.len()
                );
                sock.write_all(head.as_bytes()).unwrap();
                sock.write_all(&gz).unwrap();
            } else if req.request_line.starts_with("GET /focused ") {
                let body = format!("<html><body><main><p>{}</p><h2>Reactor commissioning date</h2><p>Commissioning starts on 7 October.</p></main></body></html>",
                    "The introduction describes how this manual is arranged. ".repeat(90));
                write!(sock, "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            } else if req.request_line.starts_with("GET /slow ") {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10000\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.flush();
                let _ = slow_entered_tx.send(());
                // Hold connection open until client shuts down on cancel.
                let mut sink = [0u8; 64];
                let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = sock.read(&mut sink);
            }
        }
    });

    // 2. HTTPS/TLS server with RFC 5280 test CA + leaf cert.
    let (server_tls, client_tls) = test_tls_configs();
    let https_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let https_addr = https_listener.local_addr().unwrap();
    let https_srv = thread::spawn(move || {
        let (tcp, _) = https_listener.accept().unwrap();
        let conn = rustls::ServerConnection::new(server_tls).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, tcp);
        let req = read_http_request(&mut tls);
        assert!(req.request_line.starts_with("GET /tls-doc "));
        let body = "<html><title>TLS Verified</title><body><p>Encrypted OK</p></body></html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        tls.write_all(resp.as_bytes()).unwrap();
        tls.flush().unwrap();
    });

    let web_cfg = WebToolConfig {
        allow_private_ips: true,
        tls_config: Some(client_tls),
        ..WebToolConfig::default()
    };
    let port =
        ProductionToolPort::new(ws.clone(), OWNER_ID, "t-fetch", None, None).with_web(web_cfg);

    // Single fetch through 302 redirect + gzip + HTML extraction.
    let single = port.run(
        &ToolCall {
            id: "f1".into(),
            name: "web_fetch".into(),
            arguments: json!({"url": format!("http://{http_addr}/redirect")}).to_string(),
        },
        &CancelToken::new(),
    );
    match single {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "single web_fetch failed: {output}");
            assert!(output.contains("Rust Native Fetch"), "{output}");
            assert!(output.contains("Zero-GIL & fast!"), "{output}");
            assert!(
                !output.contains("evil()"),
                "script must be stripped: {output}"
            );
            assert!(
                !output.contains("color:red"),
                "style must be stripped: {output}"
            );
        }
        other => panic!("unexpected {other:?}"),
    }

    let focused = port.run(
        &ToolCall {
            id: "focused".into(),
            name: "web_fetch".into(),
            arguments: json!({"url": format!("http://{http_addr}/focused"),
                "query":"reactor commissioning date", "max_chars":512})
            .to_string(),
        },
        &CancelToken::new(),
    );
    let ToolRun::Finished {
        output,
        is_error: false,
    } = focused
    else {
        panic!("{focused:?}")
    };
    assert!(
        output.contains("Commissioning starts on 7 October."),
        "{output}"
    );

    // Concurrent batch `fetch_url` across HTTP + HTTPS/TLS simultaneously!
    let batch = port.run(
        &ToolCall {
            id: "f2".into(),
            name: "fetch_url".into(),
            arguments: json!({
                "urls": [
                    format!("http://{http_addr}/article"),
                    format!("https://localhost:{}/tls-doc", https_addr.port())
                ]
            })
            .to_string(),
        },
        &CancelToken::new(),
    );
    match batch {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "batch fetch_url failed: {output}");
            assert!(output.contains("Zero-GIL & fast!"), "{output}");
            assert!(output.contains("TLS Verified"), "{output}");
            assert!(output.contains("Encrypted OK"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // Cancellation during stalled `/slow` fetch aborts immediately!
    let cancel = CancelToken::new();
    let cancel_bg = cancel.clone();
    let trigger = thread::spawn(move || {
        slow_entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("/slow server must send headers before cancel");
        cancel_bg.cancel("user_abort");
    });
    let started = Instant::now();
    let cancelled = port.run(
        &ToolCall {
            id: "f3".into(),
            name: "web_fetch".into(),
            arguments: json!({"url": format!("http://{http_addr}/slow")}).to_string(),
        },
        &cancel,
    );
    trigger.join().unwrap();
    assert_eq!(cancelled, ToolRun::Cancelled { entered: true });
    assert!(started.elapsed() < Duration::from_secs(2));

    http_srv.join().unwrap();
    https_srv.join().unwrap();
    let _ = fs::remove_dir_all(&ws);
}

#[test]
fn web_search_supports_native_pipeline_batch_and_limits() {
    let ws = unique_test_dir("web-search");

    // Mock SearXNG HTTP JSON endpoint accepting 3 queries (1 single + 2 batch).
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        for _ in 0..3 {
            let (mut sock, _) = listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            let body = if req.request_line.contains("rust") {
                json!({
                    "results": [{
                        "title": "Rust Lang",
                        "url": "https://www.rust-lang.org/",
                        "content": "Systems programming with fearless concurrency.",
                        "engine": "searxng"
                    }]
                })
                .to_string()
            } else {
                json!({
                    "results": [{
                        "title": "ToFu Migration",
                        "url": "https://tofu.example/rust",
                        "content": "Zero-GIL native Rust engine.",
                        "engine": "searxng"
                    }]
                })
                .to_string()
            };
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).unwrap();
        }
    });

    let web_cfg = WebToolConfig {
        search_endpoint: Some(format!("http://{addr}/search")),
        search_provider: SearchProviderKind::Searxng,
        allow_private_ips: true,
        ..WebToolConfig::default()
    };

    // 1. Single `web_search` routed through native `tofu_search_native` pipeline.
    let port_single = ProductionToolPort::new(ws.clone(), OWNER_ID, "t-search-1", None, None)
        .with_web(web_cfg.clone());
    let single_res = port_single.run(
        &ToolCall {
            id: "ws1".into(),
            name: "web_search".into(),
            arguments: json!({"query": "rust", "depth": "scan"}).to_string(),
        },
        &CancelToken::new(),
    );
    match single_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "single web_search failed: {output}");
            assert!(output.contains("Rust Lang"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // 2. Concurrent batch `web_search(queries=[...])` via native pipeline.
    let port_batch =
        ProductionToolPort::new(ws.clone(), OWNER_ID, "t-search-2", None, None).with_web(web_cfg);
    let batch_res = port_batch.run(
        &ToolCall {
            id: "ws2".into(),
            name: "web_search".into(),
            arguments: json!({"queries": ["rust", "tofu"], "depth": "scan"}).to_string(),
        },
        &CancelToken::new(),
    );
    match batch_res {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "batch web_search failed: {output}");
            assert!(output.contains("Rust Lang"), "{output}");
            assert!(output.contains("ToFu Migration"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    // 3. Over-length query (> 400 chars) refused cleanly.
    let too_long = "q".repeat(WEB_SEARCH_MAX_QUERY_CHARS + 5);
    let refused = port_batch.run(
        &ToolCall {
            id: "ws3".into(),
            name: "web_search".into(),
            arguments: json!({"query": too_long}).to_string(),
        },
        &CancelToken::new(),
    );
    match refused {
        ToolRun::Finished { output, is_error } => {
            assert!(is_error);
            assert!(output.contains("exceeds 400"), "{output}");
        }
        other => panic!("unexpected {other:?}"),
    }

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&ws);
}

// ── 4. Storage-backed `memory`, `schedule`, `subagent` / `swarm` + artifacts ─

#[test]
fn storage_tools_enforce_effect_classes_and_fail_closed_owner_scoping() {
    let dir = unique_test_dir("storage-scope");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client(); // scoped to OWNER_ID = 7

    // Verify ReadOnly vs Mutating classification across all newly added tools.
    let good_port = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-good", None, None)
        .with_storage(Arc::clone(&client), "conv-1");
    for ro in [
        "web_search",
        "web_fetch",
        "fetch_url",
        "search_memories",
        "recall_memory",
        "schedule_list",
        "get_agent_result",
        "list_agents",
        "subagent_status",
        "read_artifact",
        "list_artifacts",
    ] {
        assert_eq!(good_port.effect_class(ro), EffectClass::ReadOnly, "{ro}");
    }
    for mutating in [
        "create_memory",
        "save_memory",
        "update_memory",
        "delete_memory",
        "merge_memories",
        "schedule_create",
        "schedule_manage",
        "spawn_agents",
        "spawn_subagent",
        "manage_agents",
        "terminate_subagent",
        "store_artifact",
    ] {
        assert_eq!(
            good_port.effect_class(mutating),
            EffectClass::Mutating,
            "{mutating}"
        );
    }

    // Wrong owner_user_id (999 != client.owner_id() == 7) MUST refuse EVERY tool before storage!
    let mismatched_port = ProductionToolPort::new(dir.clone(), 999, "t-bad", None, None)
        .with_storage(Arc::clone(&client), "conv-1");
    let cancel = CancelToken::new();
    for (tool, args) in [
        ("search_memories", json!({"query": "x"})),
        ("create_memory", json!({"content": "x"})),
        ("schedule_list", json!({})),
        (
            "schedule_create",
            json!({"name": "n", "schedule": "0 * * * *", "command": "echo hi"}),
        ),
        (
            "spawn_agents",
            json!({"agents": [{"role": "r", "objective": "o"}]}),
        ),
        ("get_agent_result", json!({})),
        ("store_artifact", json!({"key": "k", "content": "v"})),
        ("read_artifact", json!({"key": "k"})),
    ] {
        let res = mismatched_port.run(
            &ToolCall {
                id: format!("c-{tool}"),
                name: tool.into(),
                arguments: args.to_string(),
            },
            &cancel,
        );
        match res {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(
                    reason.contains("owner_scope_mismatch"),
                    "tool {tool} wrong reason: {reason}"
                );
            }
            other => panic!("expected RefusedBeforeEntry for {tool}, got {other:?}"),
        }
    }

    drop(mismatched_port);
    drop(good_port);
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn memory_tools_full_crud_merge_and_persistence_against_real_tofudb() {
    let dir = unique_test_dir("mem-crud");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let port = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-mem", None, None)
        .with_storage(Arc::clone(&client), "conv-mem");
    let cancel = CancelToken::new();

    // 1. Create two memories.
    let created1: Value = match port.run(
        &ToolCall {
            id: "m1".into(),
            name: "create_memory".into(),
            arguments: json!({
                "content": "User prefers concise Rust implementations.",
                "category": "preference",
                "tags": ["rust", "style"]
            })
            .to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    let id1 = created1["memory_id"].as_str().unwrap().to_owned();

    let created2: Value = match port.run(
        &ToolCall {
            id: "m2".into(),
            name: "save_memory".into(),
            arguments: json!({
                "content": "User avoids concurrency pools and semaphores.",
                "category": "preference",
                "tags": ["architecture"]
            })
            .to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    let id2 = created2["memory_id"].as_str().unwrap().to_owned();

    // 2. Search memories by keyword.
    let found: Value = match port.run(
        &ToolCall {
            id: "m3".into(),
            name: "search_memories".into(),
            arguments: json!({"query": "concise Rust"}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(found["count"], 1);
    assert_eq!(found["memories"][0]["id"], id1);

    // 3. Update memory #1 via CAS.
    let updated: Value = match port.run(
        &ToolCall {
            id: "m4".into(),
            name: "update_memory".into(),
            arguments: json!({
                "memory_id": id1,
                "content": "User strongly prefers native Rust without GIL.",
                "tags": ["rust", "zero-gil"]
            })
            .to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(updated["ok"], true);
    assert_eq!(updated["version"], 2);

    // 4. Merge memories #1 and #2 into a consolidated memory.
    let merged: Value = match port.run(
        &ToolCall {
            id: "m5".into(),
            name: "merge_memories".into(),
            arguments: json!({
                "memory_ids": [id1, id2],
                "content": "User prefers native Rust without GIL or pool caps."
            })
            .to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(merged["ok"], true);
    let merged_id = merged["memory_id"].as_str().unwrap().to_owned();
    assert_eq!(merged["merged_from"].as_array().unwrap().len(), 2);

    // Verify directly in `tofu-db` `record.list` that only `merged_id` remains.
    let listed = client
        .query(
            "record.list",
            json!({"namespace": MEMORY_NAMESPACE, "include_value": true, "limit": 50}).as_object(),
            None,
            None,
        )
        .unwrap();
    let items = listed.as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["key"], format!("{OWNER_ID}:{merged_id}"));
    assert!(items[0]["value"]["body"]
        .as_str()
        .unwrap()
        .contains("without GIL or pool caps"));

    // 5. Delete remaining memory.
    let deleted: Value = match port.run(
        &ToolCall {
            id: "m6".into(),
            name: "delete_memory".into(),
            arguments: json!({"memory_id": merged_id}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(deleted["ok"], true);

    let after = client
        .query(
            "record.list",
            json!({"namespace": MEMORY_NAMESPACE, "include_value": false, "limit": 50}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(after.as_array().unwrap().len(), 0);
    drop(port);
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn timer_manage_runs_through_the_native_owner_storage_port() {
    let dir = unique_test_dir("timer-manage");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let now = "2026-12-04T09:00:00";
    for (operation, id, payload) in [
        (
            "timer.create",
            "timer-manage-desktop",
            json!({
                "timer_id":"managed-timer", "user_id":OWNER_ID, "conv_id":"conv-timer",
                "check_instruction":"Check the owned fixture", "continuation_message":"Run the timer",
                "created_at":now, "updated_at":now,
            }),
        ),
        (
            "timer.poll.commit",
            "managed-timer-poll",
            json!({
                "timer_id":"managed-timer", "user_id":OWNER_ID, "poll_id":"managed-timer.p1",
                "poll_time":now, "decision":"wait", "reason":"Owned timer evidence",
            }),
        ),
    ] {
        client
            .command(operation, payload.as_object(), Some(id), None)
            .unwrap();
    }
    let owner_config = json!({"schedulerEnabled": true});
    let specification = tofu_contracts::timer_management::specification();
    let cancel = CancelToken::new();
    let cancel_call = ToolCall {
        id: "approval-denied".into(),
        name: "timer_manage".into(),
        arguments: json!({"action":"cancel","timer_id":"managed-timer"}).to_string(),
    };
    for denied_config in [
        json!({}),
        json!({"schedulerEnabled": true, "planMode": true}),
        json!({"schedulerEnabled": true, "sessionRole": "l0"}),
        json!({"schedulerEnabled": true, "session_role": "task_worker_l2"}),
        json!({"schedulerEnabled": true, "dagNodeId": "delegated"}),
    ] {
        let denied = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-denied", None, None)
            .with_storage(Arc::clone(&client), "conv-timer")
            .with_timer_management(denied_config.as_object());
        let attempt = denied.run(&cancel_call, &cancel);
        assert!(
            matches!(attempt, ToolRun::RefusedBeforeEntry { .. }),
            "{attempt:?}"
        );
        let mut specs = vec![specification.clone()];
        ProductionToolPort::project_timer_management(
            &mut specs,
            ProductionToolPort::permits_timer_management(denied_config.as_object()),
        );
        assert!(specs.is_empty(), "{denied_config}");
    }
    let mut specs = vec![specification.clone(), specification.clone()];
    ProductionToolPort::project_timer_management(&mut specs, true);
    assert_eq!(specs, vec![specification]);
    let tools = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-timer", None, None)
        .with_storage(Arc::clone(&client), "conv-timer")
        .with_timer_management(owner_config.as_object());
    let run = |command: &str, action: &str| {
        tools.run(
            &ToolCall {
                id: command.into(),
                name: "timer_manage".into(),
                arguments: json!({"action":action,"timer_id":"managed-timer","limit":1})
                    .to_string(),
            },
            &cancel,
        )
    };
    for (action, expected) in [
        ("list", "managed-timer"),
        ("status", "Status: active"),
        ("log", "Owned timer evidence"),
        ("cancel", "Timer managed-timer cancelled."),
    ] {
        let ToolRun::Finished { output, is_error } = run(action, action) else {
            panic!("timer_manage {action} did not reach native execution");
        };
        assert!(!is_error, "{output}");
        assert!(output.contains(expected), "{output}");
    }
    let replay = run("cancel", "cancel");
    assert!(
        matches!(
            replay,
            ToolRun::Finished {
                is_error: false,
                ..
            }
        ),
        "{replay:?}"
    );
    let duplicate = run("cancel-again", "cancel");
    assert!(
        matches!(duplicate, ToolRun::Finished { is_error: true, .. }),
        "{duplicate:?}"
    );
    let row = client
        .query(
            "timer.get",
            json!({
                "timer_id":"managed-timer","user_id":OWNER_ID,
            })
            .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(row["status"], "cancelled");
    assert!(row["cancelled_at"]
        .as_str()
        .is_some_and(|time| time.ends_with('Z')));
    let other_owner = ProductionToolPort::new(dir.clone(), 999, "t-foreign", None, None)
        .with_storage(Arc::clone(&client), "conv-timer")
        .with_timer_management(owner_config.as_object());
    let attempt = other_owner.run(
        &ToolCall {
            id: "foreign".into(),
            name: "timer_manage".into(),
            arguments: json!({"action":"status","timer_id":"managed-timer"}).to_string(),
        },
        &cancel,
    );
    assert!(
        matches!(attempt, ToolRun::RefusedBeforeEntry { .. }),
        "{attempt:?}"
    );
}

#[test]
fn schedule_tools_full_lifecycle_against_real_tofudb() {
    let dir = unique_test_dir("sched-crud");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let port = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-sched", None, None)
        .with_storage(Arc::clone(&client), "conv-sched");
    let cancel = CancelToken::new();

    // 1. Default-safe fail-closed refusal for `command` when SCHEDULER_ALLOW_CODE_EXEC is off,
    // followed by creating a `prompt` scheduled task.
    let refused_cmd = port.run(
        &ToolCall {
            id: "s0".into(),
            name: "schedule_create".into(),
            arguments: json!({
                "name": "Blocked Shell",
                "schedule": "0 3 * * *",
                "command": "echo blocked",
                "task_type": "command"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        refused_cmd,
        ToolRun::Finished { is_error: true, ref output } if output.contains("SCHEDULER_ALLOW_CODE_EXEC")
    ));

    let created: Value = match port.run(
        &ToolCall {
            id: "s1".into(),
            name: "schedule_create".into(),
            arguments: json!({
                "name": "Nightly Health Check",
                "schedule": "0 3 * * *",
                "command": "Check nightly health",
                "task_type": "prompt",
                "description": "Checks nightly health"
            })
            .to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    let sched_id = created["task_id"].as_str().unwrap().to_owned();
    assert_eq!(created["ok"], true);

    // 2. List scheduled tasks.
    let listed: Value = match port.run(
        &ToolCall {
            id: "s2".into(),
            name: "schedule_list".into(),
            arguments: json!({}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(listed["count"], 1);
    assert_eq!(listed["tasks"][0]["id"], sched_id);

    // 3. Disable -> Update -> Enable -> Get -> Log -> Delete via `schedule_manage`.
    for (idx, args) in [
        json!({"action": "disable", "task_id": sched_id}),
        json!({"action": "update", "task_id": sched_id, "updates": {"name": "Hourly Health", "schedule": "0 * * * *"}}),
        json!({"action": "enable", "task_id": sched_id}),
        json!({"action": "get", "task_id": sched_id}),
        json!({"action": "log", "task_id": sched_id}),
    ]
    .into_iter()
    .enumerate()
    {
        let res = port.run(
            &ToolCall {
                id: format!("s-op-{idx}"),
                name: "schedule_manage".into(),
                arguments: args.to_string(),
            },
            &cancel,
        );
        match res {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "schedule_manage op {idx} failed: {output}");
                if idx == 3 {
                    let got: Value = serde_json::from_str(&output).unwrap();
                    assert_eq!(got["name"], "Hourly Health");
                    assert_eq!(got["schedule"], "0 * * * *");
                    assert_eq!(got["enabled"], 1);
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    let deleted = port.run(
        &ToolCall {
            id: "s-del".into(),
            name: "schedule_manage".into(),
            arguments: json!({"action": "delete", "task_id": sched_id}).to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        deleted,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));

    let listed_after: Value = match port.run(
        &ToolCall {
            id: "s-list-after".into(),
            name: "schedule_list".into(),
            arguments: json!({}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(listed_after["count"], 0);
    drop(port);
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn retained_swarm_and_artifact_tools_work_against_real_tofudb() {
    let dir = unique_test_dir("swarm-crud");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let port = ProductionToolPort::new(dir.clone(), OWNER_ID, "t-swarm", None, None)
        .with_storage(Arc::clone(&client), "conv-swarm");
    let cancel = CancelToken::new();

    let roster = json!({"agents":[
        {"agent_id":"researcher-1","role":"researcher","objective":"Survey Rust TLS"},
        {"agent_id":"tester-1","role":"tester","objective":"Write unit tests"},
    ]});
    let launch = port.run(
        &ToolCall {
            id: "unadmitted".into(),
            name: "spawn_agents".into(),
            arguments: roster.to_string(),
        },
        &cancel,
    );
    assert!(matches!(launch, ToolRun::RefusedBeforeEntry { reason }
        if reason.contains("requires an admitted model route")));
    let lookup = json!({"swarm_key":format!("swarm:{OWNER_ID}:conv-swarm")});
    assert!(client
        .query("swarm.session.get", lookup.as_object(), None, None)
        .unwrap()
        .is_null());

    // Seed the retained storage-only representation, then exercise its actual
    // management and artifact tools through the current port.
    let fixture = StorageToolContext {
        client: &client,
        owner_user_id: OWNER_ID,
        conversation_id: "conv-swarm",
        task_id: "t-swarm",
        turn_id: "t-swarm",
        call_id: "retained-roster",
        frame_id: 0,
        pending_subframe_folds: None,
    };
    let spawned: Value = match tool_spawn_agents(&fixture, &roster, &cancel) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(spawned["ok"], true);
    assert_eq!(spawned["spawned"].as_array().unwrap().len(), 2);
    let swarm_key = spawned["swarm_key"].as_str().unwrap().to_owned();

    // 2. Complete one agent and inspect via `get_agent_result`.
    let completed = port.run(
        &ToolCall {
            id: "a2".into(),
            name: "manage_agents".into(),
            arguments: json!({
                "action": "complete",
                "swarm_key": swarm_key,
                "agent_id": "researcher-1",
                "summary": "rustls + ring verified"
            })
            .to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        completed,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));

    let got_one: Value = match port.run(
        &ToolCall {
            id: "a3".into(),
            name: "get_agent_result".into(),
            arguments: json!({"swarm_key": swarm_key, "agent_id": "researcher-1"}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(got_one["state"]["status"], "running");
    assert_eq!(got_one["state"]["agent"]["status"], "completed");
    assert_eq!(
        got_one["agent"]["result"]["summary"],
        "rustls + ring verified"
    );

    // 3. Store, read, and list shared subagent artifacts (`subagent_artifact_v1`).
    let stored = port.run(
        &ToolCall {
            id: "art1".into(),
            name: "store_artifact".into(),
            arguments: json!({"key": "tls-report", "content": "# TLS Report\nAll checks passed."})
                .to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        stored,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));

    let read_art: Value = match port.run(
        &ToolCall {
            id: "art2".into(),
            name: "read_artifact".into(),
            arguments: json!({"key": "tls-report"}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert!(read_art["content"]
        .as_str()
        .unwrap()
        .contains("All checks passed"));

    let listed_art: Value = match port.run(
        &ToolCall {
            id: "art3".into(),
            name: "list_artifacts".into(),
            arguments: json!({}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(listed_art["count"], 1);
    assert_eq!(listed_art["artifacts"][0]["key"], "tls-report");

    // Cross-verify raw storage namespace directly in `tofu-db`.
    let raw = client
        .query(
            "record.list",
            json!({"namespace": ARTIFACT_NAMESPACE, "prefix": "conv-swarm:", "include_value": false, "limit": 20})
                .as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(raw.as_array().unwrap().len(), 1);

    // 4. Terminate swarm via `terminate_subagent` alias.
    let terminated = port.run(
        &ToolCall {
            id: "a4".into(),
            name: "terminate_subagent".into(),
            arguments: json!({"swarm_key": swarm_key}).to_string(),
        },
        &cancel,
    );
    assert!(matches!(
        terminated,
        ToolRun::Finished {
            is_error: false,
            ..
        }
    ));

    let sess_after: Value = match port.run(
        &ToolCall {
            id: "a5".into(),
            name: "subagent_status".into(),
            arguments: json!({"swarm_key": swarm_key}).to_string(),
        },
        &cancel,
    ) {
        ToolRun::Finished { output, is_error } => {
            assert!(!is_error, "{output}");
            serde_json::from_str(&output).unwrap()
        }
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(sess_after["status"], "terminated");
    drop(port);
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

// ── 5. Full end-to-end multi-turn `tofu-engine serve` integration test ───────

#[test]
fn resident_serve_executes_multiturn_anthropic_thinking_and_storage_web_tools_end_to_end() {
    let dir = unique_test_dir("e2e-serve");
    let data_root = dir.join("data");
    fs::create_dir_all(&data_root).unwrap();
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let storage_cfg = dir.join("storage.json");
    let control_file = dir.join("control.json");
    let stderr_path = dir.join("engine.stderr");
    db.write_storage_config(&storage_cfg);
    let client = db.client();
    let search_host = dir.join("tofu-mcp-host");
    fs::write(&search_host, r#"#!/bin/sh
test "$1" = --native-network-owner && test "$2" = 7 || exit 1
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed 's/.*"id":\([0-9][0-9]*\).*/\1/')
  case "$line" in
    *'"method":"native_web_search"'*'"owner_user_id":7'*'"query":"rust reference"'*)
      printf '{"id":%s,"result":{"output":"Reference: https://doc.rust-lang.org/reference/","is_error":false}}\n' "$id";;
    *) printf '{"id":%s,"result":null}\n' "$id";;
  esac
done
"#).unwrap();
    fs::set_permissions(&search_host, fs::Permissions::from_mode(0o755)).unwrap();

    // Local document server that `tofu-engine serve` fetches natively via `web_fetch`.
    let doc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let doc_addr = doc_listener.local_addr().unwrap();
    let doc_srv = thread::spawn(move || {
        let (mut sock, _) = doc_listener.accept().unwrap();
        let _ = read_http_request(&mut sock);
        let body = "<html><title>Native Spec</title><body><p>ToFu runs natively in Rust.</p></body></html>";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        sock.write_all(resp.as_bytes()).unwrap();
    });

    // Mock 2-round Anthropic Messages SSE provider server.
    let llm_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    let round2_body_capture = Arc::new(Mutex::new(None::<Value>));
    let round2_cap = Arc::clone(&round2_body_capture);
    let doc_url = format!("http://{doc_addr}/spec");

    let llm_srv = thread::spawn(move || {
        // Round 1: stream thinking and four built-in tool calls.
        {
            let (mut sock, _) = llm_listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            assert!(req.request_line.starts_with("POST /v1/messages "));
            let request: Value = serde_json::from_slice(&req.body).unwrap();
            assert!(request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|spec| spec["name"] == "web_search"
                    && spec["input_schema"]["properties"]["queries"].is_object()));
            let mem_args =
                json!({"content": "Rust engine handles tools natively", "category": "fact"})
                    .to_string();
            let sched_args = json!({"name": "Sync", "schedule": "0 * * * *", "task_type": "prompt", "command": "Run sync check"}).to_string();
            let fetch_args = json!({"url": doc_url}).to_string();
            let chunks = [
                format!(
                    "event: message_start\ndata: {}\n\n",
                    json!({"type":"message_start","message":{"id":"m1","usage":{"input_tokens":50}}})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Saving memory, creating schedule, and fetching spec."}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":0})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_mem","name":"create_memory","input":{}}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json": mem_args}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":1})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_sched","name":"schedule_create","input":{}}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json": sched_args}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":2})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_web","name":"web_fetch","input":{}}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json": fetch_args}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":3})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":4,"content_block":{"type":"tool_use","id":"toolu_search","name":"web_search","input":{}}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":4,"delta":{"type":"input_json_delta","partial_json":json!({"query":"rust reference"}).to_string()}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":4})
                ),
                format!(
                    "event: message_delta\ndata: {}\n\n",
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":30}})
                ),
                format!(
                    "event: message_stop\ndata: {}\n\n",
                    json!({"type":"message_stop"})
                ),
            ];
            let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
            write_chunked_sse(&mut sock, &refs);
        }

        // Round 2: receive tool results, then stream terminal thinking and the answer.
        {
            let (mut sock, _) = llm_listener.accept().unwrap();
            let req = read_http_request(&mut sock);
            let parsed: Value = serde_json::from_slice(&req.body).unwrap();
            *round2_cap.lock().unwrap() = Some(parsed);
            let chunks = [
                format!(
                    "event: message_start\ndata: {}\n\n",
                    json!({"type":"message_start","message":{"id":"m2","usage":{"input_tokens":120}}})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Verified all four tool outputs cleanly."}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":0})
                ),
                format!(
                    "event: content_block_start\ndata: {}\n\n",
                    json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}})
                ),
                format!(
                    "event: content_block_delta\ndata: {}\n\n",
                    json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"All four native Rust tools completed cleanly."}})
                ),
                format!(
                    "event: content_block_stop\ndata: {}\n\n",
                    json!({"type":"content_block_stop","index":1})
                ),
                format!(
                    "event: message_delta\ndata: {}\n\n",
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12}})
                ),
                format!(
                    "event: message_stop\ndata: {}\n\n",
                    json!({"type":"message_stop"})
                ),
            ];
            let refs: Vec<&str> = chunks.iter().map(String::as_str).collect();
            write_chunked_sse(&mut sock, &refs);
        }
    });

    // Spawn real `tofu-engine serve`.
    let stderr_file = File::create(&stderr_path).unwrap();
    let mut child: Child = Command::new(env!("CARGO_BIN_EXE_tofu-engine"))
        .args([
            "serve",
            "--storage-config",
            storage_cfg.to_str().unwrap(),
            "--data-root",
            data_root.to_str().unwrap(),
            "--control-file",
            control_file.to_str().unwrap(),
            "--provider-base-url",
            &format!("http://{llm_addr}/v1"),
            "--worker-id",
            "w6b-e2e-worker",
            "--mcp-host-bin",
            search_host.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) > 0 {
            let _ = tx.send(line);
        }
    });
    let ready_line = rx.recv_timeout(WATCHDOG).unwrap_or_else(|_| {
        let err = fs::read_to_string(&stderr_path).unwrap_or_default();
        panic!("tofu-engine serve failed to emit execution.ready; stderr:\n{err}");
    });
    let readiness: Value = serde_json::from_str(&ready_line).unwrap();
    assert_eq!(readiness["event"], "execution.ready");

    // Enqueue a real turn configured for Anthropic protocol + loopback web_fetch.
    let now = now_unix_ms();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": "conv-e2e-w6b",
                "user_id": OWNER_ID,
                "command_id": "pair-e2e-w6b",
                "input_projection": {"content": "Remember fact, schedule sync, and fetch spec."},
                "config": {
                    "model": "claude-sonnet-4",
                    "protocol": "anthropic",
                    "apiKey": "sk-e2e-ant",
                    "allowPrivateWebIps": true,
                },
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "W6B E2E",
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some("pair-e2e-w6b"),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(&client, OWNER_ID, &attempt_id, now, "dispatch-e2e-w6b").unwrap();

    // Wait for turn to settle `completed`.
    let deadline = Instant::now() + WATCHDOG;
    let settled_turn = loop {
        let rec = read_turn_record(&client, OWNER_ID, "conv-e2e-w6b", &turn_id).unwrap();
        if rec["status"].as_str() == Some("completed") {
            break rec;
        }
        assert!(
            Instant::now() < deadline,
            "turn did not complete; last state={rec}, stderr:\n{}",
            fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        thread::sleep(Duration::from_millis(30));
    };

    // Assert terminal thinking & final content were both projected (Round 1 thinking
    // was cleared by `delta_reset` at tool boundary per Python parity, while still
    // durably logged in `read_all_task_events`!).
    assert!(settled_turn["projection"]["thinking"]
        .as_str()
        .unwrap_or("")
        .contains("Verified all four tool outputs cleanly."));
    assert_eq!(
        settled_turn["projection"]["content"].as_str(),
        Some("All four native Rust tools completed cleanly.")
    );

    // Assert Round 2 received results from the four native entry points.
    let r2 = round2_body_capture
        .lock()
        .unwrap()
        .clone()
        .expect("round 2 request captured");
    let r2_text = r2.to_string();
    assert!(
        r2_text.contains("ToFu runs natively in Rust."),
        "web_fetch output missing from round 2: {r2_text}"
    );
    assert!(
        r2_text.contains("https://doc.rust-lang.org/reference/"),
        "web_search evidence missing: {r2_text}"
    );
    assert!(
        r2_text.contains("memory_id"),
        "create_memory output missing from round 2: {r2_text}"
    );
    assert!(
        r2_text.contains("task_id"),
        "schedule_create output missing from round 2: {r2_text}"
    );

    // Assert Round 1 thinking delta was durably logged in the task event stream,
    // AND durable `tool_effect` intent barriers were written for mutating tools ONLY
    // (`create_memory` & `schedule_create`), and NOT for read-only `web_fetch`!
    let events = read_all_task_events(&client, &task_id).unwrap();
    assert!(
        events.iter().any(|row| {
            let ev = &row["event"];
            ev["type"].as_str() == Some("delta")
                && ev["thinking"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Saving memory, creating schedule, and fetching spec.")
        }),
        "Round 1 thinking delta missing from durable task events"
    );
    let effect_intent_tools: Vec<String> = events
        .iter()
        .map(|row| &row["event"])
        .filter(|ev| {
            ev["type"].as_str() == Some("tool_effect")
                && ev["executionEffect"]["state"].as_str() == Some("entered")
        })
        .filter_map(|ev| ev["toolName"].as_str().map(str::to_owned))
        .collect();
    assert!(
        effect_intent_tools.iter().any(|t| t == "create_memory"),
        "missing tool_effect intent for create_memory: {effect_intent_tools:?}"
    );
    assert!(
        effect_intent_tools.iter().any(|t| t == "schedule_create"),
        "missing tool_effect intent for schedule_create: {effect_intent_tools:?}"
    );
    assert!(
        !effect_intent_tools
            .iter()
            .any(|t| t == "web_fetch" || t == "web_search"),
        "web reads must preserve read-only settlement: {effect_intent_tools:?}"
    );

    // Assert durable memory & scheduled task records exist in `IsolatedTofuDb`!
    let mems = client
        .query(
            "record.list",
            json!({"namespace": MEMORY_NAMESPACE, "include_value": true, "limit": 20}).as_object(),
            None,
            None,
        )
        .unwrap();
    let mem_rows = mems.as_array().unwrap();
    assert_eq!(mem_rows.len(), 1);
    assert_eq!(
        mem_rows[0]["value"]["body"],
        "Rust engine handles tools natively"
    );

    let scheds = client
        .query(
            "scheduler.task.list",
            json!({"user_id": OWNER_ID}).as_object(),
            None,
            None,
        )
        .unwrap();
    assert_eq!(scheds.as_array().unwrap().len(), 1);
    assert_eq!(scheds[0]["name"], "Sync");

    // Cleanly terminate `tofu-engine serve` with SIGTERM and verify exit code 0.
    // SAFETY: sending SIGTERM to our owned child process.
    unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "tofu-engine serve exited with {status}; stderr:\n{}",
        fs::read_to_string(&stderr_path).unwrap_or_default()
    );

    doc_srv.join().unwrap();
    llm_srv.join().unwrap();
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(target_os = "linux")]
#[test]
fn web_fetch_uses_a_paired_page_after_connect_failure_and_keeps_http_denials() {
    use std::os::unix::net::UnixListener;
    use tofu_core_rs::engine::tools::web::HomeResourceEndpoint;
    use tofu_resource_fabric::network::relay_socket::socket_address;

    let root = unique_test_dir("web-fetch-shared-page");
    let socket = socket_address(&root).unwrap();
    let relay = UnixListener::bind_addr(&socket).unwrap();
    let relay_request = relay.try_clone().unwrap();

    let page = "http://pages.example/article";
    let worker = thread::spawn(move || {
        let (mut connection, _) = relay_request.accept().unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut header = [0; 10];
        connection.read_exact(&mut header).unwrap();
        assert_eq!(u64::from_be_bytes(header[..8].try_into().unwrap()), 9);
        let mut url = vec![0; u16::from_be_bytes(header[8..].try_into().unwrap()) as usize];
        connection.read_exact(&mut url).unwrap();
        assert_eq!(url, page.as_bytes());
        connection.write_all(br#"{"status":200,"content_type":"text/plain","location":null,"body_b64":"ZnJvbSBub2Rl","truncated":false}"#).unwrap();
    });

    let offline_proxy = tokio::net::TcpSocket::new_v4().unwrap();
    offline_proxy.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let offline = offline_proxy.local_addr().unwrap();
    let owner = HomeResourceEndpoint {
        data_dir: root.clone(),
        owner: 9,
    };
    let mut config = WebToolConfig {
        proxy_url: Some(format!("http://{offline}")),
        home_resources: Some(owner),
        ..WebToolConfig::default()
    };
    let cancel = CancelToken::new();
    let response = http_fetch(&config, "GET", page, &[], None, false, &cancel).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"from node");
    worker.join().unwrap();

    let policy_proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = policy_proxy.local_addr().unwrap();
    let denying_route = thread::spawn(move || {
        let (mut stream, _) = policy_proxy.accept().unwrap();
        let _ = read_http_request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
    });
    config.proxy_url = Some(format!("http://{proxy}"));
    let response = http_fetch(&config, "GET", page, &[], None, false, &cancel).unwrap();
    assert_eq!(response.status, 403);
    denying_route.join().unwrap();
    relay.set_nonblocking(true).unwrap();
    assert_eq!(
        relay.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    let _ = fs::remove_dir_all(root);
}

struct ScriptedStreamingStep {
    thinking: &'static str,
    text: &'static str,
    calls: Vec<ToolCall>,
    drop_after_stream: bool,
}

struct ScriptedStreamingProvider {
    steps: Vec<ScriptedStreamingStep>,
    cursor: AtomicUsize,
}

impl ProviderPort for ScriptedStreamingProvider {
    fn stream(
        &self,
        _request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        _cancel: &CancelToken,
    ) -> ProviderOutcome {
        let idx = self.cursor.fetch_add(1, Ordering::SeqCst);
        let Some(step) = self.steps.get(idx) else {
            return ProviderOutcome::Internal {
                detail: format!("scripted provider exhausted at step {idx}"),
            };
        };
        if !step.thinking.is_empty() {
            on_item(StreamItem::Thinking(step.thinking.to_owned()));
        }
        if !step.text.is_empty() {
            on_item(StreamItem::Text(step.text.to_owned()));
        }
        for call in &step.calls {
            on_item(StreamItem::ToolCall(call.clone()));
        }
        if step.drop_after_stream {
            return ProviderOutcome::Dropped {
                partial_text: step.text.to_owned(),
                detail: "simulated_midstream_drop".into(),
            };
        }
        ProviderOutcome::Completed {
            text: step.text.to_owned(),
            tool_calls: step.calls.clone(),
            finish_reason: if step.calls.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            },
            usage: json!({"prompt_tokens": 20, "completion_tokens": 10}),
            reasoning_blocks: Vec::new(),
        }
    }
}

struct RecordingSink {
    events: Mutex<Vec<Value>>,
}

impl RecordingSink {
    fn new() -> Self {
        Self {
            events: Mutex::new(Vec::new()),
        }
    }

    fn snapshot(&self) -> Vec<Value> {
        self.events.lock().unwrap().clone()
    }
}

impl tofu_core_rs::engine::ports::EventSink for RecordingSink {
    fn publish(&self, event: &Value) {
        self.events.lock().unwrap().push(event.clone());
    }
}

struct TestNoopRequeue;

impl tofu_core_rs::engine::storage_v2::SteerRequeue for TestNoopRequeue {
    fn confirm(
        &self,
        _: &tofu_core_rs::engine::storage_v2::StorageIdentity,
        _: &[Value],
    ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
        Ok(())
    }

    fn requeue(
        &self,
        _: &tofu_core_rs::engine::storage_v2::StorageIdentity,
        _: &Value,
        _: &str,
    ) -> Result<(), tofu_core_rs::engine::ports::StoreError> {
        Ok(())
    }
}

fn setup_real_tofudb_session(
    tag: &str,
) -> (
    PathBuf,
    IsolatedTofuDb,
    Arc<StorageV2Client>,
    String,
    String,
    String,
    String,
    Arc<tofu_core_rs::engine::serve::LiveProjection>,
    tofu_core_rs::engine::storage_v2::StorageV2DurableStore,
) {
    let dir = unique_test_dir(tag);
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let now = now_unix_ms();
    let conv_id = format!("conv-{tag}");
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": format!("pair-{tag}"),
                "input_projection": {"content": "Run streaming test."},
                "config": {"model": "test-model"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": tag,
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(&format!("pair-{tag}")),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("test-stream-{attempt_id}");
    client
        .command(
            "turn.attempt.bind",
            json!({
                "attempt_id": attempt_id,
                "task_id": task_id,
                "user_id": OWNER_ID,
            })
            .as_object(),
            Some(&format!("bind-{attempt_id}")),
            None,
        )
        .unwrap();
    let head = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    let base_revision = head["projectionRevision"].as_u64().unwrap();
    let identity = tofu_core_rs::engine::storage_v2::StorageIdentity {
        owner_user_id: OWNER_ID,
        conversation_id: conv_id.clone(),
        task_id: task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let projection = Arc::new(tofu_core_rs::engine::serve::LiveProjection::new(
        base_revision,
        1,
        String::new(),
        String::new(),
        Vec::new(),
    ));
    let store = tofu_core_rs::engine::storage_v2::StorageV2DurableStore::new(
        Arc::clone(&client),
        identity,
        tofu_core_rs::engine::storage_v2::CheckpointArchive {
            archive_id: format!("ckpt-{attempt_id}"),
            created_at_ms: now,
        },
        projection.clone(),
        Arc::new(TestNoopRequeue),
    )
    .unwrap();
    (
        dir, db, client, conv_id, turn_id, attempt_id, task_id, projection, store,
    )
}

#[test]
fn session_streams_readonly_tools_and_preserves_narration_in_live_projection() {
    use tofu_core_rs::engine::redaction::ExactValueRedactor;
    use tofu_core_rs::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};

    let (dir, db, client, conv_id, turn_id, attempt_id, task_id, _projection, store) =
        setup_real_tofudb_session("readonly-narration");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("notes.txt"), "hello streaming projection").unwrap();

    let tools = ProductionToolPort::new(ws, OWNER_ID, task_id.clone(), None, None);
    let provider = ScriptedStreamingProvider {
        steps: vec![
            ScriptedStreamingStep {
                thinking: "Need to inspect notes.txt and search available git tools.",
                text: "I will read notes.txt first.",
                calls: vec![
                    ToolCall {
                        id: "call-read-1".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "notes.txt"}).to_string(),
                    },
                    ToolCall {
                        id: "call-search-1".into(),
                        name: "search_tools".into(),
                        arguments: json!({"query": "git"}).to_string(),
                    },
                ],
                drop_after_stream: false,
            },
            ScriptedStreamingStep {
                thinking: "Got the contents cleanly.",
                text: "Done reading notes.txt.",
                calls: Vec::new(),
                drop_after_stream: false,
            },
        ],
        cursor: AtomicUsize::new(0),
    };
    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id,
        attempt_id: attempt_id.clone(),
        turn_id: turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "test-model".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "Inspect notes")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "settlement_error={:?}, error_kind={:?}, error_detail={:?}",
        outcome.settlement_error, outcome.error_kind, outcome.error_detail
    );
    for t in &outcome.tools {
        assert!(
            !t.is_error,
            "unexpected tool error on {}: {}",
            t.call.name, t.result
        );
    }
    assert_eq!(outcome.content, "Done reading notes.txt.");

    // Verify emitted event stream carries human-readable query, toolArgs, llmRound, non-discard reset.
    let emitted = sink.snapshot();
    let starts: Vec<&Value> = emitted
        .iter()
        .filter(|e| e["type"] == "tool_start")
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["roundNum"], 1);
    assert_eq!(starts[0]["llmRound"], 0);
    assert_eq!(starts[0]["toolCallId"], "call-read-1");
    assert_eq!(starts[0]["status"], "searching");
    assert_eq!(
        starts[0]["toolArgs"],
        json!({"path": "notes.txt"}).to_string()
    );
    assert!(
        !starts[0]["query"].as_str().unwrap().starts_with('{'),
        "tool_start.query must be human-readable, got {:?}",
        starts[0]["query"]
    );
    assert_eq!(
        starts[0]["assistantContent"],
        "I will read notes.txt first."
    );
    assert_eq!(
        starts[0]["thinking"],
        "Need to inspect notes.txt and search available git tools."
    );
    assert_eq!(starts[1]["roundNum"], 2);
    assert_eq!(starts[1]["llmRound"], 0);
    let reset = emitted
        .iter()
        .find(|e| e["type"] == "delta_reset")
        .expect("inter-round delta_reset emitted");
    assert_eq!(reset["discard"], false);

    // Verify persisted Turn projection in real TofuDB has BOTH ReadOnly tool rounds + narration!
    let turn = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["projection"]["content"], "Done reading notes.txt.");
    assert_eq!(turn["projection"]["thinking"], "Got the contents cleanly.");
    let tool_rounds = turn["projection"]["toolRounds"].as_array().unwrap();
    assert_eq!(tool_rounds.len(), 2);
    assert_eq!(tool_rounds[0]["toolCallId"], "call-read-1");
    assert_eq!(tool_rounds[0]["status"], "done");
    assert_eq!(tool_rounds[0]["llmRound"], 0);
    assert_eq!(
        tool_rounds[0]["assistantContent"],
        "I will read notes.txt first."
    );
    assert_eq!(
        tool_rounds[0]["thinking"],
        "Need to inspect notes.txt and search available git tools."
    );
    assert_eq!(tool_rounds[1]["toolCallId"], "call-search-1");
    assert_eq!(tool_rounds[1]["status"], "done");
    assert!(tool_rounds[1]["toolSearchTotal"].as_i64().unwrap_or(0) > 0);
    assert!(tool_rounds[1]["results"]
        .as_array()
        .is_some_and(|arr| !arr.is_empty()));

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_execute_json_batch_streams_parallel_sequential_and_mutating_child_barriers() {
    use tofu_core_rs::engine::redaction::ExactValueRedactor;
    use tofu_core_rs::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};

    let (dir, db, client, conv_id, turn_id, attempt_id, task_id, _projection, store) =
        setup_real_tofudb_session("execute-batch-live");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("a.txt"), "alpha-body").unwrap();
    fs::write(ws.join("b.txt"), "beta-body").unwrap();

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, task_id.clone(), None, None);
    let batch_parallel = json!({
        "calls": [
            {"name": "read_file", "arguments": {"path": "a.txt"}, "call_id": "batch-read-a"},
            {"name": "read_file", "arguments": {"path": "b.txt"}, "call_id": "batch-read-b"}
        ]
    });
    let batch_mutating = json!({
        "execution": "sequential",
        "calls": [
            {"name": "write_file", "arguments": {"path": "created.txt", "content": "written-via-execute"}, "call_id": "batch-write-1"}
        ]
    });

    let provider = ScriptedStreamingProvider {
        steps: vec![
            ScriptedStreamingStep {
                thinking: "",
                text: "",
                calls: vec![ToolCall {
                    id: "call-exec-par".into(),
                    name: "execute".into(),
                    arguments: batch_parallel.to_string(),
                }],
                drop_after_stream: false,
            },
            ScriptedStreamingStep {
                thinking: "",
                text: "",
                calls: vec![ToolCall {
                    id: "call-exec-seq".into(),
                    name: "execute".into(),
                    arguments: batch_mutating.to_string(),
                }],
                drop_after_stream: false,
            },
            ScriptedStreamingStep {
                thinking: "",
                text: "All batches done.",
                calls: Vec::new(),
                drop_after_stream: false,
            },
        ],
        cursor: AtomicUsize::new(0),
    };
    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id: task_id.clone(),
        attempt_id: attempt_id.clone(),
        turn_id: turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "test-model".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "Run batches")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "settlement_error={:?}, error_kind={:?}, error_detail={:?}",
        outcome.settlement_error, outcome.error_kind, outcome.error_detail
    );
    assert_eq!(
        fs::read_to_string(ws.join("created.txt")).unwrap(),
        "written-via-execute"
    );

    // Verify mutating child committed BOTH entered & returned tool_effect barriers in real TofuDB!
    let task_events = read_all_task_events(&client, &task_id).unwrap();
    let write_effects: Vec<&Value> = task_events
        .iter()
        .map(|row| &row["event"])
        .filter(|ev| ev["type"] == "tool_effect" && ev["toolCallId"] == "batch-write-1")
        .collect();
    assert!(
        write_effects
            .iter()
            .any(|ev| ev["executionEffect"]["state"] == "entered"),
        "mutating child must commit entered intent barrier: {write_effects:?}"
    );
    assert!(
        write_effects
            .iter()
            .any(|ev| ev["executionEffect"]["state"] == "returned"),
        "mutating child must commit returned settlement barrier: {write_effects:?}"
    );

    let turn = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();

    // Outer execute rows carry _hiddenToolAdapter: true
    let outer_par = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-exec-par")
        .expect("outer parallel execute row");
    assert_eq!(outer_par["_hiddenToolAdapter"], true);
    assert_eq!(outer_par["llmRound"], 0);

    // Children carry human-readable query, toolArgs, execute_calls source, and parentToolCallId
    // pointing at their outer execute call (without programCallId, which is program-mode only).
    for cid in ["batch-read-a", "batch-read-b"] {
        let child = rounds
            .iter()
            .find(|r| r["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing child {cid}: {rounds:?}"));
        assert_eq!(child["source"], "execute_calls");
        assert_eq!(child["llmRound"], 0);
        assert_eq!(child["status"], "done");
        assert!(child["roundNum"].as_i64().unwrap() >= 8_700_000);
        assert_eq!(child["parentToolCallId"], "call-exec-par");
        assert!(child.get("programCallId").is_none());
        assert!(!child["query"].as_str().unwrap().starts_with('{'));
    }
    let write_child = rounds
        .iter()
        .find(|r| r["toolCallId"] == "batch-write-1")
        .expect("missing mutating child write_file");
    assert_eq!(write_child["source"], "execute_calls");
    assert_eq!(write_child["llmRound"], 1);
    assert_eq!(write_child["status"], "done");
    assert_eq!(write_child["parentToolCallId"], "call-exec-seq");
    assert!(write_child.get("programCallId").is_none());

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_execute_js_ptc_program_streams_program_events_children_and_observe() {
    use tofu_core_rs::engine::redaction::ExactValueRedactor;
    use tofu_core_rs::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};

    let (dir, db, client, conv_id, turn_id, attempt_id, task_id, _projection, store) =
        setup_real_tofudb_session("execute-ptc-live");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("data.txt"), "ptc-payload-42").unwrap();

    let tools = ProductionToolPort::new(ws, OWNER_ID, task_id.clone(), None, None);

    let prog_return = r#"
        const content = await tools.invoke("read_file", { path: "data.txt" });
        return { length: content.length, has42: content.includes("42") };
    "#;
    let prog_observe = r#"
        const content = await tools.invoke("read_file", { path: "data.txt" });
        tools.observe("needs_model_check", { preview: content.slice(0, 14) });
    "#;

    let provider = ScriptedStreamingProvider {
        steps: vec![
            ScriptedStreamingStep {
                thinking: "",
                text: "",
                calls: vec![ToolCall {
                    id: "call-ptc-1".into(),
                    name: "execute".into(),
                    arguments: json!({"input": prog_return}).to_string(),
                }],
                drop_after_stream: false,
            },
            ScriptedStreamingStep {
                thinking: "",
                text: "",
                calls: vec![ToolCall {
                    id: "call-ptc-2".into(),
                    name: "execute".into(),
                    arguments: json!({"input": prog_observe}).to_string(),
                }],
                drop_after_stream: false,
            },
            ScriptedStreamingStep {
                thinking: "",
                text: "PTC programs finished.",
                calls: Vec::new(),
                drop_after_stream: false,
            },
        ],
        cursor: AtomicUsize::new(0),
    };
    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id: task_id.clone(),
        attempt_id: attempt_id.clone(),
        turn_id: turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "test-model".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "Run PTC")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "settlement_error={:?}, error_kind={:?}, error_detail={:?}",
        outcome.settlement_error, outcome.error_kind, outcome.error_detail
    );

    // Program events must NEVER carry toolCallId.
    let emitted = sink.snapshot();
    let program_events: Vec<&Value> = emitted
        .iter()
        .filter(|e| {
            matches!(
                e["type"].as_str(),
                Some("program_start" | "program_progress" | "program_output")
            )
        })
        .collect();
    assert!(
        program_events.len() >= 6,
        "expected start/progress/output for both PTC programs, got {program_events:?}"
    );
    for ev in &program_events {
        assert!(
            ev.get("toolCallId").is_none(),
            "program event must never carry toolCallId: {ev}"
        );
        assert!(ev["roundNum"].as_i64().unwrap() >= 8_800_000);
    }

    let turn = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();

    // First PTC program row + child row linked via parentToolCallId
    let p1 = rounds
        .iter()
        .find(|r| r["_programSynthetic"] == true && r["_programCallId"] == "call-ptc-1")
        .expect("missing synthetic program 1");
    assert_eq!(p1["llmRound"], 0);
    assert_eq!(p1["programStatus"], "completed");
    assert_eq!(p1["status"], "done");
    assert_eq!(p1["programBackend"], "local_javascript");
    assert_eq!(p1["programResult"]["has42"], true);
    assert_eq!(p1["childToolNames"], json!(["read_file"]));
    let p1_child_id = p1["childCallIds"][0].as_str().unwrap();
    let p1_child = rounds
        .iter()
        .find(|r| r["toolCallId"] == p1_child_id)
        .expect("missing PTC child row");
    assert_eq!(p1_child["parentToolCallId"], "call-ptc-1");
    assert_eq!(p1_child["_programCallId"], "call-ptc-1");
    assert_eq!(p1_child["source"], "execute_program");
    assert_eq!(p1_child["llmRound"], 0);
    assert_eq!(p1_child["status"], "done");

    // Second PTC program (`tools.observe`) -> needs_model + kind: "observation"
    let p2 = rounds
        .iter()
        .find(|r| r["_programSynthetic"] == true && r["_programCallId"] == "call-ptc-2")
        .expect("missing synthetic program 2");
    assert_eq!(p2["llmRound"], 1);
    assert_eq!(p2["programStatus"], "completed");
    assert_eq!(p2["status"], "done");
    assert_eq!(p2["programStats"]["outcome"], "needs_model");
    assert_eq!(p2["programResult"]["kind"], "observation");
    assert_eq!(p2["programResult"]["reason"], "needs_model_check");

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn session_drops_early_announced_tools_on_midstream_drop_without_stuck_searching_rows() {
    use tofu_core_rs::engine::redaction::ExactValueRedactor;
    use tofu_core_rs::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};

    let (dir, db, client, conv_id, turn_id, attempt_id, task_id, _projection, store) =
        setup_real_tofudb_session("drop-early-announce");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let tools = ProductionToolPort::new(ws, OWNER_ID, task_id.clone(), None, None);

    let provider = ScriptedStreamingProvider {
        steps: vec![
            ScriptedStreamingStep {
                thinking: "Partial draft thought",
                text: "Partial draft text",
                calls: vec![ToolCall {
                    id: "call-dropped-1".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "missing.txt"}).to_string(),
                }],
                drop_after_stream: true,
            },
            ScriptedStreamingStep {
                thinking: "",
                text: "Recovered clean reply.",
                calls: Vec::new(),
                drop_after_stream: false,
            },
        ],
        cursor: AtomicUsize::new(0),
    };
    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id,
        attempt_id,
        turn_id: turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "test-model".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, "Hello")],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions::default(),
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "settlement_error={:?}, error_kind={:?}, error_detail={:?}",
        outcome.settlement_error, outcome.error_kind, outcome.error_detail
    );
    assert_eq!(outcome.content, "Recovered clean reply.");

    let turn = read_turn_record(&client, OWNER_ID, &conv_id, &turn_id).unwrap();
    assert_eq!(turn["status"], "completed");
    assert_eq!(turn["projection"]["content"], "Recovered clean reply.");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
    assert!(
        rounds.is_empty(),
        "dropped early-announced tool_start must not linger as stuck searching row: {rounds:?}"
    );

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn managed_file_write_concurrent_same_file_edits_both_succeed() {
    use std::sync::Barrier;
    use tofu_core_rs::engine::ports::ToolEventPublisher;
    use tofu_core_rs::engine::storage_v2::{claim_next_worker_job, start_attempt, WorkerClaim};

    let dir = unique_test_dir("managed-write-same-file");
    let db = IsolatedTofuDb::start(&dir.join("db"));
    let client = db.client();
    let now = now_unix_ms();
    let conv_id = "conv-managed-write-same-file".to_owned();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": "pair-managed-same-file",
                "input_projection": {"content": "Edit shared.txt concurrently."},
                "config": {"model": "test-model"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": "managed-write-same-file",
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some("pair-managed-same-file"),
            None,
        )
        .unwrap();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("conversation-attempt:{attempt_id}");
    dispatch_attempt_worker(
        &client,
        OWNER_ID,
        &attempt_id,
        now,
        "dispatch-managed-same-file",
    )
    .unwrap();
    let job = claim_next_worker_job(
        &client,
        "test-managed-write-worker",
        &["conversation-attempt"],
        now,
        60_000,
        "claim-managed-same-file",
    )
    .unwrap();
    let claim = WorkerClaim::from_job_document(&job, "test-managed-write-worker").unwrap();
    start_attempt(
        &client,
        OWNER_ID,
        &attempt_id,
        &task_id,
        &claim,
        None,
        "start-managed-same-file",
    )
    .unwrap();

    let ws = dir.join("ws");
    let data_root = dir.join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data_root).unwrap();
    fs::write(ws.join("shared.txt"), "line alpha\nline beta\nline gamma\n").unwrap();

    let tools = Arc::new(
        ProductionToolPort::new(ws.clone(), OWNER_ID, task_id.clone(), None, None)
            .with_storage(Arc::clone(&client), conv_id)
            .with_managed_file_write(data_root, turn_id, claim),
    );

    let prepared_count = Arc::new(AtomicUsize::new(0));
    let prepared_count_hook = Arc::clone(&prepared_count);
    let publish: ToolEventPublisher = Arc::new(move |kind, _fields| {
        if kind == "project_file_write_prepared" {
            prepared_count_hook.fetch_add(1, Ordering::SeqCst);
        }
        let (tx, rx) = mpsc::channel();
        let _ = tx.send(true);
        Some(rx)
    });

    let barrier = Arc::new(Barrier::new(2));
    let cancel = CancelToken::new();

    let call1 = ToolCall {
        id: "edit-alpha".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "shared.txt",
            "old_text": "line alpha",
            "new_text": "line ALPHA"
        })
        .to_string(),
    };
    let call2 = ToolCall {
        id: "edit-gamma".into(),
        name: "edit_file".into(),
        arguments: json!({
            "path": "shared.txt",
            "old_text": "line gamma",
            "new_text": "line GAMMA"
        })
        .to_string(),
    };

    let t1 = {
        let tools = Arc::clone(&tools);
        let publish = Arc::clone(&publish);
        let barrier = Arc::clone(&barrier);
        let cancel = cancel.clone();
        thread::spawn(move || {
            barrier.wait();
            tools.run_with_live_events(
                &call1,
                1,
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                publish,
                &cancel,
            )
        })
    };
    let t2 = {
        let tools = Arc::clone(&tools);
        let publish = Arc::clone(&publish);
        let barrier = Arc::clone(&barrier);
        let cancel = cancel.clone();
        thread::spawn(move || {
            barrier.wait();
            tools.run_with_live_events(
                &call2,
                2,
                "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                publish,
                &cancel,
            )
        })
    };

    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();
    match r1 {
        ToolRun::Finished { is_error, output } => {
            assert!(!is_error, "first concurrent managed edit failed: {output}");
        }
        other => panic!("unexpected r1: {other:?}"),
    }
    match r2 {
        ToolRun::Finished { is_error, output } => {
            assert!(!is_error, "second concurrent managed edit failed: {output}");
        }
        other => panic!("unexpected r2: {other:?}"),
    }
    assert_eq!(
        prepared_count.load(Ordering::SeqCst),
        2,
        "both edits must commit through managed_file_write without preimage race fallback"
    );
    let final_body = fs::read_to_string(ws.join("shared.txt")).unwrap();
    assert_eq!(final_body, "line ALPHA\nline beta\nline GAMMA\n");

    drop(tools);
    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn load_and_sync_owner_memories_paginates_past_1000_records() {
    let dir = unique_test_dir("mem-paginate-1050");
    let db = IsolatedTofuDb::start_normal_durability(&dir.join("db"));
    let client = db.client();
    let now = now_unix_ms();

    let total = 1_050usize;
    for i in 0..total {
        let id = format!("mem-{i:04}");
        let payload = json!({
            "namespace": MEMORY_NAMESPACE,
            "key": id,
            "value": {
                "id": id,
                "owner_user_id": OWNER_ID,
                "scope": "global",
                "status": "active",
                "title": format!("Lesson {i:04}"),
                "body": format!("Paginated memory record number {i:04}"),
                "tags": ["pagination"],
                "created_at_ms": now,
                "updated_at_ms": now,
            },
            "expected_version": 0,
        });
        client
            .command(
                "record.put",
                payload.as_object(),
                Some(&format!("seed-mem-{i:04}")),
                None,
            )
            .unwrap();
    }

    let loaded = tofu_core_rs::engine::memory_index::load_and_sync_owner_memories(
        &client, None, None, OWNER_ID,
    )
    .expect("load_and_sync_owner_memories must paginate cleanly");
    assert_eq!(
        loaded.len(),
        total,
        "must load all {total} owner memories across record.list pages"
    );
    let ids: std::collections::HashSet<&str> = loaded
        .iter()
        .filter_map(|(_, v)| v.get("id").and_then(Value::as_str))
        .collect();
    assert!(ids.contains("mem-0000"));
    assert!(ids.contains("mem-0999"));
    assert!(ids.contains("mem-1000"));
    assert!(ids.contains("mem-1049"));

    drop(client);
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
