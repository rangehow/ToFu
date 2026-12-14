//! Behavioral tests for Track C: unified multi-owner Rust channel supervisor,
//! WeChat, WeCom, QQ, GitHub pending event delivery, non-blocking steer/queue
//! admission, outbox draining, and honest Feishu status.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, Method};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::AuthContext;
use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};

use super::inbound_delivery::{
    admit_channel_turn, drain_pending_github_events, enqueue_outbox_item, ingest_bot_batch,
    AdmitOutcome, AdmitTurnRequest, InboundMessage, PAIRED_TEXT,
};
use super::qq_bridge::{self, QQEndpoints};
use super::supervisor::{parse_account_key, start_with_overrides, SupervisorOverrides};
use super::{wechat_bridge, CHANNELS_NAMESPACE};

// ── Deterministic in-memory ApiStoragePort with CAS & Turn admission controls ──

#[derive(Clone, Debug)]
struct StoredRecord {
    value: Value,
    version: i64,
}

#[derive(Default)]
struct StoreState {
    records: BTreeMap<(String, String), StoredRecord>,
    conversations: BTreeMap<String, Value>,
    turns: BTreeMap<String, Value>,
    turn_create_pairs: Vec<Map<String, Value>>,
    turn_steers: Vec<Map<String, Value>>,
    queue_enqueues: Vec<Map<String, Value>>,
    /// When Some(attempt_id), `turn.create_pair` returns `turn_in_progress` and
    /// `worker_job.active.list` exposes `attempt_id`.
    busy_attempt_id: Option<String>,
    /// When true, `turn.steer.commit` returns `database_conflict` to exercise
    /// the `queue.enqueue` fallback.
    reject_steer: bool,
    next_turn_seq: usize,
}

struct MockChannelStore {
    state: Mutex<StoreState>,
    changed: Arc<tokio::sync::Notify>,
    account_reads: AtomicUsize,
}

impl MockChannelStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(StoreState::default()),
            changed: Arc::new(tokio::sync::Notify::new()),
            account_reads: AtomicUsize::new(0),
        })
    }

    fn account_reads(&self) -> usize {
        self.account_reads.load(Ordering::Acquire)
    }

    fn seed_record(&self, ns: &str, key: &str, value: Value) {
        let mut st = self.state.lock().unwrap();
        st.records.insert(
            (ns.to_owned(), key.to_owned()),
            StoredRecord { value, version: 1 },
        );
    }

    fn get_record(&self, ns: &str, key: &str) -> Option<Value> {
        let st = self.state.lock().unwrap();
        st.records
            .get(&(ns.to_owned(), key.to_owned()))
            .map(|r| r.value.clone())
    }

    fn list_keys_with_prefix(&self, ns: &str, prefix: &str) -> Vec<String> {
        let st = self.state.lock().unwrap();
        st.records
            .keys()
            .filter(|(n, k)| n == ns && k.starts_with(prefix))
            .map(|(_, k)| k.clone())
            .collect()
    }

    fn seed_router_and_conversation(&self, routes: &NativeRoutes, owner: i64, conv_id: &str) {
        let router_home = crate::routes::resolve_realpath_lexical(
            &routes.data_dir().join("router").join(owner.to_string()),
        )
        .to_string_lossy()
        .into_owned();
        let binding_key = format!(
            "{owner}:{}",
            crate::routes::sha256_hex(router_home.as_bytes())
        );
        self.seed_record(
            "project.coordination.binding.v1",
            &binding_key,
            json!({
                "user_id": owner,
                "projectPath": router_home,
                "conversationId": conv_id,
            }),
        );
        self.seed_conversation(
            conv_id,
            json!({
                "conv_id": conv_id,
                "metadata": {
                    "rev": 1,
                    "settings": {
                        "model": "test-model",
                        "projectPath": router_home,
                    }
                }
            }),
        );
    }

    fn seed_conversation(&self, conv_id: &str, doc: Value) {
        let mut st = self.state.lock().unwrap();
        st.conversations.insert(conv_id.to_owned(), doc);
    }

    fn set_busy(&self, attempt_id: Option<&str>, reject_steer: bool) {
        let mut st = self.state.lock().unwrap();
        st.busy_attempt_id = attempt_id.map(str::to_owned);
        st.reject_steer = reject_steer;
    }

    fn turn_create_pairs(&self) -> Vec<Map<String, Value>> {
        self.state.lock().unwrap().turn_create_pairs.clone()
    }

    fn turn_steers(&self) -> Vec<Map<String, Value>> {
        self.state.lock().unwrap().turn_steers.clone()
    }

    fn queue_enqueues(&self) -> Vec<Map<String, Value>> {
        self.state.lock().unwrap().queue_enqueues.clone()
    }
}

impl ApiStoragePort for MockChannelStore {
    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let st = self.state.lock().unwrap();
        match operation {
            "record.get" => {
                let ns = payload["namespace"].as_str().unwrap_or("");
                let key = payload["key"].as_str().unwrap_or("");
                if ns == CHANNELS_NAMESPACE && key.contains("/account/") {
                    self.account_reads.fetch_add(1, Ordering::AcqRel);
                    self.changed.notify_waiters();
                }
                if let Some(rec) = st.records.get(&(ns.to_owned(), key.to_owned())) {
                    Ok(json!({
                        "key": key,
                        "value": rec.value,
                        "version": rec.version,
                    }))
                } else {
                    Ok(Value::Null)
                }
            }
            "record.list" => {
                let ns = payload["namespace"].as_str().unwrap_or("");
                let prefix = payload["prefix"].as_str().unwrap_or("");
                let after = payload
                    .get("after_key")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let limit = payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                let items: Vec<Value> = st
                    .records
                    .iter()
                    .filter(|((n, k), _)| {
                        n == ns && k.starts_with(prefix) && (after.is_empty() || k.as_str() > after)
                    })
                    .take(limit)
                    .map(|((_, k), rec)| {
                        json!({
                            "key": k,
                            "value": rec.value,
                            "version": rec.version,
                        })
                    })
                    .collect();
                Ok(Value::Array(items))
            }
            "conversation.get" => {
                let conv_id = payload["conv_id"].as_str().unwrap_or("");
                Ok(st
                    .conversations
                    .get(conv_id)
                    .cloned()
                    .unwrap_or(Value::Null))
            }
            "worker_job.active.list" => {
                if let Some(ref attempt_id) = st.busy_attempt_id {
                    let conv_id = st
                        .conversations
                        .keys()
                        .next()
                        .cloned()
                        .unwrap_or_else(|| "router-1".to_owned());
                    Ok(json!([{
                        "conversationId": conv_id,
                        "attemptId": attempt_id,
                        "taskId": format!("conversation-attempt:{attempt_id}"),
                    }]))
                } else {
                    Ok(json!([]))
                }
            }
            "turn.get" => {
                let turn_id = payload["turn_id"].as_str().unwrap_or("");
                Ok(st
                    .turns
                    .get(turn_id)
                    .cloned()
                    .unwrap_or_else(|| json!({"turn": {"turnId": turn_id, "status": "running"}})))
            }
            other => Err(RouteStorageError::new(
                "unsupported_query",
                format!("mock store does not handle query {other}"),
                false,
                None,
                None,
            )),
        }
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        _command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        let result = {
            let mut st = self.state.lock().unwrap();
            match operation {
                "record.put" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let expected = payload.get("expected_version").and_then(Value::as_i64);
                    let current_ver = st
                        .records
                        .get(&(ns.clone(), key.clone()))
                        .map(|r| r.version)
                        .unwrap_or(0);
                    if let Some(exp) = expected {
                        if exp != current_ver {
                            return Err(RouteStorageError::new(
                                "database_conflict",
                                format!("expected version {exp} != {current_ver} for {ns}/{key}"),
                                false,
                                None,
                                None,
                            ));
                        }
                    }
                    let next_ver = current_ver + 1;
                    st.records.insert(
                        (ns, key),
                        StoredRecord {
                            value: payload["value"].clone(),
                            version: next_ver,
                        },
                    );
                    Ok(json!({ "version": next_ver }))
                }
                "record.delete" => {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    st.records.remove(&(ns, key));
                    Ok(json!({ "deleted": true }))
                }
                "turn.create_pair" => {
                    let conv_id = payload["conversation_id"].as_str().unwrap_or("");
                    if !st.conversations.contains_key(conv_id) {
                        return Err(RouteStorageError::new(
                            "database_not_found",
                            "conversation missing",
                            false,
                            None,
                            None,
                        ));
                    }
                    if st.busy_attempt_id.is_some() {
                        return Err(RouteStorageError::new(
                            "turn_in_progress",
                            "lane busy",
                            false,
                            None,
                            None,
                        ));
                    }
                    st.next_turn_seq += 1;
                    let seq = st.next_turn_seq;
                    let turn_id = format!("turn-{seq}");
                    let attempt_id = format!("att-{seq}");
                    st.turn_create_pairs.push(payload.clone());
                    st.turns.insert(
                        turn_id.clone(),
                        json!({ "turn": { "turnId": turn_id, "status": "running" } }),
                    );
                    Ok(json!({
                        "turn": { "turnId": turn_id },
                        "attempt": { "attemptId": attempt_id, "taskId": format!("conversation-attempt:{attempt_id}") },
                    }))
                }
                "turn.steer.commit" => {
                    if st.reject_steer {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "steer window closed",
                            false,
                            None,
                            None,
                        ));
                    }
                    st.turn_steers.push(payload.clone());
                    Ok(json!({ "turnId": "turn-active" }))
                }
                "queue.enqueue" => {
                    st.queue_enqueues.push(payload.clone());
                    let qid = payload
                        .get("queue_id")
                        .and_then(Value::as_str)
                        .unwrap_or("q-1")
                        .to_owned();
                    Ok(json!({ "queueId": qid }))
                }
                other => Err(RouteStorageError::new(
                    "unsupported_command",
                    format!("mock store does not handle command {other}"),
                    false,
                    None,
                    None,
                )),
            }
        };
        if result.is_ok() {
            self.changed.notify_waiters();
        }
        result
    }
}

fn admin_principal(owner: i64) -> AuthContext {
    AuthContext {
        key_id: "test-admin".to_owned(),
        name: "Test Admin".to_owned(),
        scopes: BTreeSet::from([
            "admin".to_owned(),
            "chat".to_owned(),
            "conversations".to_owned(),
            "tasks".to_owned(),
        ]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: false,
        owner_user_id: Some(owner),
        account_user_id: format!("user:{owner}"),
        tenant_id: None,
    }
}

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );
    headers
}

fn setup_routes(store: Arc<MockChannelStore>) -> (tempfile::TempDir, Arc<NativeRoutes>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("config")).unwrap();
    let routes = NativeRoutes::with_store(store).with_data_dir(dir.path().to_path_buf());
    (dir, routes)
}

async fn read_http_response(resp: http::Response<crate::BoxBody>) -> (u16, Value) {
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

struct MockHttpHandle {
    stop_flag: Arc<AtomicBool>,
    stop_notify: Arc<tokio::sync::Notify>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl MockHttpHandle {
    async fn stop(mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

/// Minimal single-shot or multi-request HTTP/1.1 loopback mock server.
async fn spawn_mock_http_server<F>(
    activity_notify: Arc<tokio::sync::Notify>,
    handler: F,
) -> (String, MockHttpHandle)
where
    F: Fn(&str, &str, &[u8]) -> (u16, Value) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_notify = Arc::new(tokio::sync::Notify::new());
    let task_stop_flag = Arc::clone(&stop_flag);
    let task_stop_notify = Arc::clone(&stop_notify);
    let handler = Arc::new(handler);
    let task = crate::spawn_task(async move {
        loop {
            if task_stop_flag.load(Ordering::Acquire) {
                break;
            }
            let accepted = tokio::select! {
                biased;
                _ = task_stop_notify.notified() => break,
                res = listener.accept() => res,
            };
            let Ok((mut sock, _)) = accepted else {
                continue;
            };
            let h = Arc::clone(&handler);
            let conn_stop = Arc::clone(&task_stop_notify);
            let conn_stop_flag = Arc::clone(&task_stop_flag);
            let conn_activity = Arc::clone(&activity_notify);
            crate::spawn_task(async move {
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tmp))
                        .await
                    {
                        Ok(Ok(n)) if n > 0 => n,
                        _ => return,
                    };
                    raw.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("GET");
                let path = parts.next().unwrap_or("/");
                let content_len: usize = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        if k.eq_ignore_ascii_case("content-length") {
                            v.trim().parse().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                while raw.len() < header_end + content_len {
                    let n = match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut tmp))
                        .await
                    {
                        Ok(Ok(n)) if n > 0 => n,
                        _ => break,
                    };
                    raw.extend_from_slice(&tmp[..n]);
                }
                let body = &raw[header_end..raw.len().min(header_end + content_len)];
                let (mut status, json_body) = h(method, path, body);
                conn_activity.notify_waiters();
                if status == 299 {
                    // Long-poll hold: stay parked deterministically until the server
                    // stops or the client cancels the connection, with no wall-clock sleep.
                    if !conn_stop_flag.load(Ordering::Acquire) {
                        let mut probe = [0u8; 1];
                        tokio::select! {
                            biased;
                            _ = conn_stop.notified() => {}
                            _ = sock.read(&mut probe) => return,
                        }
                    }
                    status = 200;
                }
                let resp_bytes = serde_json::to_vec(&json_body).unwrap();
                let reason = match status {
                    200 => "OK",
                    401 => "Unauthorized",
                    400 => "Bad Request",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    resp_bytes.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.write_all(&resp_bytes).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (
        format!("http://127.0.0.1:{port}"),
        MockHttpHandle {
            stop_flag,
            stop_notify,
            task: Some(task),
        },
    )
}

async fn wait_until<F>(notify: &Arc<tokio::sync::Notify>, deadline: Duration, mut pred: F)
where
    F: FnMut() -> bool,
{
    let end = tokio::time::Instant::now() + deadline;
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if pred() {
            return;
        }
        tokio::time::timeout_at(end, notified)
            .await
            .unwrap_or_else(|_| panic!("condition did not become true within {deadline:?}"));
    }
}

// ── 1. WeChat Tests ──────────────────────────────────────────────────────────

#[tokio::test]
async fn wechat_reenable_without_login_succeeds_and_honors_api_base_url() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/account/wechat",
            json!({
                "channel": "wechat",
                "enabled": false,
                "appId": "wx-bot-1",
                "apiBaseUrl": "https://custom.weixin.qq.com",
                "credential": { "name": "channel.u1.wechat.token.abc", "managed": true },
                "identity": { "uid": "owner-wx-1", "name": "Owner" },
                "commandChat": "wechat:uid:owner-wx-1",
                "status": { "state": "disabled" },
            }),
        );

        let principal = admin_principal(1);
        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/wechat",
            None,
            &json_headers(),
            br#"{"enabled":true}"#,
            Some(&principal),
            "req-wx-reenable",
        )
        .await
        .expect("handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(
            status, 200,
            "re-enable must succeed without login:true: {body}"
        );
        assert_eq!(body["data"]["enabled"], true);

        let saved = store
            .get_record(CHANNELS_NAMESPACE, "u1/account/wechat")
            .unwrap();
        assert_eq!(saved["enabled"], true);
        assert_eq!(saved["apiBaseUrl"], "https://custom.weixin.qq.com");

        // Verify persisted apiBaseUrl validation honors trusted .weixin.qq.com
        // hosts and rejects untrusted hosts.
        let mut trusted = Map::new();
        trusted.insert(
            "apiBaseUrl".to_owned(),
            json!("https://custom.weixin.qq.com/"),
        );
        assert_eq!(
            wechat_bridge::resolved_api_base(&trusted, None),
            "https://custom.weixin.qq.com"
        );
        let mut untrusted = Map::new();
        untrusted.insert("apiBaseUrl".to_owned(), json!("https://evil.example.com"));
        assert_eq!(
            wechat_bridge::resolved_api_base(&untrusted, None),
            "https://ilinkai.weixin.qq.com"
        );
    })
    .await
    .expect("test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wechat_inbound_media_quotes_nonblocking_admission_and_outbox_classification() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        store.seed_router_and_conversation(&routes, 1, "router-u1");

        // Store WeChat token in vault
        crate::routes::fernet::vault_set_entry(
            &routes.config_dir(),
            "channel.u1.wechat.token.live",
            "wx-live-token",
            None,
        )
        .ok()
        .expect("vault set");
        let encoded_peer = tofu_channels_router::channels::model::bot_encode("wx-owner").unwrap();
        let cmd_thread = format!("wechat:uid:{encoded_peer}");
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/account/wechat",
            json!({
                "channel": "wechat",
                "enabled": true,
                "appId": "wx-bot-live",
                "apiBaseUrl": "https://custom.weixin.qq.com",
                "credential": { "name": "channel.u1.wechat.token.live", "managed": true },
                "identity": { "uid": "wx-owner", "name": "Owner" },
                "commandChat": cmd_thread,
                "status": { "state": "connecting" },
            }),
        );

        let poll_count = Arc::new(AtomicUsize::new(0));
        let sent_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
        let send_mode = Arc::new(Mutex::new("ok".to_owned()));

        let pc = Arc::clone(&poll_count);
        let sp = Arc::clone(&sent_payloads);
        let sm = Arc::clone(&send_mode);
        let (base_url, http_server) =
            spawn_mock_http_server(Arc::clone(&store.changed), move |_method, path, body| {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            if path.ends_with("/ilink/bot/getupdates") {
                let n = pc.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Batch with: (1) text, (2) image-only (empty text), (3) file + quote
                    return (
                        200,
                        json!({
                            "ret": 0,
                            "get_updates_buf": "cursor-after-batch-1",
                            "msgs": [
                                {
                                    "message_type": 1,
                                    "message_id": 1001,
                                    "from_user_id": "wx-owner",
                                    "create_time_ms": 1700000001000i64,
                                    "context_token": "ctx-tok-1",
                                    "item_list": [
                                        { "type": 1, "text_item": { "text": "hello from wechat" } }
                                    ]
                                },
                                {
                                    "message_type": 1,
                                    "message_id": 1002,
                                    "from_user_id": "wx-owner",
                                    "create_time_ms": 1700000002000i64,
                                    "context_token": "ctx-tok-2",
                                    "item_list": [
                                        { "type": 2, "image_item": { "media": { "encrypt_query_param": "enc-img", "aes_key": "00112233445566778899aabbccddeeff" } } }
                                    ]
                                },
                                {
                                    "message_type": 1,
                                    "message_id": 1003,
                                    "from_user_id": "wx-owner",
                                    "create_time_ms": 1700000003000i64,
                                    "context_token": "ctx-tok-3",
                                    "item_list": [
                                        {
                                            "type": 4,
                                            "file_item": {
                                                "file_name": "report.pdf",
                                                "media": { "encrypt_query_param": "enc-file" }
                                            }
                                        },
                                        {
                                            "type": 1,
                                            "text_item": { "text": "" },
                                            "ref_msg": {
                                                "title": "Previous Note",
                                                "message_item": {
                                                    "type": 1,
                                                    "text_item": { "text": "Quoted original body" }
                                                }
                                            }
                                        }
                                    ]
                                }
                            ]
                        }),
                    );
                }
                return (
                    299,
                    json!({ "ret": 0, "get_updates_buf": "cursor-after-batch-1", "msgs": [] }),
                );
            }
            if path.ends_with("/ilink/bot/sendmessage") {
                sp.lock().unwrap().push(parsed);
                let mode = sm.lock().unwrap().clone();
                return match mode.as_str() {
                    "context_expired" => (200, json!({ "ret": -2, "errmsg": "prepare failed" })),
                    "auth_expired" => (200, json!({ "ret": -14, "errmsg": "session expired" })),
                    _ => (200, json!({ "ret": 0 })),
                };
            }
            (404, json!({}))
        })
        .await;

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                wechat_api_base: Some(base_url.clone()),
                ..Default::default()
            },
        );

        // Wait until all 3 messages (text, image-only, file+quote) are recorded & routed,
        // cursor advanced (non-blocking!), and context_token persisted.
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let notified = store.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let events =
                store.list_keys_with_prefix(CHANNELS_NAMESPACE, &format!("u1/event/{cmd_thread}/"));
            let acc = store.get_record(CHANNELS_NAMESPACE, "u1/account/wechat");
            let cursor_ok = acc
                .as_ref()
                .and_then(|v| v["cursor"].as_str().map(|s| s == "cursor-after-batch-1"))
                .unwrap_or(false);
            let sent_len = sent_payloads.lock().unwrap().len();
            if events.len() == 3 && cursor_ok && sent_len > 0 {
                break;
            }
            if tokio::time::timeout_at(end, notified).await.is_err() {
                panic!(
                    "wechat inbound wait timed out: events={} cursor_ok={} sent_len={} pairs={} poll_count={} account={:?} outbox_vals={:?}",
                    events.len(),
                    cursor_ok,
                    sent_len,
                    store.turn_create_pairs().len(),
                    poll_count.load(Ordering::SeqCst),
                    acc,
                    store
                        .list_keys_with_prefix(CHANNELS_NAMESPACE, "u1/outbox/")
                        .into_iter()
                        .map(|k| (k.clone(), store.get_record(CHANNELS_NAMESPACE, &k)))
                        .collect::<Vec<_>>(),
                );
            }
        }

        // Verify all 3 messages were admitted with origin.channel stamped (none dropped!).
        let pairs = store.turn_create_pairs();
        assert_eq!(pairs.len(), 3, "text + image-only + file+quote must all admit");
        assert_eq!(pairs[0]["input_projection"]["origin"]["channel"]["channel"], "wechat");
        assert_eq!(pairs[0]["input_projection"]["origin"]["channel"]["thread"], cmd_thread);
        assert!(
            pairs[2]["input_projection"]["replyQuotes"]
                .as_array()
                .is_some_and(|arr| !arr.is_empty()),
            "quote reply must populate replyQuotes"
        );

        // Verify context_token persisted in thread botReply AND vault!
        let thread_rec = store
            .get_record(CHANNELS_NAMESPACE, &format!("u1/thread/{cmd_thread}"))
            .unwrap();
        assert_eq!(thread_rec["botReply"]["contextToken"], "ctx-tok-3");
        let vault_reply = crate::routes::fernet::vault_get_entry(
            &routes.config_dir(),
            "channel.u1.wechat.reply",
        )
        .ok()
        .flatten()
        .expect("vault reply");
        assert!(vault_reply.contains("ctx-tok-3"));

        // Verify non-blocking steer & queue admission when Global Router is busy (never 409!).
        store.set_busy(Some("att-running"), false);
        let steer_res = admit_channel_turn(
            &routes,
            1,
            "router-u1",
            AdmitTurnRequest {
                command_id: "cmd-steer-1".to_owned(),
                text: "follow up while busy".to_owned(),
                reply_quotes: vec![],
                origin: json!({"initiator": "human", "channel": {"channel": "wechat", "thread": cmd_thread, "eventIds": ["e-steer"], "title": "微信"}}),
                is_human: true,
            },
        )
        .await
        .expect("busy router must steer instead of 409");
        assert!(matches!(steer_res, AdmitOutcome::Steered { .. }));
        assert_eq!(store.turn_steers().len(), 1);

        store.set_busy(Some("att-running"), true);
        let queue_res = admit_channel_turn(
            &routes,
            1,
            "router-u1",
            AdmitTurnRequest {
                command_id: "cmd-queue-1".to_owned(),
                text: "queued when steer closed".to_owned(),
                reply_quotes: vec![],
                origin: json!({"initiator": "human", "channel": {"channel": "wechat", "thread": cmd_thread, "eventIds": ["e-queue"], "title": "微信"}}),
                is_human: true,
            },
        )
        .await
        .expect("closed steer window must queue instead of 409");
        assert!(matches!(queue_res, AdmitOutcome::Queued { .. }));
        assert_eq!(store.queue_enqueues().len(), 1);
        store.set_busy(None, false);

        // Verify outbox drainer classifies `-2 prepare failed` as terminal `context_expired`.
        *send_mode.lock().unwrap() = "context_expired".to_owned();
        let bad_ctx_id = enqueue_outbox_item(
            &routes,
            1,
            &cmd_thread,
            "reply hitting expired context",
            "idem-ctx-exp",
            json!({"kind": "router_reply", "conversationId": "router-u1", "turnId": "t-ctx"}),
            "owner",
        )
        .await
        .unwrap();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{bad_ctx_id}"))
                .is_some_and(|v| v["state"] == "failed")
        })
        .await;
        let bad_ctx = store
            .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{bad_ctx_id}"))
            .unwrap();
        assert_eq!(bad_ctx["error"], "context_expired");

        // Verify outbox drainer classifies `-14` as `needs_login` and keeps item `queued`!
        *send_mode.lock().unwrap() = "auth_expired".to_owned();
        let auth_id = enqueue_outbox_item(
            &routes,
            1,
            &cmd_thread,
            "reply hitting expired session",
            "idem-auth-exp",
            json!({"kind": "router_reply", "conversationId": "router-u1", "turnId": "t-auth"}),
            "owner",
        )
        .await
        .unwrap();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, "u1/account/wechat")
                .is_some_and(|v| v["status"]["state"] == "needs_login")
        })
        .await;
        let kept_queued = store
            .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{auth_id}"))
            .unwrap();
        assert_eq!(kept_queued["state"], "queued");

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("wechat test timed out");
}

// ── 2. WeCom Tests ───────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wecom_put_settings_ws_subscribe_pairing_outbox_chunking_ratelimit_and_kicked() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        store.seed_router_and_conversation(&routes, 1, "router-u1");

        // 1. PUT /api/v4/channels/wecom saves credentials & enables account
        let principal = admin_principal(1);
        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/wecom",
            None,
            &json_headers(),
            br#"{"appId":"aib-wecom-1","secret":"wecom-secret-xyz","enabled":true}"#,
            Some(&principal),
            "req-wecom-put",
        )
        .await
        .expect("handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(status, 200, "PUT wecom must succeed: {body}");
        assert_eq!(body["data"]["enabled"], true);
        let pairing_code = body["data"]["pairingCode"]
            .as_str()
            .expect("pairing code generated")
            .to_owned();
        assert!(!pairing_code.is_empty());

        // 2. Start loopback mock WeCom WebSocket server
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        let received_sends = Arc::new(Mutex::new(Vec::<Value>::new()));
        let ping_seen = Arc::new(AtomicBool::new(false));
        let trigger_kick = Arc::new(tokio::sync::Notify::new());
        let rate_limit_next = Arc::new(AtomicBool::new(false));

        let sends_srv = Arc::clone(&received_sends);
        let ping_srv = Arc::clone(&ping_seen);
        let kick_srv = Arc::clone(&trigger_kick);
        let rl_srv = Arc::clone(&rate_limit_next);
        let ws_notify = Arc::clone(&store.changed);
        let code_for_srv = pairing_code.clone();

        let ws_server = crate::spawn_task(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            // Expect aibot_subscribe
            let sub_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let sub: Value = serde_json::from_str(&sub_raw).unwrap();
            assert_eq!(sub["cmd"], "aibot_subscribe");
            assert_eq!(sub["body"]["bot_id"], "aib-wecom-1");
            assert_eq!(sub["body"]["secret"], "wecom-secret-xyz");
            let req_id = sub["headers"]["req_id"].as_str().unwrap();
            ws.send(Message::Text(
                json!({"headers": {"req_id": req_id}, "errcode": 0, "errmsg": "ok"}).to_string().into(),
            ))
            .await
            .unwrap();

            // Send pairing code private message
            ws.send(Message::Text(
                json!({
                    "cmd": "aibot_msg_callback",
                    "body": {
                        "msgid": "wc-pair-1",
                        "chattype": "single",
                        "from": { "userid": "alice_wecom" },
                        "msgtype": "text",
                        "text": { "content": code_for_srv }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            let mut sent_command = false;
            loop {
                tokio::select! {
                    biased;
                    _ = kick_srv.notified() => {
                        ws.send(Message::Text(
                            json!({
                                "cmd": "aibot_event_callback",
                                "body": { "event": { "eventtype": "disconnected_event" } }
                            })
                            .to_string()
                            .into(),
                        ))
                        .await
                        .unwrap();
                        let _ = ws.close(None).await;
                        break;
                    }
                    msg = ws.next() => {
                        let Some(Ok(frame)) = msg else { break };
                        let Message::Text(raw) = frame else { continue };
                        let val: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                        let cmd = val["cmd"].as_str().unwrap_or("");
                        let rid = val.pointer("/headers/req_id").and_then(Value::as_str).unwrap_or("");
                        if cmd == "ping" {
                            ping_srv.store(true, Ordering::Release);
                            ws_notify.notify_waiters();
                            let _ = ws.send(Message::Text(
                                json!({"cmd": "pong", "headers": {"req_id": rid}, "errcode": 0}).to_string().into(),
                            )).await;
                        } else if cmd == "aibot_send_msg" {
                            sends_srv.lock().unwrap().push(val.clone());
                            ws_notify.notify_waiters();
                            let errcode = if rl_srv.swap(false, Ordering::AcqRel) {
                                45009
                            } else {
                                0
                            };
                            let _ = ws.send(Message::Text(
                                json!({"headers": {"req_id": rid}, "errcode": errcode, "errmsg": if errcode == 0 { "ok" } else { "rate limited" }}).to_string().into(),
                            )).await;
                            // Once pairing confirmation arrived, send an owner command + duplicate!
                            if !sent_command {
                                sent_command = true;
                                let cmd_msg = json!({
                                    "cmd": "aibot_msg_callback",
                                    "body": {
                                        "msgid": "wc-cmd-1",
                                        "chattype": "single",
                                        "from": { "userid": "alice_wecom" },
                                        "msgtype": "text",
                                        "text": { "content": "run nightly report" }
                                    }
                                })
                                .to_string();
                                let _ = ws.send(Message::Text(cmd_msg.clone().into())).await;
                                // Duplicate delivery tests C1 CAS dedup
                                let _ = ws.send(Message::Text(cmd_msg.into())).await;
                            }
                        }
                    }
                }
            }
        });

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                wecom_ws_url: Some(format!("ws://127.0.0.1:{ws_port}")),
                wecom_heartbeat: Some(Duration::from_millis(80)),
                ..Default::default()
            },
        );

        // Wait for subscribe -> connected, heartbeat ping, pairing bind, and owner command turn!
        wait_until(&store.changed, Duration::from_secs(5), || {
            let acc = store.get_record(CHANNELS_NAMESPACE, "u1/account/wecom");
            let paired = acc
                .as_ref()
                .is_some_and(|a| a["identity"]["uid"] == "alice_wecom" && a["pairing"].is_null());
            paired && ping_seen.load(Ordering::Acquire) && store.turn_create_pairs().len() == 1
        })
        .await;

        let acc = store.get_record(CHANNELS_NAMESPACE, "u1/account/wecom").unwrap();
        assert_eq!(acc["status"]["state"], "connected");
        let cmd_thread = acc["commandChat"].as_str().unwrap().to_owned();
        assert!(cmd_thread.starts_with("wecom:uid:"));

        // Pairing confirmation must have been delivered over WS
        {
            let sends = received_sends.lock().unwrap();
            assert!(
                sends.iter().any(|s| s["body"]["markdown"]["content"]
                    .as_str()
                    .is_some_and(|t| t == PAIRED_TEXT)),
                "pairing confirmation missing in WS sends: {sends:?}"
            );
        }

        // Verify C1 dedup: only 1 turn admitted despite duplicate wc-cmd-1 frame
        let pairs = store.turn_create_pairs();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0]["input_projection"]["origin"]["channel"]["channel"], "wecom");

        // Test long markdown chunking (>20480 bytes splits cleanly into 2+ frames)
        let before_chunks = received_sends.lock().unwrap().len();
        let long_text = "a".repeat(25_000);
        let chunk_item = enqueue_outbox_item(
            &routes,
            1,
            &cmd_thread,
            &long_text,
            "idem-wecom-long",
            json!({"kind": "router_reply", "conversationId": "router-u1", "turnId": "t-long"}),
            "owner",
        )
        .await
        .unwrap();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{chunk_item}"))
                .is_some_and(|v| v["state"] == "sent")
        })
        .await;
        assert!(
            received_sends.lock().unwrap().len() >= before_chunks + 2,
            "25KB markdown must split across at least 2 WeCom frames"
        );

        // Test WeCom 45009 rate limit keeps item `queued` with `notBeforeMs` (never `failed`)
        rate_limit_next.store(true, Ordering::Release);
        let rl_item = enqueue_outbox_item(
            &routes,
            1,
            &cmd_thread,
            "rate limited test",
            "idem-wecom-rl",
            json!({"kind": "router_reply", "conversationId": "router-u1", "turnId": "t-rl"}),
            "owner",
        )
        .await
        .unwrap();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{rl_item}"))
                .is_some_and(|v| v["notBeforeMs"].as_i64().is_some_and(|ts| ts > 0))
        })
        .await;
        let rl_rec = store
            .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{rl_item}"))
            .unwrap();
        assert_eq!(rl_rec["state"], "queued");

        // Trigger disconnected_event -> kicked
        trigger_kick.notify_one();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, "u1/account/wecom")
                .is_some_and(|v| v["status"]["state"] == "kicked")
        })
        .await;

        supervisor.stop().await;
        let _ = ws_server.await;
    })
    .await
    .expect("wecom test timed out");
}

// ── 3. QQ Bot Tests ──────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_put_probes_oauth_and_ws_gateway_handles_pairing_passive_reply_and_fatal_close() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let (_dir, base_routes) = setup_routes(Arc::clone(&store));

        // Mock QQ WS gateway
        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        let ws_url = format!("ws://127.0.0.1:{ws_port}");

        // Mock QQ HTTP OpenAPI + OAuth token endpoint
        let sent_qq_msgs = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let expire_next_passive = Arc::new(AtomicBool::new(false));
        let sent_ref = Arc::clone(&sent_qq_msgs);
        let expire_ref = Arc::clone(&expire_next_passive);
        let ws_url_for_http = ws_url.clone();

        let (http_base, http_server) =
            spawn_mock_http_server(Arc::clone(&store.changed), move |_method, path, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if path == "/app/getAppAccessToken" {
                    if parsed["clientSecret"] == "qq-good-secret" {
                        return (
                            200,
                            json!({"access_token": "qq-tok-123", "expires_in": "7200"}),
                        );
                    }
                    return (401, json!({"message": "invalid clientSecret"}));
                }
                if path == "/gateway" {
                    return (200, json!({"url": ws_url_for_http}));
                }
                if path.starts_with("/v2/users/") && path.ends_with("/messages") {
                    sent_ref
                        .lock()
                        .unwrap()
                        .push((path.to_owned(), parsed.clone()));
                    if parsed.get("msg_id").is_some() && expire_ref.swap(false, Ordering::AcqRel) {
                        return (400, json!({"code": 40034005, "message": "passive expired"}));
                    }
                    return (
                        200,
                        json!({"id": format!("qq-sent-{}", sent_ref.lock().unwrap().len())}),
                    );
                }
                (404, json!({}))
            })
            .await;

        let endpoints = QQEndpoints {
            token_url: format!("{http_base}/app/getAppAccessToken"),
            api_base: http_base.clone(),
        };
        let routes = base_routes.with_qq_endpoints(endpoints.clone());
        store.seed_router_and_conversation(&routes, 1, "router-u1");
        let principal = admin_principal(1);

        // 1. Bad QQ secret fails live OAuth probe with auth_failed (400)
        let bad_resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/qq",
            None,
            &json_headers(),
            br#"{"appId":"1020001","secret":"wrong-secret","enabled":true}"#,
            Some(&principal),
            "req-qq-bad",
        )
        .await
        .expect("handled");
        let (bad_status, bad_body) = read_http_response(bad_resp).await;
        assert_eq!(bad_status, 400, "bad secret must fail auth: {bad_body}");
        assert_eq!(bad_body["code"], "auth_failed");

        // 2. Valid QQ secret succeeds live OAuth probe & saves account
        let ok_resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/qq",
            None,
            &json_headers(),
            br#"{"appId":"1020001","secret":"qq-good-secret","enabled":true}"#,
            Some(&principal),
            "req-qq-ok",
        )
        .await
        .expect("handled");
        let (ok_status, ok_body) = read_http_response(ok_resp).await;
        assert_eq!(ok_status, 200, "valid QQ secret must succeed: {ok_body}");
        assert_eq!(ok_body["data"]["enabled"], true);
        let pairing_code = ok_body["data"]["pairingCode"].as_str().unwrap().to_owned();

        // 3. Drive mock QQ WS gateway: HELLO -> Identify -> READY -> Pairing -> Fatal close 4914
        let trigger_fatal = Arc::new(tokio::sync::Notify::new());
        let fatal_srv = Arc::clone(&trigger_fatal);
        let code_for_ws = pairing_code.clone();
        let ws_server = crate::spawn_task(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();

            ws.send(Message::Text(
                json!({"op": 10, "d": {"heartbeat_interval": 30000}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let ident_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let ident: Value = serde_json::from_str(&ident_raw).unwrap();
            assert_eq!(ident["op"], 2);
            assert_eq!(ident["d"]["token"], "QQBot qq-tok-123");

            ws.send(Message::Text(
                json!({"op": 0, "s": 1, "t": "READY", "d": {"session_id": "qq-sess-1"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            // Send C2C pairing message (fresh timestamp within 5-min passive window)
            let now_rfc3339 = chrono::Utc::now().to_rfc3339();
            ws.send(Message::Text(
                json!({
                    "op": 0,
                    "s": 2,
                    "t": "C2C_MESSAGE_CREATE",
                    "d": {
                        "id": "qq-msg-pair-1",
                        "content": code_for_ws,
                        "timestamp": now_rfc3339,
                        "author": { "user_openid": "qq-user-openid-1" }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();

            fatal_srv.notified().await;
            let _ = ws
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Library(4914),
                    reason: "bot offline".into(),
                })))
                .await;
            let _ = ws.close(None).await;
        });

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                qq_endpoints: Some(endpoints),
                qq_heartbeat: Some(Duration::from_secs(30)),
                ..Default::default()
            },
        );

        // Wait for READY -> connected, pairing bind, and passive reply confirmation!
        wait_until(&store.changed, Duration::from_secs(5), || {
            let paired = store
                .get_record(CHANNELS_NAMESPACE, "u1/account/qq")
                .is_some_and(|a| {
                    a["status"]["state"] == "connected"
                        && a["identity"]["uid"] == "qq-user-openid-1"
                        && a["pairing"].is_null()
                });
            paired && !sent_qq_msgs.lock().unwrap().is_empty()
        })
        .await;

        let cmd_thread = store
            .get_record(CHANNELS_NAMESPACE, "u1/account/qq")
            .unwrap()["commandChat"]
            .as_str()
            .unwrap()
            .to_owned();
        {
            let sent = sent_qq_msgs.lock().unwrap();
            assert_eq!(sent[0].0, "/v2/users/qq-user-openid-1/messages");
            assert_eq!(sent[0].1["msg_id"], "qq-msg-pair-1");
            assert!(
                sent[0].1["msg_seq"].as_i64().is_some_and(|n| n > 0),
                "expected positive deterministic qq_msg_seq: {}",
                sent[0].1
            );
            assert_eq!(sent[0].1["content"], PAIRED_TEXT);
        }

        // Enqueue another reply while passiveExpired returns 40054005 -> must auto-fallback to active send!
        expire_next_passive.store(true, Ordering::Release);
        let fallback_id = enqueue_outbox_item(
            &routes,
            1,
            &cmd_thread,
            "active fallback after passive expired",
            "idem-qq-fallback",
            json!({"kind": "router_reply", "conversationId": "router-u1", "turnId": "t-qq-fb"}),
            "owner",
        )
        .await
        .unwrap();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, &format!("u1/outbox/{fallback_id}"))
                .is_some_and(|v| v["state"] == "sent")
        })
        .await;
        {
            let sent = sent_qq_msgs.lock().unwrap();
            let last = &sent.last().unwrap().1;
            assert!(
                last.get("msg_id").is_none(),
                "passiveExpired fallback must omit msg_id: {last}"
            );
            assert_eq!(last["content"], "active fallback after passive expired");
        }

        // Trigger fatal close 4914 -> account transitions to `needs_login`
        trigger_fatal.notify_one();
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, "u1/account/qq")
                .is_some_and(|v| v["status"]["state"] == "needs_login")
        })
        .await;

        supervisor.stop().await;
        let _ = ws_server.await;
        http_server.stop().await;
    })
    .await
    .expect("qq test timed out");
}

// ── 4. GitHub Pending Event Delivery, Multi-Owner & Feishu Honesty ───────────

#[tokio::test]
async fn github_pending_events_drain_to_subscriber_and_append_router_observation() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        // Use non-default owner 7 to verify multi-owner support everywhere!
        store.seed_router_and_conversation(&routes, 7, "router-u7");
        store.seed_conversation(
            "sub-conv-7",
            json!({
                "conv_id": "sub-conv-7",
                "metadata": { "rev": 1, "settings": { "model": "test-model" } }
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u7/account/github",
            json!({
                "channel": "github",
                "enabled": true,
                "identity": { "uid": "42", "login": "owner-gh" },
            }),
        );
        let thread = "github:acme/tofu#99";
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u7/thread/{thread}"),
            json!({
                "key": thread,
                "kind": "issue",
                "title": "Fix channels",
                "mode": "watch",
                "subscribers": ["sub-conv-7"],
            }),
        );
        let ext_id = "100500";
        let order = tofu_channels_router::channels::model::order_key(ext_id).unwrap();
        let event_key = format!("u7/event/{thread}/{order}");
        store.seed_record(
            CHANNELS_NAMESPACE,
            &event_key,
            json!({
                "eventId": format!("{thread}/{ext_id}"),
                "thread": thread,
                "externalId": ext_id,
                "senderId": "999",
                "senderName": "contributor",
                "senderKind": "user",
                "text": "Please review PR #99",
                "sentAtMs": 1700000010000i64,
                "disposition": "candidate",
                "state": "pending",
                "deliveries": [],
                "mentionedIds": [],
                "mentionsAll": false,
            }),
        );

        let routed = drain_pending_github_events(&routes, 7).await.unwrap();
        assert_eq!(routed, 1);

        // Verify subscriber received non-human virtual_user turn WITHOUT dispatch_principal
        let pairs = store.turn_create_pairs();
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0]["conversation_id"], "sub-conv-7");
        assert_eq!(pairs[0]["input_actor"], "virtual_user");
        assert!(
            !pairs[0].contains_key("dispatch_principal"),
            "virtual_user turn must omit dispatch_principal"
        );
        assert_eq!(
            pairs[0]["input_projection"]["origin"]["channel"]["channel"],
            "github"
        );

        // Verify event marked `routed` with BOTH subscriber turn receipt & router observation receipt!
        let ev = store.get_record(CHANNELS_NAMESPACE, &event_key).unwrap();
        assert_eq!(ev["state"], "routed");
        let deliveries = ev["deliveries"].as_array().unwrap();
        assert!(deliveries
            .iter()
            .any(|d| d["conversationId"] == "sub-conv-7" && d["kind"] == "turn"));
        assert!(deliveries
            .iter()
            .any(|d| d["conversationId"] == "router-u7" && d["kind"] == "observation"));

        // Verify Global Router project mailbox actually received the non-waking observation!
        let mailbox_ns = tofu_turn_lifecycle::project_mailbox_write::mailbox_namespace();
        let mailbox_keys = store.list_keys_with_prefix(mailbox_ns, "");
        assert!(
            !mailbox_keys.is_empty(),
            "router observation must be written to {mailbox_ns}"
        );

        // Verify watermark advanced
        let th = store
            .get_record(CHANNELS_NAMESPACE, &format!("u7/thread/{thread}"))
            .unwrap();
        assert_eq!(th["watermark"], ext_id);
    })
    .await
    .expect("github drain test timed out");
}

#[test]
fn parse_account_key_discovers_multiple_owners_and_ignores_unrelated_keys() {
    assert_eq!(
        parse_account_key("u1/account/wechat"),
        Some((1, "wechat".to_owned()))
    );
    assert_eq!(
        parse_account_key("u7/account/wecom"),
        Some((7, "wecom".to_owned()))
    );
    assert_eq!(
        parse_account_key("u42/account/qq"),
        Some((42, "qq".to_owned()))
    );
    assert_eq!(
        parse_account_key("u99/account/github"),
        Some((99, "github".to_owned()))
    );
    assert_eq!(parse_account_key("u0/account/wechat"), None);
    assert_eq!(parse_account_key("u1/account/dx"), None);
    assert_eq!(parse_account_key("u1/thread/wechat:uid:abc"), None);
}

#[tokio::test]
async fn feishu_status_and_server_config_report_honest_runtime_unavailable() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        let cfg_path = routes.config_dir().join("server_config.json");
        std::fs::write(
            &cfg_path,
            serde_json::to_vec(&json!({
                "feishu": {
                    "enabled": true,
                    "app_id": "cli_test_9999",
                    "app_secret": "sec_test",
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let principal = admin_principal(1);
        let resp = crate::routes::config_surface::handle(
            &routes,
            &Method::GET,
            "/api/v4/feishu/status",
            None,
            &HeaderMap::new(),
            b"",
            None,
            Some(&principal),
            "req-feishu-status",
        )
        .await
        .expect("handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(status, 200);
        assert_eq!(body["data"]["status"]["state"], "runtime_unavailable");
        let detail = body["data"]["status"]["detail"].as_str().unwrap_or("");
        assert!(
            detail.contains("not enabled on this server"),
            "unexpected feishu detail: {detail}"
        );
        assert!(
            !detail.contains("save the settings again"),
            "misleading retry prompt must be removed: {detail}"
        );

        let cfg_resp = crate::routes::server_config::handle(
            &routes,
            &Method::GET,
            "/api/v4/server-config",
            None,
            &HeaderMap::new(),
            b"",
            Some(&principal),
            "req-srv-cfg",
        )
        .await
        .expect("handled");
        let (cfg_status, cfg_body) = read_http_response(cfg_resp).await;
        assert_eq!(cfg_status, 200);
        assert_eq!(
            cfg_body["data"]["feishu"]["status"]["state"],
            "runtime_unavailable"
        );
        assert!(cfg_body["data"]["feishu"]["status"]["detail"]
            .as_str()
            .unwrap_or("")
            .contains("not enabled on this server"));
    })
    .await
    .expect("feishu status test timed out");
}

#[tokio::test]
async fn bot_batch_empty_messages_and_qq_probe_error_handling_are_clean() {
    let store = MockChannelStore::new();
    let (_dir, routes) = setup_routes(Arc::clone(&store));
    let report = ingest_bot_batch(&routes, 1, "wecom", &[], None)
        .await
        .unwrap();
    assert_eq!(report.recorded, 0);
    let unreachable = qq_bridge::probe_credentials(
        "1020001",
        "sec",
        None,
        Some(&QQEndpoints {
            token_url: "http://127.0.0.1:1/app/getAppAccessToken".to_owned(),
            api_base: "http://127.0.0.1:1".to_owned(),
        }),
    )
    .await;
    assert!(matches!(
        unreachable,
        Err(qq_bridge::QQProbeError::Unavailable(_))
    ));
    // Also verify InboundMessage normalization rejects empty IDs cleanly
    assert!(InboundMessage::from_wechat_normalized(&json!({})).is_none());
    assert!(InboundMessage::from_wecom_normalized(&json!({})).is_none());
    assert!(InboundMessage::from_qq_normalized(&json!({})).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supervisor_enables_periodic_outbox_tick_after_post_startup_account_enable() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        store.seed_router_and_conversation(&routes, 1, "router-u1");

        crate::routes::fernet::vault_set_entry(
            &routes.config_dir(),
            "channel.u1.wechat.token.late",
            "wx-late-token",
            None,
        )
        .ok()
        .expect("vault set");
        let encoded_peer = tofu_channels_router::channels::model::bot_encode("wx-late").unwrap();
        let cmd_thread = format!("wechat:uid:{encoded_peer}");

        // Seed account DISABLED at supervisor startup so `has_enabled` starts `false`.
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/account/wechat",
            json!({
                "channel": "wechat",
                "enabled": false,
                "appId": "wx-bot-late",
                "apiBaseUrl": "https://custom.weixin.qq.com",
                "credential": { "name": "channel.u1.wechat.token.late", "managed": true },
                "identity": { "uid": "wx-late", "name": "Owner" },
                "commandChat": cmd_thread,
                "status": { "state": "disabled" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u1/thread/{cmd_thread}"),
            json!({
                "thread": cmd_thread,
                "botReply": { "contextToken": "ctx-late-1" },
            }),
        );

        let sent_payloads = Arc::new(Mutex::new(Vec::<Value>::new()));
        let getupdates_seen = Arc::new(AtomicBool::new(false));
        let sp = Arc::clone(&sent_payloads);
        let gu = Arc::clone(&getupdates_seen);
        let (base_url, http_server) =
            spawn_mock_http_server(Arc::clone(&store.changed), move |_method, path, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if path.ends_with("/ilink/bot/getupdates") {
                    gu.store(true, Ordering::Release);
                    return (
                        299,
                        json!({ "ret": 0, "get_updates_buf": "cur-late", "msgs": [] }),
                    );
                }
                if path.ends_with("/ilink/bot/sendmessage") {
                    sp.lock().unwrap().push(parsed);
                    return (200, json!({ "ret": 0 }));
                }
                (404, json!({}))
            })
            .await;

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                wechat_api_base: Some(base_url.clone()),
                ..Default::default()
            },
        );
        // Wait deterministically for the startup discovery pass to inspect the disabled account.
        wait_until(&store.changed, Duration::from_secs(5), || {
            store.account_reads() >= 1
        })
        .await;

        // Enable WeChat AFTER supervisor startup via the HTTP route (triggers config_wake).
        let principal = admin_principal(1);
        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/wechat",
            None,
            &json_headers(),
            br#"{"enabled":true}"#,
            Some(&principal),
            "req-enable-post-startup",
        )
        .await
        .expect("handled");
        let (status, _) = read_http_response(resp).await;
        assert_eq!(status, 200);

        // Wait deterministically for the reconcile pass to apply live `current_accounts`
        // and launch the WeChat session (observed via the first `/ilink/bot/getupdates`).
        wait_until(&store.changed, Duration::from_secs(5), || {
            getupdates_seen.load(Ordering::Acquire)
        })
        .await;

        // Simulate a cross-process outbox write WITHOUT calling `channel_outbox_wake()`:
        // ONLY the periodic 1s `outbox_interval.tick()` (guarded by live `has_enabled`)
        // will discover and drain this record.
        let now = crate::routes::now_millis();
        let ob_id = "ob-late-tick-1";
        let outbox_key = format!("u1/outbox/{ob_id}");
        let active_key = format!("u1/outbox-active/{cmd_thread}/{:020}-{ob_id}", 1);
        store.seed_record(
            CHANNELS_NAMESPACE,
            &outbox_key,
            json!({
                "id": ob_id,
                "thread": cmd_thread,
                "state": "queued",
                "text": "hello after post-startup enable",
                "deliveryText": "hello after post-startup enable",
                "deliveryTextReady": true,
                "textChunks": ["hello after post-startup enable"],
                "chunksSent": 0,
                "queueSeq": 1,
                "attempts": 0,
                "createdAtMs": now,
                "updatedAtMs": now,
                "idempotencyKey": "idem-late-tick-1",
                "origin": { "kind": "router_reply", "conversationId": "router-u1" },
                "initiator": "owner",
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &active_key,
            json!({
                "itemId": ob_id,
            }),
        );

        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, &outbox_key)
                .is_some_and(|v| v["state"] == "sent")
                && !sent_payloads.lock().unwrap().is_empty()
        })
        .await;

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("post-startup enable supervisor test timed out");
}
