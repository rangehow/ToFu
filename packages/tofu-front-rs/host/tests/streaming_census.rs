//! Behavioral streaming census over the production front door.
//!
//! These tests do not inspect source text. They compose a real
//! `FrontHost` + `AuthGate` server (the same attachments production uses:
//! native routes, the conversation-SSE owner, the `/api/push` door and the
//! browser bridge) on an ephemeral loopback port and assert observable
//! transport behavior with raw sockets:
//!
//! - conversation SSE routes refuse unauthenticated requests with 401
//!   before any streaming starts;
//! - the multiplexed route requires its documented query contract
//!   (`streamClientId` + `streams`, see `conversation_sse.rs`): a fully
//!   scoped request without them is a typed 400, never a hang;
//! - with a valid credential both conversation SSE routes answer
//!   `200 text/event-stream`, deliver a first frame promptly, and a
//!   mid-stream disconnect leaves the server healthy (subscriptions drain
//!   and a normal request still succeeds);
//! - task event routes answer a typed 404 quickly for an unknown task
//!   (the handlers resolve the owned task record before streaming), and
//!   never 401 for a fully scoped credential;
//! - the WebSocket doors refuse anonymous/incorrect credentials with 401
//!   and upgrade a credential the gate accepts to `101 Switching
//!   Protocols`.
//!
//! Storage-backed owners sit behind their existing port traits
//! (`ApiStoragePort`, `ConversationSyncStore`, `BridgePort`), exactly as
//! the `conversation_sse` and wave suites do; the transport, gate and
//! handler under test are the production ones.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::conversation_sse::{
    ChangesRequest, ConversationSse, ConversationSseConfig, ConversationSyncStore, SyncStorageError,
};
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tofu_storage_client::Cancellation;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const FULL_TOKEN: &str = "census-full";
const BRIDGE_TOKEN: &str = "census-bridge";
const CONVERSATION_ID: &str = "census-conv";
const EPOCH: &str = "0123456789abcdef";
/// Bound for any single header/first-frame wait. A hang surfaces as a
/// timeout failure naming what never arrived, not as a stalled suite.
const IO_TIMEOUT: Duration = Duration::from_secs(5);

// ── Storage doubles behind the production port traits ─────────────────

/// Null-returning native store: every storage query reads as "absent",
/// which is the fresh-authority state the task handlers must refuse with
/// a typed 404 rather than stream or hang.
struct PermissiveStore;

impl ApiStoragePort for PermissiveStore {
    fn query(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }

    fn command(
        &self,
        _operation: &str,
        _payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        Ok(Value::Null)
    }
}

fn digest_for(seq: i64) -> String {
    format!("{seq:016x}")
}

fn change_event(conversation_id: &str, seq: i64) -> Value {
    json!({
        "contract": "tofu.conversation-sync.event/v1",
        "type": "conversation.activity",
        "conversationId": conversation_id,
        "syncSeq": seq,
        "occurredAt": seq,
        "payload": {"note": "census"},
    })
}

/// Owner-scoped in-memory conversation log behind the production
/// `ConversationSyncStore` port. Unknown `(owner, conversation)` pairs
/// read as `Ok(None)` — the exact signal the single-conversation SSE
/// handler turns into a pre-stream 404.
struct CensusSyncStore {
    conversations: Mutex<HashMap<(i64, String), Vec<Value>>>,
}

impl CensusSyncStore {
    fn seeded() -> Arc<Self> {
        let mut conversations = HashMap::new();
        conversations.insert(
            (1, CONVERSATION_ID.to_owned()),
            vec![
                change_event(CONVERSATION_ID, 1),
                change_event(CONVERSATION_ID, 2),
            ],
        );
        Arc::new(Self {
            conversations: Mutex::new(conversations),
        })
    }
}

impl ConversationSyncStore for CensusSyncStore {
    fn changes(
        &self,
        request: &ChangesRequest,
        _cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError> {
        let map = self.conversations.lock().unwrap();
        let Some(all_events) = map.get(&(request.user_id, request.conversation_id.clone())) else {
            return Ok(None);
        };
        let head = all_events
            .last()
            .and_then(|event| event.get("syncSeq"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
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
                Value::String(digest_for(
                    event.get("syncSeq").and_then(Value::as_i64).unwrap_or(0),
                ))
            })
            .collect();
        Ok(Some(json!({
            "head": head,
            "events": page,
            "hasMore": has_more,
            "resetRequired": false,
            "authorityEpoch": EPOCH,
            "headDigest": digest_for(head),
            "changeDigests": digests,
            "anchorDigest": Value::Null,
        })))
    }
}

/// Browser bridge double: no extension is connected, so status is empty
/// and poll claims no commands. Only the upgrade admission is asserted;
/// no frame is ever exchanged in these tests.
struct CensusBridge;

impl tofu_browser::bridge::BridgePort for CensusBridge {
    fn poll(&self, _owner: u64, _body: &Value) -> Result<Value, tofu_browser::bridge::PollError> {
        Ok(json!({"commands": []}))
    }

    fn status(&self, _owner: u64) -> Result<Value, tofu_browser::bridge::PollError> {
        Ok(json!({"clients": [], "pendingCommands": 0}))
    }
}

// ── Auth harness (mirrors authz_census) ───────────────────────────────

struct MapValidator {
    tokens: HashMap<String, AuthContext>,
}

impl CredentialValidator for MapValidator {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        Ok(self.tokens.get(token).cloned())
    }
}

fn principal(scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: "census-key".to_owned(),
        name: "census".to_owned(),
        scopes: scopes.iter().map(|scope| (*scope).to_owned()).collect(),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(1),
        account_user_id: "1".to_owned(),
        tenant_id: Some("default".to_owned()),
    }
}

struct TempRoot(PathBuf);

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_root(tag: &str) -> TempRoot {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "tofu-streaming-census-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("project")).unwrap();
    TempRoot(dir)
}

struct CensusServer {
    address: SocketAddr,
    _root: TempRoot,
    sse: Arc<ConversationSse>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for CensusServer {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
    }
}

async fn start_census_server(tag: &str) -> CensusServer {
    let root = temp_root(tag);
    let routes = NativeRoutes::with_store(Arc::new(PermissiveStore))
        .with_data_dir(root.0.join("data"))
        .with_logs_dir(root.0.join("logs"))
        .with_uploads_dir(root.0.join("uploads"))
        .with_project_root(root.0.join("project"))
        .with_browser_bridge(Arc::new(CensusBridge));
    let mut tokens = HashMap::new();
    // `admin` implicitly grants every route scope (`chat`, `tasks`, ...).
    tokens.insert(FULL_TOKEN.to_owned(), principal(&["admin"]));
    tokens.insert(BRIDGE_TOKEN.to_owned(), principal(&["agents:bridge"]));
    let gate = Arc::new(AuthGate::with_policy(
        Arc::new(MapValidator { tokens }),
        AuthMode::MultiUser,
        false,
    ));
    let sse = ConversationSse::with_config(
        CensusSyncStore::seeded(),
        ConversationSseConfig {
            heartbeat_interval: Duration::from_secs(30),
            watch_backoff: Duration::from_millis(20),
            server_boot_id: "streaming-census-boot".to_owned(),
        },
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let host = FrontHost::new(Config {
        listen: address,
        static_root: root.0.join("static"),
        index_file: root.0.join("index.html"),
    })
    .unwrap()
    .with_auth(gate)
    .with_native_routes(routes)
    .with_native_push(Arc::new(PushHub::new()))
    .with_conversation_sse(Arc::clone(&sse));
    let (shutdown, receiver) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = serve(listener, host, receiver).await;
    });
    CensusServer {
        address,
        _root: root,
        sse,
        shutdown: Some(shutdown),
    }
}

// ── Raw-socket helpers ────────────────────────────────────────────────

struct CompleteReply {
    status: u16,
    headers: BTreeMap<String, String>,
    body: String,
}

fn parse_http_head(raw: &[u8]) -> Option<(u16, BTreeMap<String, String>, usize)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.lines();
    let status: u16 = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    Some((status, headers, split + 4))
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

fn get_request(
    address: SocketAddr,
    path: &str,
    auth: Option<&str>,
    extra: &[(&str, &str)],
) -> String {
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n");
    if let Some(token) = auth {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    request
}

/// Send one GET and read the complete response (head + body) under a
/// bounded timeout. A handler that hangs without answering yields
/// whatever bytes arrived (status 0), failing the caller's exact-status
/// assertion instead of stalling the suite.
async fn get_complete(
    address: SocketAddr,
    path: &str,
    auth: Option<&str>,
    extra: &[(&str, &str)],
) -> CompleteReply {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = get_request(address, path, auth, extra);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match tokio::time::timeout(IO_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
            Ok(Ok(count)) => buffer.extend_from_slice(&chunk[..count]),
        }
    }
    let Some((status, headers, body_start)) = parse_http_head(&buffer) else {
        return CompleteReply {
            status: 0,
            headers: BTreeMap::new(),
            body: String::from_utf8_lossy(&buffer).into_owned(),
        };
    };
    let raw_body = &buffer[body_start..];
    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    CompleteReply {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// Send one GET and read only the response head under a bounded timeout,
/// keeping any already-arrived body bytes as the stream's leftover.
async fn open_stream(
    address: SocketAddr,
    path: &str,
    auth: Option<&str>,
    extra: &[(&str, &str)],
) -> (TcpStream, u16, BTreeMap<String, String>, Vec<u8>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = get_request(address, path, auth, extra);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some((status, headers, body_start)) = parse_http_head(&buffer) {
            return (stream, status, headers, buffer[body_start..].to_vec());
        }
        let read = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut chunk))
            .await
            .expect("timed out waiting for response headers")
            .unwrap();
        assert!(read > 0, "EOF before response headers");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// Read chunked stream bytes until `needle` appears in the decoded body,
/// respecting `timeout`. Waits on observed bytes, never on a fixed sleep.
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
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for {needle:?}; got:\n{decoded}"
        );
        let read = tokio::time::timeout(remaining, stream.read(&mut chunk))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got:\n{decoded}"))
            .unwrap();
        assert!(read > 0, "EOF before {needle:?}; got:\n{decoded}");
        raw_body.extend_from_slice(&chunk[..read]);
    }
}

/// Wait until the server reports no active conversation subscriptions —
/// the observable half of "disconnect was processed", polled on state
/// rather than synchronized by elapsed time.
async fn wait_for_no_active_subscriptions(sse: &ConversationSse) {
    let deadline = Instant::now() + IO_TIMEOUT;
    while sse.broker().active_count() > 0 {
        assert!(
            Instant::now() < deadline,
            "conversation subscription leaked after disconnect"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn assert_boot_healthy(address: SocketAddr) {
    let reply = get_complete(address, "/api/v4/boot", Some(FULL_TOKEN), &[]).await;
    assert_eq!(reply.status, 200, "boot after streaming: {}", reply.body);
    assert!(
        reply.body.contains("\"ok\":true"),
        "boot body did not report ok: {}",
        reply.body
    );
}

fn encode_query_value(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn multiplexed_path() -> String {
    let streams = json!([{"conversationId": CONVERSATION_ID, "streamGeneration": 1}]);
    let encoded = encode_query_value(&serde_json::to_string(&streams).unwrap());
    format!("/api/v4/conversation-events?streamClientId=census-page&streams={encoded}")
}

fn is_event_stream(reply: &CompleteReply) -> bool {
    reply
        .headers
        .get("content-type")
        .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
}

// ── Conversation SSE admission ────────────────────────────────────────

#[tokio::test]
async fn unauthenticated_conversation_sse_requests_are_401_before_any_streaming() {
    let server = start_census_server("sse-anon").await;

    let mux = get_complete(server.address, &multiplexed_path(), None, &[]).await;
    assert_eq!(mux.status, 401, "multiplexed anon: {}", mux.body);
    assert!(!is_event_stream(&mux));

    let single = get_complete(
        server.address,
        &format!("/api/v4/conversations/{CONVERSATION_ID}/events"),
        None,
        &[],
    )
    .await;
    assert_eq!(single.status, 401, "single anon: {}", single.body);
    assert!(!is_event_stream(&single));

    // A credential the gate cannot validate is also refused at the door,
    // before the handler can open a stream.
    let bogus = get_complete(
        server.address,
        &format!("/api/v4/conversations/{CONVERSATION_ID}/events"),
        Some("census-bogus"),
        &[],
    )
    .await;
    assert_eq!(bogus.status, 401, "single bogus token: {}", bogus.body);
    assert!(!is_event_stream(&bogus));
    assert_eq!(server.sse.broker().active_count(), 0);
}

#[tokio::test]
async fn multiplexed_conversation_events_without_query_contract_is_typed_400() {
    let server = start_census_server("sse-mux-400").await;

    // The handler contract (`conversation_sse.rs`) requires exactly one
    // `streams` subscription list and a valid `streamClientId`; omitting
    // them is a typed 400 for a fully scoped credential, not a stream.
    let bare = get_complete(
        server.address,
        "/api/v4/conversation-events",
        Some(FULL_TOKEN),
        &[],
    )
    .await;
    assert_eq!(bare.status, 400, "bare mux: {}", bare.body);
    assert!(!is_event_stream(&bare));

    let no_client = get_complete(
        server.address,
        "/api/v4/conversation-events?streams=%5B%7B%22conversationId%22%3A%22x%22%2C%22streamGeneration%22%3A1%7D%5D",
        Some(FULL_TOKEN),
        &[],
    )
    .await;
    assert_eq!(
        no_client.status, 400,
        "mux without client id: {}",
        no_client.body
    );
    assert!(!is_event_stream(&no_client));
}

#[tokio::test]
async fn multiplexed_conversation_events_streams_first_frame_and_disconnect_is_clean() {
    let server = start_census_server("sse-mux").await;

    let (mut stream, status, headers, mut raw_body) =
        open_stream(server.address, &multiplexed_path(), Some(FULL_TOKEN), &[]).await;
    assert_eq!(status, 200);
    assert!(
        headers
            .get("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream")),
        "expected event-stream, got {headers:?}"
    );
    assert_eq!(
        headers.get("x-tofu-contract").map(String::as_str),
        Some("tofu.conversation-sync.multiplexed-events/v1")
    );

    // First frame arrives promptly on the open connection (observed bytes).
    let _ = read_until_contains(&mut stream, &mut raw_body, "\"syncSeq\":1", IO_TIMEOUT).await;

    // Drop mid-stream: the subscription must drain and the front door
    // must keep answering ordinary requests.
    drop(stream);
    wait_for_no_active_subscriptions(&server.sse).await;
    assert_boot_healthy(server.address).await;
}

#[tokio::test]
async fn single_conversation_events_unknown_is_404_and_known_streams_until_disconnect() {
    let server = start_census_server("sse-single").await;

    // The handler probes the owned conversation before sending headers;
    // an unknown conversation is therefore a complete typed 404.
    let missing = get_complete(
        server.address,
        "/api/v4/conversations/census-missing/events",
        Some(FULL_TOKEN),
        &[],
    )
    .await;
    assert_eq!(
        missing.status, 404,
        "unknown conversation: {}",
        missing.body
    );
    assert!(!is_event_stream(&missing));

    let (mut stream, status, headers, mut raw_body) = open_stream(
        server.address,
        &format!("/api/v4/conversations/{CONVERSATION_ID}/events"),
        Some(FULL_TOKEN),
        &[],
    )
    .await;
    assert_eq!(status, 200);
    assert!(
        headers
            .get("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream")),
        "expected event-stream, got {headers:?}"
    );
    assert_eq!(
        headers.get("x-tofu-contract").map(String::as_str),
        Some("tofu.conversation-sync.events/v1")
    );

    let _ = read_until_contains(&mut stream, &mut raw_body, "\"syncSeq\":1", IO_TIMEOUT).await;

    drop(stream);
    wait_for_no_active_subscriptions(&server.sse).await;
    assert_boot_healthy(server.address).await;
}

// ── Task streaming routes ─────────────────────────────────────────────

#[tokio::test]
async fn task_event_routes_unknown_task_is_typed_404_never_401_for_scoped_or_hang() {
    let server = start_census_server("tasks").await;

    // Actual contract (tasks.rs handlers): both routes resolve the owned
    // task record before any streaming. An unknown task is a complete
    // typed 404 — headers arrive promptly, no SSE body is opened.
    for path in [
        "/api/v4/tasks/census-missing-task/events",
        "/api/v4/tasks/census-missing-task/stream",
    ] {
        let anon = get_complete(server.address, path, None, &[]).await;
        assert_eq!(anon.status, 401, "anon {path}: {}", anon.body);

        let scoped = get_complete(server.address, path, Some(FULL_TOKEN), &[]).await;
        assert_eq!(
            scoped.status, 404,
            "scoped unknown task {path}: {}",
            scoped.body
        );
        assert!(
            !is_event_stream(&scoped),
            "unknown task must not open a stream: {path}"
        );
    }
    assert_boot_healthy(server.address).await;
}

// ── WebSocket doors ───────────────────────────────────────────────────

fn websocket_handshake(address: SocketAddr, path: &str, extra_headers: &str) -> String {
    format!(
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{extra_headers}\r\n"
    )
}

async fn handshake(
    address: SocketAddr,
    path: &str,
    extra_headers: &str,
) -> (u16, BTreeMap<String, String>) {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = websocket_handshake(address, path, extra_headers);
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some((status, headers, _)) = parse_http_head(&buffer) {
            return (status, headers);
        }
        let read = tokio::time::timeout(IO_TIMEOUT, stream.read(&mut chunk))
            .await
            .expect("timed out waiting for websocket handshake response")
            .unwrap();
        assert!(read > 0, "EOF before websocket handshake response");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

#[tokio::test]
async fn push_websocket_rejects_anonymous_and_upgrades_authenticated() {
    let server = start_census_server("push").await;

    let (status, _) = handshake(server.address, "/api/push", "").await;
    assert_eq!(status, 401, "anonymous push upgrade must be refused");

    let origin = format!("Origin: http://{}\r\n", server.address);
    let (status, headers) = handshake(
        server.address,
        "/api/push",
        &format!(
            "{origin}Authorization: Bearer {FULL_TOKEN}\r\nSec-WebSocket-Protocol: tofu.push.v1\r\n"
        ),
    )
    .await;
    assert_eq!(
        status, 101,
        "authenticated push upgrade headers: {headers:?}"
    );
    assert_eq!(
        headers.get("upgrade").map(String::as_str),
        Some("websocket")
    );
    assert!(
        headers
            .get("sec-websocket-accept")
            .is_some_and(|v| !v.is_empty()),
        "101 must carry sec-websocket-accept: {headers:?}"
    );

    assert_boot_healthy(server.address).await;
}

#[tokio::test]
async fn browser_websocket_rejects_missing_and_wrong_bridge_secret() {
    let server = start_census_server("browser-ws").await;

    // No secret and no subprotocol offer: refused before any upgrade.
    let (status, _) = handshake(server.address, "/api/browser/ws", "").await;
    assert_eq!(status, 401, "browser ws without bridge secret must be 401");

    let (status, _) = handshake(
        server.address,
        "/api/browser/ws",
        "X-Bridge-Secret: census-wrong-secret\r\n",
    )
    .await;
    assert_eq!(
        status, 401,
        "browser ws with wrong bridge secret must be 401"
    );

    // Positive control: the bridge-scoped credential upgrades, proving
    // the 401s above are the secret check and not a dead door.
    let (status, headers) = handshake(
        server.address,
        "/api/browser/ws",
        &format!("X-Bridge-Secret: {BRIDGE_TOKEN}\r\n"),
    )
    .await;
    assert_eq!(status, 101, "browser ws valid secret headers: {headers:?}");
    assert_eq!(
        headers.get("upgrade").map(String::as_str),
        Some("websocket")
    );

    assert_boot_healthy(server.address).await;
}

#[tokio::test]
async fn desktop_websocket_rejects_missing_and_wrong_bridge_secret() {
    let server = start_census_server("desktop-ws").await;

    // No secret and no subprotocol offer: refused before any upgrade.
    let (status, _) = handshake(server.address, "/api/desktop/ws", "").await;
    assert_eq!(status, 401, "desktop ws without bridge secret must be 401");

    let (status, _) = handshake(
        server.address,
        "/api/desktop/ws",
        "X-Bridge-Secret: census-wrong-secret\r\n",
    )
    .await;
    assert_eq!(
        status, 401,
        "desktop ws with wrong bridge secret must be 401"
    );

    // Positive control: the bridge-scoped credential upgrades, proving
    // the 401s above are the secret check and not a dead door.
    let (status, headers) = handshake(
        server.address,
        "/api/desktop/ws",
        &format!("X-Bridge-Secret: {BRIDGE_TOKEN}\r\n"),
    )
    .await;
    assert_eq!(status, 101, "desktop ws valid secret headers: {headers:?}");
    assert_eq!(
        headers.get("upgrade").map(String::as_str),
        Some("websocket")
    );

    assert_boot_healthy(server.address).await;
}
