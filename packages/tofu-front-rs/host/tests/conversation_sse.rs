//! Integration tests for native Phase 1 conversation SSE ownership
//! (`/api/v4/conversation-events` and `/api/v4/conversations/{id}/events`).
//!
//! Uses deterministic in-memory `ConversationSyncStore` fakes over real TCP
//! loopback connections to verify wire headers, incremental streaming without
//! buffering, cursor & Last-Event-ID resume, lineage resets, auth/scope/owner
//! isolation, heartbeats, generation supersession, and immediate disconnect
//! cancellation.

use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::conversation_sse::{
    encode_cursor, stream_start_cursor, ChangesRequest, ConversationSse, ConversationSseConfig,
    ConversationSyncStore, ReplayPosition, SyncStorageError,
};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tofu_storage_client::Cancellation;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const EPOCH_A: &str = "0123456789abcdef";
const EPOCH_B: &str = "fedcba9876543210";

fn digest_for(seq: i64) -> String {
    format!("{seq:016x}")
}

fn change_event(conversation_id: &str, seq: i64, note_len: usize) -> Value {
    json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": "conversation.activity",
        "conversationId": conversation_id,
        "syncSeq": seq,
        "occurredAt": seq,
        "payload": {"note": "x".repeat(note_len)},
    })
}

fn c2_cursor(conversation_id: &str, user_id: i64, seq: i64, epoch: &str) -> String {
    encode_cursor(
        conversation_id,
        user_id,
        &ReplayPosition {
            sequence: seq,
            epoch: epoch.to_owned(),
            digest: if seq > 0 {
                digest_for(seq)
            } else {
                String::new()
            },
        },
    )
    .unwrap()
}

type OwnerScope = (i64, String);
type ConversationLog = (String, Vec<Value>);
type ScriptedReply = Result<Option<Value>, SyncStorageError>;
type BlockAfterHook = (String, i64, Arc<AtomicBool>, Arc<AtomicBool>);

/// Deterministic owner-scoped mock conversation store.
struct MockSyncStore {
    /// `(user_id, conversation_id)` -> `(epoch, ordered events)`.
    conversations: Mutex<HashMap<OwnerScope, ConversationLog>>,
    /// Optional scripted per-call overrides for `(user_id, conversation_id)`.
    scripts: Mutex<HashMap<OwnerScope, VecDeque<ScriptedReply>>>,
    /// Optional task events for `(task_id, sequence)` under `diagnosticPayload=full`.
    task_events: Mutex<HashMap<(String, i64), Value>>,
    /// Recorded requests for owner-isolation assertions.
    seen_requests: Mutex<Vec<ChangesRequest>>,
    /// Optional hook to block a read until its `Cancellation` is cancelled.
    block_after_seq: Mutex<Option<BlockAfterHook>>,
}

impl MockSyncStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            conversations: Mutex::new(HashMap::new()),
            scripts: Mutex::new(HashMap::new()),
            task_events: Mutex::new(HashMap::new()),
            seen_requests: Mutex::new(Vec::new()),
            block_after_seq: Mutex::new(None),
        })
    }

    fn seed(&self, user_id: i64, conv_id: &str, epoch: &str, events: Vec<Value>) {
        self.conversations
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned()), (epoch.to_owned(), events));
    }

    fn append(&self, user_id: i64, conv_id: &str, event: Value) {
        let mut map = self.conversations.lock().unwrap();
        let entry = map
            .entry((user_id, conv_id.to_owned()))
            .or_insert_with(|| (EPOCH_A.to_owned(), Vec::new()));
        entry.1.push(event);
    }

    fn push_script(
        &self,
        user_id: i64,
        conv_id: &str,
        outcomes: Vec<Result<Option<Value>, SyncStorageError>>,
    ) {
        self.scripts
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned()), outcomes.into());
    }

    fn seed_task_event(&self, task_id: &str, sequence: i64, frame: Value) {
        self.task_events
            .lock()
            .unwrap()
            .insert((task_id.to_owned(), sequence), frame);
    }

    fn requests(&self) -> Vec<ChangesRequest> {
        self.seen_requests.lock().unwrap().clone()
    }
}

impl ConversationSyncStore for MockSyncStore {
    fn changes(
        &self,
        request: &ChangesRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError> {
        self.seen_requests.lock().unwrap().push(request.clone());

        // Optional blocking hook for disconnect-cancellation verification.
        let blocker = self.block_after_seq.lock().unwrap().clone();
        if let Some((target_conv, target_after, entered, observed_cancel)) = blocker {
            if request.conversation_id == target_conv && request.after == target_after {
                entered.store(true, Ordering::SeqCst);
                let deadline = Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline {
                    if cancellation.is_some_and(Cancellation::is_cancelled) {
                        observed_cancel.store(true, Ordering::SeqCst);
                        return Err(SyncStorageError::new(
                            "database_unavailable",
                            "cancelled",
                            true,
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        if let Some(script) = self
            .scripts
            .lock()
            .unwrap()
            .get_mut(&(request.user_id, request.conversation_id.clone()))
        {
            if let Some(next) = script.pop_front() {
                return next;
            }
        }

        let map = self.conversations.lock().unwrap();
        let Some((epoch, all_events)) =
            map.get(&(request.user_id, request.conversation_id.clone()))
        else {
            return Ok(None);
        };
        let head = all_events
            .last()
            .and_then(|event| event.get("syncSeq"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let head_digest = if head > 0 {
            Value::String(digest_for(head))
        } else {
            Value::Null
        };
        if request.after > head {
            return Ok(Some(json!({
                "head": head,
                "events": [],
                "resetRequired": true,
                "resetReason": "cursor_invalid",
                "authorityEpoch": epoch,
                "headDigest": head_digest,
            })));
        }
        let matching: Vec<Value> = all_events
            .iter()
            .filter(|event| {
                event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0) > request.after
            })
            .cloned()
            .collect();
        let limit = usize::try_from(request.limit).unwrap_or(500);
        let has_more = matching.len() > limit;
        let page: Vec<Value> = matching.into_iter().take(limit).collect();
        let digests: Vec<Value> = page
            .iter()
            .map(|event| {
                let seq = event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0);
                Value::String(digest_for(seq))
            })
            .collect();
        let anchor_digest = if request.after > 0 {
            Value::String(digest_for(request.after))
        } else {
            Value::Null
        };
        Ok(Some(json!({
            "head": head,
            "events": page,
            "hasMore": has_more,
            "resetRequired": false,
            "authorityEpoch": epoch,
            "headDigest": head_digest,
            "changeDigests": digests,
            "anchorDigest": anchor_digest,
        })))
    }

    fn task_event(
        &self,
        task_id: &str,
        sequence: i64,
        _user_id: i64,
    ) -> Result<Option<Value>, SyncStorageError> {
        Ok(self
            .task_events
            .lock()
            .unwrap()
            .get(&(task_id.to_owned(), sequence))
            .cloned())
    }
}

struct MultiTokenValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for MultiTokenValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn make_context(key_id: &str, owner_user_id: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: key_id.to_owned(),
        name: key_id.to_owned(),
        scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner_user_id),
        account_user_id: String::new(),
        tenant_id: None,
    }
    .validate()
    .unwrap()
}

async fn dummy_upstream() -> (
    std::net::SocketAddr,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let hits = Arc::clone(&hits_clone);
            tokio::spawn(async move {
                hits.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 8\r\nConnection: close\r\n\r\nupstream",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (address, hits, handle)
}

async fn start_sse_host(
    upstream: std::net::SocketAddr,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
    store: Arc<dyn ConversationSyncStore>,
    heartbeat: Duration,
) -> (std::net::SocketAddr, Arc<ConversationSse>) {
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream}").parse().unwrap(),
        static_root: std::env::temp_dir().join("tofu-sse-nonexistent-static"),
        index_file: std::env::temp_dir().join("tofu-sse-nonexistent-index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MultiTokenValidator { tokens }),
        mode,
        false,
    ));
    let sse = ConversationSse::with_config(
        store,
        ConversationSseConfig {
            heartbeat_interval: heartbeat,
            watch_backoff: Duration::from_millis(20),
            server_boot_id: "test-boot-0001".to_owned(),
        },
    );
    let host = FrontHost::new(config)
        .unwrap()
        .with_auth(gate)
        .with_conversation_sse(Arc::clone(&sse));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (shutdown, receiver) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
        drop(shutdown);
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    (address, sse)
}

struct RawHttpReply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(pos) = raw.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&raw[..pos]).unwrap_or("0").trim();
        let size_hex = size_line.split(';').next().unwrap_or("0");
        let Ok(size) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        raw = &raw[pos + 2..];
        if size == 0 {
            break;
        }
        if raw.len() < size {
            out.extend_from_slice(raw);
            break;
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size..];
        if raw.starts_with(b"\r\n") {
            raw = &raw[2..];
        }
    }
    out
}

fn parse_http_head(raw: &[u8]) -> Option<(u16, BTreeMap<String, String>, usize)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some((status, headers, split + 4))
}

async fn send_full(
    address: std::net::SocketAddr,
    path_and_query: &str,
    extra_headers: &[(&str, &str)],
) -> RawHttpReply {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut req = format!("GET {path_and_query} HTTP/1.1\r\nHost: front\r\n");
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
        .await
        .expect("response did not finish in time")
        .unwrap();
    let (status, headers, body_start) = parse_http_head(&buf).expect("valid HTTP head");
    let raw_body = &buf[body_start..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    RawHttpReply {
        status,
        headers,
        body,
    }
}

async fn open_sse(
    address: std::net::SocketAddr,
    path_and_query: &str,
    extra_headers: &[(&str, &str)],
) -> (TcpStream, u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut req = format!("GET {path_and_query} HTTP/1.1\r\nHost: front\r\n");
    for (name, value) in extra_headers {
        req.push_str(&format!("{name}: {value}\r\n"));
    }
    req.push_str("Connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();

    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some((status, headers, body_start)) = parse_http_head(&buf) {
            return (stream, status, headers, buf[body_start..].to_vec());
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        let read = tokio::time::timeout(rem, stream.read(&mut chunk))
            .await
            .expect("timed out reading HTTP headers")
            .unwrap();
        assert!(read > 0, "EOF before HTTP headers");
        buf.extend_from_slice(&chunk[..read]);
    }
}

async fn read_until_contains(
    stream: &mut TcpStream,
    raw_body: &mut Vec<u8>,
    needle: &str,
    timeout: Duration,
) -> String {
    let deadline = Instant::now() + timeout;
    let mut chunk = [0u8; 4096];
    loop {
        let decoded = String::from_utf8_lossy(&decode_chunked(raw_body)).into_owned();
        if decoded.contains(needle) {
            return decoded;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for {needle:?}; got:\n{decoded}"
        );
        let read = tokio::time::timeout(rem, stream.read(&mut chunk))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got:\n{decoded}"))
            .unwrap();
        assert!(read > 0, "EOF before {needle:?}; got:\n{decoded}");
        raw_body.extend_from_slice(&chunk[..read]);
    }
}

#[derive(Debug, Clone)]
struct ParsedFrame {
    id: Option<String>,
    event: String,
    stream: Option<usize>,
    data: Value,
}

fn parse_sse_frames(text: &str, multiplexed: bool) -> Vec<ParsedFrame> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        if block.trim().is_empty() {
            continue;
        }
        let mut id = None;
        let mut event = String::new();
        let mut data_lines = Vec::new();
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("id: ") {
                id = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("event: ") {
                event = value.to_owned();
            } else if let Some(value) = line.strip_prefix("data: ") {
                data_lines.push(value);
            }
        }
        let (stream, json_text) = if multiplexed {
            let idx: usize = data_lines[0].parse().expect("stream index");
            (Some(idx), data_lines[1..].join("\n"))
        } else {
            (None, data_lines.join("\n"))
        };
        let data: Value = serde_json::from_str(&json_text).expect("valid JSON frame");
        out.push(ParsedFrame {
            id,
            event,
            stream,
            data,
        });
    }
    out
}

fn encode_query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn mux_path(streams: &Value, extra: &str) -> String {
    let encoded = encode_query_value(&serde_json::to_string(streams).unwrap());
    format!("/api/v4/conversation-events?streamClientId=page-a&streams={encoded}{extra}")
}

#[tokio::test]
async fn multiplexed_initial_sync_resume_error_isolation_and_headers() {
    let (upstream, hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(
        1,
        "alpha",
        EPOCH_A,
        vec![change_event("alpha", 1, 8), change_event("alpha", 2, 8)],
    );
    store.seed(1, "beta", EPOCH_A, vec![change_event("beta", 1, 8)]);

    // Script alpha to emit reset after initial page so the whole response terminates cleanly.
    store.push_script(
        1,
        "alpha",
        vec![
            // Probe (limit=1)
            Ok(Some(json!({
                "head": 2,
                "events": [change_event("alpha", 1, 8)],
                "hasMore": true,
                "authorityEpoch": EPOCH_A,
                "headDigest": digest_for(2),
                "changeDigests": [digest_for(1)],
            }))),
            // Page 1
            Ok(Some(json!({
                "head": 2,
                "events": [change_event("alpha", 1, 8), change_event("alpha", 2, 8)],
                "hasMore": false,
                "authorityEpoch": EPOCH_A,
                "headDigest": digest_for(2),
                "changeDigests": [digest_for(1), digest_for(2)],
            }))),
        ],
    );

    let (address, sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    // 1. Missing stream + malformed per-stream cursor close alone while healthy stream delivers!
    let streams = json!([
        {"conversationId": "missing-conv", "streamGeneration": 1},
        {"conversationId": "beta", "streamGeneration": 1, "after": "not-a-cursor"},
        {"conversationId": "alpha", "streamGeneration": 1},
    ]);
    let (mut tcp, status, headers, mut raw_body) = open_sse(
        address,
        &mux_path(&streams, "&diagnosticPayload=none"),
        &[("X-Request-ID", "mux-init-1")],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("content-type").map(String::as_str),
        Some("text/event-stream; charset=utf-8")
    );
    assert_eq!(
        headers.get("cache-control").map(String::as_str),
        Some("no-cache, no-transform")
    );
    assert_eq!(
        headers.get("x-accel-buffering").map(String::as_str),
        Some("no")
    );
    assert_eq!(
        headers.get("x-tofu-task-kind").map(String::as_str),
        Some("conversation-sync")
    );
    assert_eq!(
        headers.get("x-tofu-contract").map(String::as_str),
        Some("tofu.conversation-sync.multiplexed-events/v1")
    );
    assert_eq!(
        headers.get("x-request-id").map(String::as_str),
        Some("mux-init-1")
    );
    // Upstream was never hit — served natively from storage!
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // Wait for all three streams' frames to arrive incrementally without closing the response.
    let mut text = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":2",
        Duration::from_secs(2),
    )
    .await;
    if !text.contains("not_found") {
        text =
            read_until_contains(&mut tcp, &mut raw_body, "not_found", Duration::from_secs(2)).await;
    }
    if !text.contains("invalid_cursor") {
        text = read_until_contains(
            &mut tcp,
            &mut raw_body,
            "invalid_cursor",
            Duration::from_secs(2),
        )
        .await;
    }
    let frames = parse_sse_frames(&text, true);

    let stream0: Vec<&ParsedFrame> = frames.iter().filter(|f| f.stream == Some(0)).collect();
    assert_eq!(stream0.len(), 1);
    assert_eq!(stream0[0].event, "stream.closed");
    assert_eq!(stream0[0].id, None);
    assert_eq!(stream0[0].data["status"], 404);
    assert_eq!(stream0[0].data["code"], "not_found");

    let stream1: Vec<&ParsedFrame> = frames.iter().filter(|f| f.stream == Some(1)).collect();
    assert_eq!(stream1.len(), 1);
    assert_eq!(stream1[0].event, "stream.closed");
    assert_eq!(stream1[0].id, None);
    assert_eq!(stream1[0].data["status"], 400);
    assert_eq!(stream1[0].data["code"], "invalid_cursor");

    let stream2: Vec<&ParsedFrame> = frames.iter().filter(|f| f.stream == Some(2)).collect();
    let seqs: Vec<i64> = stream2
        .iter()
        .filter(|f| f.event == "conversation.activity")
        .map(|f| f.data["syncSeq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![1, 2]);
    assert_eq!(
        stream2[0].id.as_deref(),
        Some(c2_cursor("alpha", 1, 1, EPOCH_A).as_str())
    );
    assert_eq!(
        stream2[1].id.as_deref(),
        Some(c2_cursor("alpha", 1, 2, EPOCH_A).as_str())
    );

    drop(tcp);
    // Ensure stream2 disconnects promptly.
    let wait_start = Instant::now();
    while sse.broker().active_count() > 0 && wait_start.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(sse.broker().active_count(), 0);
    server.abort();
}

#[tokio::test]
async fn streaming_delivers_first_chunk_before_second_and_wakes_incrementally() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(1, "live", EPOCH_A, vec![change_event("live", 1, 4)]);

    let (address, sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    let streams = json!([{"conversationId": "live", "streamGeneration": 1}]);
    let started = Instant::now();
    let (mut tcp, status, _headers, mut raw_body) =
        open_sse(address, &mux_path(&streams, ""), &[]).await;
    assert_eq!(status, 200);

    // Event 1 must stream immediately (< 400ms), NOT buffered behind the 30s heartbeat or future events!
    let text1 = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":1",
        Duration::from_millis(500),
    )
    .await;
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "first SSE event was buffered"
    );
    assert!(!text1.contains("\"syncSeq\":2"));

    // Now append event 2 and wake the broker: event 2 must stream immediately on the same connection!
    store.append(1, "live", change_event("live", 2, 4));
    let wake_started = Instant::now();
    sse.broker().wake(1, "live", Some(2));
    let text2 = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":2",
        Duration::from_millis(500),
    )
    .await;
    assert!(
        wake_started.elapsed() < Duration::from_millis(500),
        "second SSE event was not delivered immediately after wake"
    );
    let frames = parse_sse_frames(&text2, true);
    let seqs: Vec<i64> = frames
        .iter()
        .filter(|f| f.event == "conversation.activity")
        .map(|f| f.data["syncSeq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![1, 2]);

    drop(tcp);
    server.abort();
}

#[tokio::test]
async fn single_endpoint_enforces_last_event_id_precedence_cursor_400_and_404() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(
        1,
        "conv-r",
        EPOCH_A,
        vec![
            change_event("conv-r", 1, 4),
            change_event("conv-r", 2, 4),
            change_event("conv-r", 3, 4),
        ],
    );

    let (address, _sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    // 1. Malformed cursor in ?after= or Last-Event-ID -> 400 JSON error envelope.
    let bad_query = send_full(
        address,
        "/api/v4/conversations/conv-r/events?after=totally-bogus",
        &[("X-Request-ID", "bad-cursor-1")],
    )
    .await;
    assert_eq!(bad_query.status, 400);
    assert_eq!(
        bad_query.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    let doc: Value = serde_json::from_slice(&bad_query.body).unwrap();
    assert_eq!(doc["ok"], false);
    assert_eq!(doc["request_id"], "bad-cursor-1");

    let bad_header = send_full(
        address,
        &format!(
            "/api/v4/conversations/conv-r/events?after={}",
            encode_query_value(&c2_cursor("conv-r", 1, 1, EPOCH_A))
        ),
        &[("Last-Event-ID", "not-a-valid-cursor")],
    )
    .await;
    assert_eq!(bad_header.status, 400);

    // 2. Missing conversation -> 404.
    let not_found = send_full(address, "/api/v4/conversations/does-not-exist/events", &[]).await;
    assert_eq!(not_found.status, 404);

    // 3. Last-Event-ID (seq 2) takes precedence over ?after= (seq 1) -> only seq 3 streams!
    let cursor_1 = c2_cursor("conv-r", 1, 1, EPOCH_A);
    let cursor_2 = c2_cursor("conv-r", 1, 2, EPOCH_A);
    let (mut tcp, status, headers, mut raw_body) = open_sse(
        address,
        &format!(
            "/api/v4/conversations/conv-r/events?after={}",
            encode_query_value(&cursor_1)
        ),
        &[("Last-Event-ID", &cursor_2)],
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(
        headers.get("x-tofu-contract").map(String::as_str),
        Some("tofu.conversation-sync.events/v1")
    );
    let text = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":3",
        Duration::from_secs(2),
    )
    .await;
    let frames = parse_sse_frames(&text, false);
    let seqs: Vec<i64> = frames
        .iter()
        .filter(|f| f.event == "conversation.activity")
        .map(|f| f.data["syncSeq"].as_i64().unwrap())
        .collect();
    assert_eq!(seqs, vec![3]);
    assert_eq!(
        frames[0].id.as_deref(),
        Some(c2_cursor("conv-r", 1, 3, EPOCH_A).as_str())
    );

    drop(tcp);
    server.abort();
}

#[tokio::test]
async fn auth_scope_401_403_and_strict_owner_isolation() {
    let (upstream, hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(
        7,
        "secret-conv",
        EPOCH_A,
        vec![change_event("secret-conv", 1, 4)],
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_usage_only".to_owned(),
        make_context("k-usage", 7, &["usage"]),
    );
    tokens.insert(
        "tofu_live_owner7".to_owned(),
        make_context("k-u7", 7, &["chat"]),
    );
    tokens.insert(
        "tofu_live_owner9".to_owned(),
        make_context("k-u9", 9, &["chat"]),
    );

    let (address, _sse) = start_sse_host(
        upstream,
        AuthMode::Private,
        tokens,
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    let streams = json!([{"conversationId": "secret-conv", "streamGeneration": 1}]);
    let path = mux_path(&streams, "");

    // 1. Missing credential -> 401.
    let r401 = send_full(address, &path, &[]).await;
    assert_eq!(r401.status, 401);
    assert_eq!(
        r401.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert!(store.requests().is_empty());

    // 2. Wrong scope (`usage` instead of `chat`) -> 403.
    let r403 = send_full(
        address,
        &path,
        &[("Authorization", "Bearer tofu_live_usage_only")],
    )
    .await;
    assert_eq!(r403.status, 403);
    assert!(store.requests().is_empty());

    // 3. Owner 9 cannot read owner 7's conversation (404 on single, stream.closed 404 on mux).
    let wrong_owner_single = send_full(
        address,
        "/api/v4/conversations/secret-conv/events",
        &[("Authorization", "Bearer tofu_live_owner9")],
    )
    .await;
    assert_eq!(wrong_owner_single.status, 404);

    // Owner 9 presenting owner 7's cursor fails closed as 400 invalid_cursor!
    let owner7_cursor = c2_cursor("secret-conv", 7, 1, EPOCH_A);
    let stolen_cursor = send_full(
        address,
        &format!(
            "/api/v4/conversations/secret-conv/events?after={}",
            encode_query_value(&owner7_cursor)
        ),
        &[("Authorization", "Bearer tofu_live_owner9")],
    )
    .await;
    assert_eq!(stolen_cursor.status, 400);

    // 4. Owner 7 with `chat` scope succeeds and queries storage strictly with user_id = 7!
    let (mut tcp, status, _headers, mut raw_body) = open_sse(
        address,
        &path,
        &[("Authorization", "Bearer tofu_live_owner7")],
    )
    .await;
    assert_eq!(status, 200);
    let text = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":1",
        Duration::from_secs(2),
    )
    .await;
    let frames = parse_sse_frames(&text, true);
    assert_eq!(frames[0].id.as_deref(), Some(owner7_cursor.as_str()));
    assert!(store
        .requests()
        .iter()
        .any(|r| r.user_id == 7 && r.conversation_id == "secret-conv"));
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    drop(tcp);
    server.abort();
}

#[tokio::test]
async fn heartbeat_degraded_wedge_recovery_and_generation_supersession() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(1, "idle-conv", EPOCH_A, vec![]);

    // Script: probe succeeds (empty), first steady-state read hits transient database_timeout
    // (emits degraded heartbeat!), second steady-state read succeeds (idle -> normal heartbeat!).
    store.push_script(
        1,
        "idle-conv",
        vec![
            Ok(Some(json!({
                "head": 0,
                "events": [],
                "hasMore": false,
                "authorityEpoch": EPOCH_A,
                "headDigest": null,
                "changeDigests": [],
            }))),
            Err(SyncStorageError::new(
                "database_timeout",
                "storage busy",
                false,
            )),
            Ok(Some(json!({
                "head": 0,
                "events": [],
                "hasMore": false,
                "authorityEpoch": EPOCH_A,
                "headDigest": null,
                "changeDigests": [],
            }))),
        ],
    );

    let (address, _sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_millis(40),
    )
    .await;

    // 1. Degraded heartbeat followed by healthy heartbeat on recovery.
    let streams_g1 = json!([{"conversationId": "idle-conv", "streamGeneration": 2}]);
    let (mut tcp1, status1, _headers, mut body1) =
        open_sse(address, &mux_path(&streams_g1, ""), &[]).await;
    assert_eq!(status1, 200);
    let text = read_until_contains(
        &mut tcp1,
        &mut body1,
        "\"degraded\":false",
        Duration::from_secs(3),
    )
    .await;
    let frames = parse_sse_frames(&text, true);
    assert!(
        frames
            .iter()
            .any(|f| f.event == "sync.heartbeat" && f.data["degraded"] == true),
        "expected degraded heartbeat: {frames:?}"
    );
    let healthy = frames
        .iter()
        .find(|f| f.event == "sync.heartbeat" && f.data["degraded"] == false)
        .expect("expected healthy heartbeat");
    assert_eq!(
        healthy.id.as_deref(),
        Some(stream_start_cursor("idle-conv", 1).as_str())
    );
    assert_eq!(healthy.data["serverBootId"], "test-boot-0001");

    // 2. Stale generation (1 < 2) closes immediately with 204 stale_generation!
    let streams_stale = json!([{"conversationId": "idle-conv", "streamGeneration": 1}]);
    let stale_reply = send_full(address, &mux_path(&streams_stale, ""), &[]).await;
    assert_eq!(stale_reply.status, 200);
    let stale_frames = parse_sse_frames(&String::from_utf8_lossy(&stale_reply.body), true);
    assert_eq!(stale_frames.len(), 1);
    assert_eq!(stale_frames[0].event, "stream.closed");
    assert_eq!(stale_frames[0].data["status"], 204);
    assert_eq!(stale_frames[0].data["code"], "stale_generation");

    // 3. Newer generation (3 > 2) supersedes active generation 2 stream!
    let streams_g3 = json!([{"conversationId": "idle-conv", "streamGeneration": 3}]);
    let (tcp3, status3, _, _) = open_sse(address, &mux_path(&streams_g3, ""), &[]).await;
    assert_eq!(status3, 200);
    let closed_text =
        read_until_contains(&mut tcp1, &mut body1, "superseded", Duration::from_secs(2)).await;
    let closed_frames = parse_sse_frames(&closed_text, true);
    let last = closed_frames.last().unwrap();
    assert_eq!(last.event, "stream.closed");
    assert_eq!(last.data["status"], 204);
    assert_eq!(last.data["code"], "superseded");

    drop(tcp1);
    drop(tcp3);
    server.abort();
}

#[tokio::test]
async fn client_disconnect_immediately_releases_subscription_and_cancels_inflight_storage_read() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    store.seed(
        1,
        "cancel-conv",
        EPOCH_A,
        vec![change_event("cancel-conv", 1, 4)],
    );

    let entered = Arc::new(AtomicBool::new(false));
    let observed_cancel = Arc::new(AtomicBool::new(false));

    let (address, sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    let streams = json!([{"conversationId": "cancel-conv", "streamGeneration": 1}]);
    let (mut tcp, status, _headers, mut raw_body) =
        open_sse(address, &mux_path(&streams, ""), &[]).await;
    assert_eq!(status, 200);
    let _ = read_until_contains(
        &mut tcp,
        &mut raw_body,
        "\"syncSeq\":1",
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(sse.broker().active_count(), 1);

    // Arm the blocking hook for the next read (after seq 1) and wake the broker so a
    // spawn_blocking read is actively in-flight holding the Cancellation handle.
    *store.block_after_seq.lock().unwrap() = Some((
        "cancel-conv".to_owned(),
        1,
        Arc::clone(&entered),
        Arc::clone(&observed_cancel),
    ));
    sse.broker().wake(1, "cancel-conv", Some(2));
    let wait_enter = Instant::now();
    while !entered.load(Ordering::SeqCst) && wait_enter.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        entered.load(Ordering::SeqCst),
        "in-flight read did not start"
    );

    // Drop the client TCP stream: FrontHost must cancel both the subscription AND
    // the in-flight storage Cancellation immediately (well under 1s, not waiting 5s/30s)!
    let drop_started = Instant::now();
    drop(tcp);
    while (!observed_cancel.load(Ordering::SeqCst) || sse.broker().active_count() > 0)
        && drop_started.elapsed() < Duration::from_secs(2)
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert!(
        observed_cancel.load(Ordering::SeqCst),
        "in-flight storage Cancellation was not cancelled on client disconnect"
    );
    assert_eq!(
        sse.broker().active_count(),
        0,
        "subscription leaked after client disconnect"
    );
    assert!(
        drop_started.elapsed() < Duration::from_secs(2),
        "disconnect cleanup took too long: {:?}",
        drop_started.elapsed()
    );

    server.abort();
}

#[tokio::test]
async fn catch_up_budget_lineage_resets_and_diagnostic_evidence_filtering() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    // Backlog exceeding 65_536 bytes.
    store.seed(
        1,
        "budget-conv",
        EPOCH_A,
        vec![
            change_event("budget-conv", 1, 40_000),
            change_event("budget-conv", 2, 40_000),
        ],
    );
    // Attempt event with eventRef + provider replay fields.
    store.seed_task_event(
        "task-99",
        5,
        json!({"type": "messages_snapshot", "bytes": 123}),
    );
    store.seed(
        1,
        "diag-conv",
        EPOCH_A,
        vec![json!({
            "contract": "tofu.conversation-sync.event/v1",
            "type": "attempt.event",
            "conversationId": "diag-conv",
            "syncSeq": 1,
            "occurredAt": 1,
            "payload": {
                "event": {
                    "type": "delta",
                    "payload": {
                        "eventRef": {"taskId": "task-99", "sequence": 5},
                        "projection": {
                            "toolRounds": [{"id": "t1", "_responsesItems": [1]}],
                            "segments": [{"type": "thinking", "text": "t", "signature": "s"}]
                        }
                    }
                }
            }
        })],
    );

    let (address, _sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    // 1. Catch-up budget without cursorSource=snapshot triggers sync.reset_required replay_exceeds_window.
    let budget_streams = json!([
        {"conversationId": "budget-conv", "streamGeneration": 1, "windowBytes": 65536}
    ]);
    let reply = send_full(address, &mux_path(&budget_streams, ""), &[]).await;
    assert_eq!(reply.status, 200);
    let frames = parse_sse_frames(&String::from_utf8_lossy(&reply.body), true);
    assert_eq!(frames[0].event, "sync.reset_required");
    assert_eq!(frames[0].data["reason"], "replay_exceeds_window");
    assert_eq!(frames[1].event, "stream.closed");

    // 2. Lineage mismatch (anchorDigest != cursor.digest) triggers sync.reset_required cursor_invalid.
    let stale_cursor = encode_cursor(
        "diag-conv",
        1,
        &ReplayPosition {
            sequence: 1,
            epoch: EPOCH_B.to_owned(),
            digest: "aaaaaaaaaaaaaaaa".to_owned(),
        },
    )
    .unwrap();
    let lineage_streams = json!([
        {"conversationId": "diag-conv", "streamGeneration": 1, "after": stale_cursor}
    ]);
    let lineage_reply = send_full(address, &mux_path(&lineage_streams, ""), &[]).await;
    let lineage_frames = parse_sse_frames(&String::from_utf8_lossy(&lineage_reply.body), true);
    assert_eq!(lineage_frames[0].event, "sync.reset_required");
    assert_eq!(lineage_frames[0].data["reason"], "cursor_invalid");

    // 3. diagnosticPayload=none & providerReplayPayload=none strip both bodies;
    //    default full resolves eventRef from task_event!
    let (mut tcp_none, _, _, mut body_none) = open_sse(
        address,
        &mux_path(
            &json!([{"conversationId": "diag-conv", "streamGeneration": 2}]),
            "&diagnosticPayload=none&providerReplayPayload=none",
        ),
        &[],
    )
    .await;
    let text_none = read_until_contains(
        &mut tcp_none,
        &mut body_none,
        "\"syncSeq\":1",
        Duration::from_secs(2),
    )
    .await;
    let f_none = &parse_sse_frames(&text_none, true)[0].data["payload"]["event"]["payload"];
    assert!(f_none.get("event").is_none());
    assert!(f_none.get("eventRef").is_none());
    assert_eq!(f_none["projection"]["toolRounds"][0], json!({"id": "t1"}));
    assert_eq!(
        f_none["projection"]["segments"][0],
        json!({"type": "thinking", "text": "t"})
    );
    drop(tcp_none);

    let (mut tcp_full, _, _, mut body_full) = open_sse(
        address,
        &mux_path(
            &json!([{"conversationId": "diag-conv", "streamGeneration": 3}]),
            "",
        ),
        &[],
    )
    .await;
    let text_full = read_until_contains(
        &mut tcp_full,
        &mut body_full,
        "messages_snapshot",
        Duration::from_secs(2),
    )
    .await;
    let f_full = &parse_sse_frames(&text_full, true)[0].data["payload"]["event"]["payload"];
    assert_eq!(f_full["event"]["type"], "messages_snapshot");
    assert!(f_full.get("eventRef").is_none());
    drop(tcp_full);

    server.abort();
}

#[tokio::test]
async fn malformed_multiplexed_requests_return_400_without_touching_storage() {
    let (upstream, _hits, server) = dummy_upstream().await;
    let store = MockSyncStore::new();
    let (address, _sse) = start_sse_host(
        upstream,
        AuthMode::Open,
        HashMap::new(),
        store.clone(),
        Duration::from_secs(30),
    )
    .await;

    for query in [
        "/api/v4/conversation-events",
        "/api/v4/conversation-events?streamClientId=page-a&streams=not-json",
        "/api/v4/conversation-events?streamClientId=page-a&streams=%5B%5D",
        "/api/v4/conversation-events?streamClientId=&streams=%5B%7B%22conversationId%22%3A%22a%22%2C%22streamGeneration%22%3A1%7D%5D",
    ] {
        let reply = send_full(address, query, &[("X-Request-ID", "bad-mux")]).await;
        assert_eq!(reply.status, 400, "expected 400 for {query}");
        assert_eq!(
            reply.headers.get("cache-control").map(String::as_str),
            Some("no-store")
        );
        let doc: Value = serde_json::from_slice(&reply.body).unwrap();
        assert_eq!(doc["ok"], false);
        assert_eq!(doc["request_id"], "bad-mux");
    }
    assert!(store.requests().is_empty());

    server.abort();
}
