//! Integration tests for the native Rust HTTP domain router (`routes/mod.rs`)
//! covering `GET`/`HEAD` `/api/v4/meta`, `/api/v4/auth/mode`,
//! `/api/v4/conversations`, `/api/v4/conversations/{id}`,
//! `/api/v4/conversations/{id}/turns/rounds`,
//! `/api/v4/conversations/{id}/turns/history`, and
//! `/api/v4/conversations/{id}/turns/{turnId}` — plus auth/scope/owner
//! isolation, RFC 7807 vs native error envelopes, conditional ETag/304, and
//! clean upstream proxy pass-through for non-native routes.

use serde_json::{json, Map, Value};
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::{AuthMode, AuthModeState};
use tofu_front_host::conversation_sse::{encode_cursor, ReplayPosition};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{serve, Config, FrontHost};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const EPOCH_A: &str = "0123456789abcdef";
const DIGEST_5: &str = "0000000000000005";
const DIGEST_6: &str = "0000000000000006";

#[derive(Clone, Debug)]
struct RecordedQuery {
    operation: String,
    payload: Map<String, Value>,
}

type ScriptedReply = Result<Value, RouteStorageError>;
type OwnerConvScripts = Mutex<HashMap<(i64, String), VecDeque<ScriptedReply>>>;
type OpScripts = Mutex<HashMap<String, VecDeque<ScriptedReply>>>;

struct MockApiStore {
    has_any_key: Mutex<bool>,
    conversations: Mutex<HashMap<(i64, String), Value>>,
    turns: Mutex<HashMap<(i64, String, String), Value>>,
    busy_rows: Mutex<Vec<Value>>,
    round_directories: OwnerConvScripts,
    turn_pages: OwnerConvScripts,
    overrides: OpScripts,
    queries: Mutex<Vec<RecordedQuery>>,
}

impl MockApiStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            has_any_key: Mutex::new(false),
            conversations: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            busy_rows: Mutex::new(Vec::new()),
            round_directories: Mutex::new(HashMap::new()),
            turn_pages: Mutex::new(HashMap::new()),
            overrides: Mutex::new(HashMap::new()),
            queries: Mutex::new(Vec::new()),
        })
    }

    fn seed_conversation(&self, user_id: i64, conv_id: &str, doc: Value) {
        self.conversations
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned()), doc);
    }

    fn seed_turn(&self, user_id: i64, conv_id: &str, turn_id: &str, turn: Value) {
        self.turns
            .lock()
            .unwrap()
            .insert((user_id, conv_id.to_owned(), turn_id.to_owned()), turn);
    }

    fn push_override(&self, op: &str, outcome: Result<Value, RouteStorageError>) {
        self.overrides
            .lock()
            .unwrap()
            .entry(op.to_owned())
            .or_default()
            .push_back(outcome);
    }

    fn push_round_directory(
        &self,
        user_id: i64,
        conv_id: &str,
        outcome: Result<Value, RouteStorageError>,
    ) {
        self.round_directories
            .lock()
            .unwrap()
            .entry((user_id, conv_id.to_owned()))
            .or_default()
            .push_back(outcome);
    }

    fn push_turn_page(
        &self,
        user_id: i64,
        conv_id: &str,
        outcome: Result<Value, RouteStorageError>,
    ) {
        self.turn_pages
            .lock()
            .unwrap()
            .entry((user_id, conv_id.to_owned()))
            .or_default()
            .push_back(outcome);
    }

    fn recorded_queries(&self) -> Vec<RecordedQuery> {
        self.queries.lock().unwrap().clone()
    }
}

impl ApiStoragePort for MockApiStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        self.queries.lock().unwrap().push(RecordedQuery {
            operation: operation.to_owned(),
            payload: payload.clone(),
        });
        if let Some(next) = self
            .overrides
            .lock()
            .unwrap()
            .get_mut(operation)
            .and_then(VecDeque::pop_front)
        {
            return next;
        }
        match operation {
            "credential.exists" => Ok(json!({ "exists": *self.has_any_key.lock().unwrap() })),
            "worker_job.active.list" => Ok(Value::Array(self.busy_rows.lock().unwrap().clone())),
            "conversation.list" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(100) as usize;
                let folder_id = payload.get("folder_id").and_then(Value::as_str);
                let before_updated_at = payload.get("before_updated_at").and_then(Value::as_i64);
                let before_id = payload
                    .get("before_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mut rows: Vec<Value> = self
                    .conversations
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|((owner, _), _)| *owner == user_id)
                    .map(|(_, doc)| doc.clone())
                    .filter(|doc| match folder_id {
                        None => true,
                        Some(want) => {
                            doc["metadata"]["settings"]["folderId"].as_str() == Some(want)
                        }
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    let au = a["metadata"]["updated_at"].as_i64().unwrap_or(0);
                    let bu = b["metadata"]["updated_at"].as_i64().unwrap_or(0);
                    let ai = a["metadata"]["id"].as_str().unwrap_or("");
                    let bi = b["metadata"]["id"].as_str().unwrap_or("");
                    bu.cmp(&au).then_with(|| bi.cmp(ai))
                });
                let total_count = rows.len() as i64;
                if let Some(before) = before_updated_at {
                    rows.retain(|doc| {
                        let u = doc["metadata"]["updated_at"].as_i64().unwrap_or(0);
                        let id = doc["metadata"]["id"].as_str().unwrap_or("");
                        u < before || (u == before && !before_id.is_empty() && id < before_id)
                    });
                }
                let has_more = rows.len() > limit;
                rows.truncate(limit);
                let items: Vec<Value> = rows
                    .into_iter()
                    .map(|doc| json!({"metadata": doc["metadata"], "messages": []}))
                    .collect();
                Ok(json!({
                    "items": items,
                    "total_count": total_count,
                    "has_more": has_more,
                }))
            }
            "conversation.get" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                let Some(doc) = self
                    .conversations
                    .lock()
                    .unwrap()
                    .get(&(user_id, conv_id.to_owned()))
                    .cloned()
                else {
                    return Ok(Value::Null);
                };
                if let Some(window) = payload.get("message_window").and_then(Value::as_i64) {
                    let all_msgs = doc["messages"].as_array().cloned().unwrap_or_default();
                    let total = all_msgs.len() as i64;
                    let end = payload
                        .get("before_sequence")
                        .and_then(Value::as_i64)
                        .map(|b| b.clamp(0, total))
                        .unwrap_or(total);
                    let start = (end - window).max(0);
                    let slice = all_msgs[start as usize..end as usize].to_vec();
                    return Ok(json!({
                        "metadata": doc["metadata"],
                        "messages": slice,
                        "message_page": {
                            "start": start,
                            "end": end,
                            "total_count": total,
                        }
                    }));
                }
                Ok(doc)
            }
            "turn.get" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
                Ok(self
                    .turns
                    .lock()
                    .unwrap()
                    .get(&(user_id, conv_id.to_owned(), turn_id.to_owned()))
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "turn.sync.round_directory" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(next) = self
                    .round_directories
                    .lock()
                    .unwrap()
                    .get_mut(&(user_id, conv_id.to_owned()))
                    .and_then(VecDeque::pop_front)
                {
                    return next;
                }
                Ok(Value::Null)
            }
            "turn.sync.page" => {
                let user_id = payload.get("user_id").and_then(Value::as_i64).unwrap_or(0);
                let conv_id = payload
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(next) = self
                    .turn_pages
                    .lock()
                    .unwrap()
                    .get_mut(&(user_id, conv_id.to_owned()))
                    .and_then(VecDeque::pop_front)
                {
                    return next;
                }
                Ok(Value::Null)
            }
            other => Err(RouteStorageError::new(
                "unknown_operation",
                format!("unexpected op {other}"),
                false,
                None,
                None,
            )),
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

fn auth_ctx(owner_user_id: i64, scopes: &[&str]) -> AuthContext {
    AuthContext {
        key_id: format!("k-{owner_user_id}"),
        name: format!("user-{owner_user_id}"),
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

async fn start_upstream() -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let first_line = String::from_utf8_lossy(&buf[..n])
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                counter.fetch_add(1, Ordering::SeqCst);
                let body = json!({"proxied": true, "requestLine": first_line}).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Proxied-By: upstream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (addr, hits, handle)
}

struct TestServer {
    addr: SocketAddr,
    upstream_hits: Arc<AtomicUsize>,
    _shutdown: tokio::sync::oneshot::Sender<()>,
    _upstream: tokio::task::JoinHandle<()>,
}

async fn spawn_host(
    store: Arc<MockApiStore>,
    mode: AuthMode,
    tokens: HashMap<String, AuthContext>,
) -> TestServer {
    let (upstream_addr, upstream_hits, upstream_handle) = start_upstream().await;
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        upstream: format!("http://{upstream_addr}").parse().unwrap(),
        static_root: PathBuf::from("/nonexistent-static"),
        index_file: PathBuf::from("/nonexistent-index.html"),
        push_secret: None,
        push_bridge: None,
        proxy_secret: None,
    };
    let validator = Arc::new(TokenMapValidator { tokens });
    let gate = Arc::new(AuthGate::with_policy(validator, mode, false));
    let routes = NativeRoutes::with_store(store)
        .with_auth_mode_provider(Arc::new(move || AuthModeState {
            mode,
            since: 0.0,
            set_by: if mode == AuthMode::Open {
                "default".to_owned()
            } else {
                "env".to_owned()
            },
            source: if mode == AuthMode::Open {
                "default"
            } else {
                "env"
            },
        }))
        .with_server_build("0.19.4-test");
    let host = FrontHost::new(config)
        .unwrap()
        .with_auth(gate)
        .with_native_routes(routes);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let _ = serve(listener, host, shutdown_rx).await;
    });
    TestServer {
        addr,
        upstream_hits,
        _shutdown: shutdown_tx,
        _upstream: upstream_handle,
    }
}

struct HttpReply {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl HttpReply {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|err| {
            panic!(
                "invalid json ({err}): {:?}",
                String::from_utf8_lossy(&self.body)
            )
        })
    }
}

async fn send(addr: SocketAddr, method: &str, target: &str, headers: &[(&str, &str)]) -> HttpReply {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut raw = format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (k, v) in headers {
        raw.push_str(&format!("{k}: {v}\r\n"));
    }
    raw.push_str("\r\n");
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut bytes = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_to_end(&mut bytes),
    )
    .await
    .expect("response timeout")
    .unwrap();
    let split = bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("missing header separator");
    let head = String::from_utf8_lossy(&bytes[..split]);
    let mut lines = head.lines();
    let status_line = lines.next().unwrap();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut map = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    HttpReply {
        status,
        headers: map,
        body: bytes[split + 4..].to_vec(),
    }
}

#[tokio::test]
async fn meta_and_auth_mode_serve_natively_with_exact_contract_and_conditional_304() {
    let store = MockApiStore::new();
    *store.has_any_key.lock().unwrap() = true;
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, HashMap::new()).await;

    // GET /api/v4/meta is public even in private mode and matches exact field order.
    let meta = send(
        server.addr,
        "GET",
        "/api/v4/meta",
        &[("X-Request-ID", "meta-req-1")],
    )
    .await;
    assert_eq!(meta.status, 200);
    assert_eq!(
        meta.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        meta.headers.get("cache-control").map(String::as_str),
        Some("no-store")
    );
    assert_eq!(
        meta.headers.get("x-request-id").map(String::as_str),
        Some("meta-req-1")
    );
    let meta_text = String::from_utf8(meta.body.clone()).unwrap();
    let expected_schema = tofu_storage_client::contract::contract().storage_schema_version;
    let expected_prefix = format!(
        "{{\"data\":{{\"apiMajor\":4,\"schemaVersion\":{expected_schema},\"serverBuild\":\"0.19.4-test\",\"minDesktopBuild\":\"0.16.0\",\"minAndroidBuild\":17}},\"meta\":{{\"requestId\":\"meta-req-1\",\"serverTimeMs\":"
    );
    assert!(
        meta_text.starts_with(&expected_prefix),
        "unexpected meta wire bytes: {meta_text}"
    );

    // HEAD /api/v4/meta keeps Content-Length and returns empty body.
    let head_meta = send(
        server.addr,
        "HEAD",
        "/api/v4/meta",
        &[("X-Request-ID", "meta-req-1")],
    )
    .await;
    assert_eq!(head_meta.status, 200);
    assert!(head_meta.body.is_empty());
    assert_eq!(
        head_meta.headers.get("content-length"),
        meta.headers.get("content-length")
    );

    // GET /api/v4/auth/mode is public in private mode and checks credential.exists.
    let auth_mode = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("X-Request-ID", "mode-req-1")],
    )
    .await;
    assert_eq!(auth_mode.status, 200);
    assert_eq!(
        auth_mode.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(
        auth_mode.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );
    let etag = auth_mode.headers.get("etag").expect("weak etag").clone();
    assert!(etag.starts_with("W/\""), "{etag}");
    let auth_body = auth_mode.json();
    assert_eq!(auth_body["data"]["mode"], "private");
    assert_eq!(auth_body["data"]["env_locked"], true);
    assert_eq!(auth_body["data"]["has_any_key"], true);
    assert_eq!(auth_body["data"]["source"], "env");
    assert_eq!(auth_body["data"]["set_by"], "env");
    assert_eq!(
        auth_body["data"]["modes"],
        json!(["multi-user", "open", "private"])
    );
    assert_eq!(auth_body["meta"]["requestId"], "mode-req-1");
    // Exact float formatting: `"since":0.0`.
    assert!(
        String::from_utf8_lossy(&auth_mode.body).contains("\"since\":0.0"),
        "{}",
        String::from_utf8_lossy(&auth_mode.body)
    );

    // Conditional revalidation answers 304.
    let not_mod = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("If-None-Match", &etag), ("X-Request-ID", "mode-req-2")],
    )
    .await;
    assert_eq!(not_mod.status, 304);
    assert!(not_mod.body.is_empty());
    assert_eq!(not_mod.headers.get("etag"), Some(&etag));
    assert_eq!(
        not_mod.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );

    // Storage failure on /api/v4/auth/mode returns RFC 7807 503.
    store.push_override(
        "credential.exists",
        Err(RouteStorageError::new(
            "database_unavailable",
            "down",
            true,
            Some(500),
            None,
        )),
    );
    let err_resp = send(
        server.addr,
        "GET",
        "/api/v4/auth/mode",
        &[("X-Request-ID", "mode-err")],
    )
    .await;
    assert_eq!(err_resp.status, 503);
    assert_eq!(
        err_resp.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(err_resp.json()["code"], "storage_unavailable");

    // Zero hits reached upstream Python!
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn conversations_list_and_get_enforce_owner_isolation_pagination_etag_and_rfc7807() {
    let store = MockApiStore::new();
    store.seed_conversation(
        1,
        "c-old",
        json!({
            "metadata": {
                "id": "c-old",
                "title": "Old chat",
                "msg_count": 2,
                "created_at": 100,
                "updated_at": 200,
                "settings": {"folderId": "work", "model": "m1", "_mcpWireDeclarations": "secret", "_portableImport": true},
                "rev": 2
            },
            "messages": [{"role": "user", "content": "hi"}, {"role": "assistant", "content": "yo"}]
        }),
    );
    store.seed_conversation(
        1,
        "c-new",
        json!({
            "metadata": {
                "id": "c-new",
                "title": "New chat",
                "msg_count": 1,
                "created_at": 300,
                "updated_at": 400,
                "settings": {"folderId": "work", "pinned": true, "model": "m2"},
                "rev": 5
            },
            "messages": [{"role": "user", "content": "latest"}]
        }),
    );
    store.seed_conversation(
        2,
        "c-other-owner",
        json!({
            "metadata": {
                "id": "c-other-owner",
                "title": "Tenant 2 secret",
                "msg_count": 1,
                "created_at": 500,
                "updated_at": 600,
                "settings": {},
                "rev": 1
            },
            "messages": [{"role": "user", "content": "private"}]
        }),
    );
    *store.busy_rows.lock().unwrap() = vec![json!({
        "taskId": "task-1",
        "userId": 1,
        "taskKind": "conversation-attempt",
        "conversationId": "c-new",
        "status": "running",
        "createdAtMs": 1000
    })];

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations", "chat"]),
    );
    tokens.insert("tofu_live_usage_only".to_owned(), auth_ctx(1, &["usage"]));

    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. Unauthenticated -> 401 RFC 7807.
    let unauth = send(server.addr, "GET", "/api/v4/conversations", &[]).await;
    assert_eq!(unauth.status, 401);
    assert_eq!(
        unauth.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );

    // 2. Wrong scope -> 403 RFC 7807.
    let forbidden = send(
        server.addr,
        "GET",
        "/api/v4/conversations",
        &[("Authorization", "Bearer tofu_live_usage_only")],
    )
    .await;
    assert_eq!(forbidden.status, 403);
    assert_eq!(forbidden.json()["code"], "permission_denied");

    // 3. `full=1` -> 400 RFC 7807.
    let full_err = send(
        server.addr,
        "GET",
        "/api/v4/conversations?full=1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "bad-full"),
        ],
    )
    .await;
    assert_eq!(full_err.status, 400);
    assert_eq!(
        full_err.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(full_err.json()["code"], "bad_request");

    // 4. Paginated list for owner 1 (`limit=1`).
    let page1 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "list-1"),
        ],
    )
    .await;
    assert_eq!(page1.status, 200);
    assert_eq!(
        page1.headers.get("cache-control").map(String::as_str),
        Some("private, max-age=5")
    );
    assert_eq!(
        page1.headers.get("x-total-count").map(String::as_str),
        Some("2")
    );
    let list_etag = page1.headers.get("etag").expect("strong etag").clone();
    assert!(list_etag.starts_with('"') && !list_etag.starts_with("W/"));
    let p1 = page1.json();
    assert_eq!(p1["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p1["data"]["items"][0]["id"], "c-new");
    assert_eq!(p1["data"]["items"][0]["busy"], true);
    // Sidebar filters out non-catalog settings like `model` and private keys.
    assert_eq!(
        p1["data"]["items"][0]["settings"],
        json!({"folderId": "work", "pinned": true})
    );
    assert_eq!(p1["data"]["page"]["hasMore"], true);
    assert_eq!(p1["data"]["page"]["totalCount"], 2);
    assert_eq!(p1["data"]["page"]["nextBefore"], 400);
    assert_eq!(p1["data"]["page"]["nextBeforeId"], "c-new");

    // Strong ETag revalidation returns 304.
    let list_304 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("If-None-Match", &list_etag),
        ],
    )
    .await;
    assert_eq!(list_304.status, 304);

    // Cursor page 2 returns `c-old` with private keys stripped.
    let page2 = send(
        server.addr,
        "GET",
        "/api/v4/conversations?limit=1&folderId=work&before=400&before_id=c-new",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(page2.status, 200);
    let p2 = page2.json();
    assert_eq!(p2["data"]["items"].as_array().unwrap().len(), 1);
    assert_eq!(p2["data"]["items"][0]["id"], "c-old");
    assert!(p2["data"]["items"][0].get("busy").is_none());
    assert_eq!(
        p2["data"]["items"][0]["settings"],
        json!({"folderId": "work"})
    );
    assert_eq!(p2["data"]["page"]["hasMore"], false);

    // 5. GET single conversation: owner 1 sees full settings minus private keys.
    let conv_get = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-old",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "get-1"),
        ],
    )
    .await;
    assert_eq!(conv_get.status, 200);
    assert_eq!(
        conv_get.headers.get("cache-control").map(String::as_str),
        Some("private, no-cache")
    );
    let g1 = conv_get.json();
    assert_eq!(g1["data"]["id"], "c-old");
    assert_eq!(g1["data"]["messages"].as_array().unwrap().len(), 2);
    assert_eq!(
        g1["data"]["settings"],
        json!({"folderId": "work", "model": "m1"})
    );

    // 6. Owner isolation: owner 1 CANNOT read owner 2's conversation -> 404 RFC 7807.
    let cross_owner = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-other-owner",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "cross-1"),
        ],
    )
    .await;
    assert_eq!(cross_owner.status, 404);
    assert_eq!(
        cross_owner.headers.get("content-type").map(String::as_str),
        Some("application/problem+json")
    );
    assert_eq!(cross_owner.json()["code"], "not_found");
    assert_eq!(cross_owner.json()["detail"], "Conversation not found");
    assert_eq!(
        cross_owner.json()["instance"],
        "/api/v4/conversations/c-other-owner"
    );

    // Owner 2 CAN read their own conversation.
    let own2 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-other-owner",
        &[("Authorization", "Bearer tofu_live_owner2")],
    )
    .await;
    assert_eq!(own2.status, 200);
    assert_eq!(own2.json()["data"]["title"], "Tenant 2 secret");

    // 7. Complete-read fallback on `database_resource_exhausted` stitches windows.
    store.push_override(
        "conversation.get",
        Err(RouteStorageError::new(
            "database_resource_exhausted",
            "frame too big",
            false,
            None,
            Some("conversation.get".to_owned()),
        )),
    );
    let stitched = send(
        server.addr,
        "GET",
        "/api/v4/conversations/c-old",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(stitched.status, 200);
    assert_eq!(
        stitched.json()["data"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // All of the above served natively with ZERO upstream hits!
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn turns_rounds_history_and_single_turn_serve_natively_and_non_native_routes_proxy() {
    let store = MockApiStore::new();
    store.seed_turn(
        1,
        "conv-1",
        "turn-1",
        json!({
            "turnId": "turn-1",
            "conversationId": "conv-1",
            "laneId": "main",
            "ordinal": 0,
            "actor": "human",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "hello world",
                "lastRoundUsage": {
                    "inputTokens": 5,
                    "subscriptionProvider": "strip-me"
                }
            }
        }),
    );
    store.seed_turn(
        1,
        "conv-1",
        "turn-legacy",
        json!({
            "turnId": "turn-legacy",
            "conversationId": "conv-1",
            "laneId": "main",
            "ordinal": 1,
            "actor": "assistant",
            "status": "completed",
            "projectionRevision": 1,
            "projection": {
                "content": "legacy",
                "_legacyOverlayKey": "must-proxy-to-python"
            }
        }),
    );
    // Round directory: first response stale at head 6, second succeeds at head 6.
    // Storage omits `ok`, which the HTTP handler synthesizes (`ok: true`) to
    // match `lib/api_response.py:api_prevalidated_payload`.
    store.push_round_directory(
        1,
        "conv-1",
        Ok(json!({
            "conversationId": "conv-1",
            "laneId": "main",
            "syncSeq": 6,
            "stale": true,
            "totalRounds": 1,
            "offset": 0,
            "entries": []
        })),
    );
    store.push_round_directory(
        1,
        "conv-1",
        Ok(json!({
            "conversationId": "conv-1",
            "laneId": "main",
            "syncSeq": 6,
            "stale": false,
            "totalRounds": 1,
            "offset": 0,
            "entries": [{"turnId": "turn-1", "actor": "human", "ordinal": 0, "roundNumber": 1}]
        })),
    );
    // Turn history page.
    store.push_turn_page(
        1,
        "conv-1",
        Ok(json!({
            "conversationRevision": 3,
            "syncSequence": 6,
            "authorityEpoch": EPOCH_A,
            "headDigest": DIGEST_6,
            "anchorDigest": DIGEST_5,
            "laneId": "main",
            "beforeOrdinal": 1,
            "nextBeforeOrdinal": null,
            "hasMore": false,
            "totalTurns": 1,
            "turns": [{
                "turnId": "turn-1",
                "actor": "human",
                "status": "completed",
                "projectionRevision": 1,
                "projection": {"content": "hello world"}
            }],
            "attempts": []
        })),
    );

    let mut tokens = HashMap::new();
    tokens.insert(
        "tofu_live_owner1".to_owned(),
        auth_ctx(1, &["conversations", "chat"]),
    );
    tokens.insert(
        "tofu_live_owner2".to_owned(),
        auth_ctx(2, &["conversations", "chat"]),
    );
    let server = spawn_host(Arc::clone(&store), AuthMode::Private, tokens).await;

    // 1. GET single turn (`turn-1`) serves natively with `Cache-Control: private, no-store`.
    let turn_ok = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/turn-1",
        &[
            ("Authorization", "Bearer tofu_live_owner1"),
            ("X-Request-ID", "turn-ok"),
        ],
    )
    .await;
    assert_eq!(turn_ok.status, 200);
    assert_eq!(
        turn_ok.headers.get("cache-control").map(String::as_str),
        Some("private, no-store")
    );
    let tb = turn_ok.json();
    assert_eq!(tb["ok"], true);
    assert_eq!(tb["contract"], "tofu.conversation-sync.turn-read/v1");
    assert_eq!(tb["turn"]["presentationId"], "turn-1");
    assert_eq!(
        tb["turn"]["projection"]["segments"][0]["blockId"],
        "text:terminal"
    );
    assert!(tb["turn"]["projection"]["lastRoundUsage"]
        .get("subscriptionProvider")
        .is_none());

    // Wrong owner gets 404 native JSON (not RFC 7807).
    let turn_404 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/turn-1",
        &[
            ("Authorization", "Bearer tofu_live_owner2"),
            ("X-Request-ID", "turn-nf"),
        ],
    )
    .await;
    assert_eq!(turn_404.status, 404);
    assert_eq!(
        turn_404.headers.get("content-type").map(String::as_str),
        Some("application/json")
    );
    assert_eq!(turn_404.json()["ok"], false);
    assert_eq!(turn_404.json()["error"], "Conversation Turn not found");

    // 2. GET turns/rounds retries stale head and answers natively.
    let rounds = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns/rounds?laneId=main&syncSeq=5",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(rounds.status, 200);
    assert_eq!(rounds.json()["ok"], true);
    assert_eq!(rounds.json()["syncSeq"], 6);
    assert_eq!(rounds.json()["entries"][0]["turnId"], "turn-1");

    // 3. GET turns/history verifies lineage cursor and returns `c2` cursor natively.
    let cursor = encode_cursor(
        "conv-1",
        1,
        &ReplayPosition {
            sequence: 5,
            epoch: EPOCH_A.to_owned(),
            digest: DIGEST_5.to_owned(),
        },
    )
    .unwrap();
    let history = send(
        server.addr,
        "GET",
        &format!(
            "/api/v4/conversations/conv-1/turns/history?laneId=main&syncSeq=5&cursor={cursor}"
        ),
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(history.status, 200);
    let hb = history.json();
    assert_eq!(hb["contract"], "tofu.conversation-sync.turn-page/v1");
    assert_eq!(hb["syncSeq"], 6);
    assert_eq!(
        hb["turns"][0]["projection"]["segments"][0]["blockId"],
        "text:terminal"
    );
    assert!(hb["cursor"].as_str().unwrap().starts_with("c2."));

    // 4. GET /api/v4/conversations/conv-1/turns is 405 (only POST exists in contract).
    let method_405 = send(
        server.addr,
        "GET",
        "/api/v4/conversations/conv-1/turns",
        &[("Authorization", "Bearer tofu_live_owner1")],
    )
    .await;
    assert_eq!(method_405.status, 405);
    assert_eq!(method_405.json()["code"], "method_not_allowed");

    // Zero upstream hits before testing explicit proxy fall-throughs!
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 0);

    // 5. Reserved static single-segment routes, DELETE, refs, and legacy turn proxy cleanly!
    for (method, path) in [
        ("GET", "/api/v4/conversations/pending-resume"),
        ("GET", "/api/v4/conversations/search?q=hi"),
        ("DELETE", "/api/v4/conversations/conv-1"),
        ("GET", "/api/v4/conversations/conv-1/preview"),
        (
            "GET",
            "/api/v4/conversations/conv-1/turns/history?laneId=main&syncSeq=5&segmentPayload=refs",
        ),
        ("GET", "/api/v4/conversations/conv-1/turns/turn-legacy"),
    ] {
        let resp = send(
            server.addr,
            method,
            path,
            &[("Authorization", "Bearer tofu_live_owner1")],
        )
        .await;
        assert_eq!(resp.status, 200, "{method} {path}");
        assert_eq!(
            resp.headers.get("x-proxied-by").map(String::as_str),
            Some("upstream"),
            "{method} {path} should have proxied"
        );
    }
    assert_eq!(server.upstream_hits.load(Ordering::SeqCst), 6);

    // Verify every storage query carried an explicit owner_user_id.
    let queries = store.recorded_queries();
    assert!(!queries.is_empty());
    for q in queries {
        if q.operation != "credential.exists" {
            let uid = q
                .payload
                .get("user_id")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            assert!(uid > 0, "missing explicit user_id on {}", q.operation);
        }
    }
}
