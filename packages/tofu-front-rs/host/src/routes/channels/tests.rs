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

        // Wait for subscribe -> connected, heartbeat ping, pairing bind, owner command turn,
        // AND its non-blocking command receipt so the outbox is drained before chunk/rate-limit tests.
        wait_until(&store.changed, Duration::from_secs(5), || {
            let acc = store.get_record(CHANNELS_NAMESPACE, "u1/account/wecom");
            let paired = acc
                .as_ref()
                .is_some_and(|a| a["identity"]["uid"] == "alice_wecom" && a["pairing"].is_null());
            let receipt_sent = received_sends.lock().unwrap().iter().any(|s| {
                s["body"]["markdown"]["content"]
                    .as_str()
                    .is_some_and(|t| t.contains("总负责人正在处理"))
            });
            paired
                && ping_seen.load(Ordering::Acquire)
                && store.turn_create_pairs().len() == 1
                && receipt_sent
                && store
                    .list_keys_with_prefix(CHANNELS_NAMESPACE, "u1/outbox-active/")
                    .is_empty()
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
async fn github_repo_rules_http_update_and_drain_inherit_watch_mode_and_draft_reply_policy() {
    use http::StatusCode;

    let store = MockChannelStore::new();
    let (_dir, routes) = setup_routes(Arc::clone(&store));
    store.seed_router_and_conversation(&routes, 7, "router-u7");
    store.seed_record(
        CHANNELS_NAMESPACE,
        "u7/account/github",
        json!({
            "enabled": true,
            "identity": {"uid": "88258534", "mis": "rangehow", "name": "Rangehow"},
            "status": {"state": "connected", "detail": "", "updatedAtMs": 1000, "connectedAtMs": 1000},
            "credential": {"name": "channel.u7.github.token", "managed": true}
        }),
    );

    let principal = admin_principal(7);
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/json"),
    );

    // PUT /api/v4/channels/github with pure repoRules succeeds without network probe.
    let body = serde_json::to_vec(&json!({
        "repoRules": [
            {"repo": "NiuTrans/ToFu", "mode": "watch", "replyPolicy": "draft"}
        ]
    }))
    .unwrap();
    let put_resp = super::handle(
        &routes,
        &Method::PUT,
        "/api/v4/channels/github",
        None,
        &headers,
        &body,
        Some(&principal),
        "req-repo-rules",
    )
    .await
    .expect("PUT /api/v4/channels/github handled");
    assert_eq!(put_resp.status(), StatusCode::OK);
    let put_bytes = put_resp.into_body().collect().await.unwrap().to_bytes();
    let put_json: Value = serde_json::from_slice(&put_bytes).unwrap();
    assert_eq!(
        put_json["data"]["repoRules"],
        json!([{"repo": "niutrans/tofu", "mode": "watch", "replyPolicy": "draft"}])
    );

    // Seed an unmentioned pending GitHub event on a thread with NO per-thread override.
    let thread = "github:niutrans/tofu#8";
    let ext_id = "1700000010100000000000000000008";
    let order = tofu_channels_router::channels::model::order_key(ext_id).unwrap();
    let event_key = format!("u7/event/{thread}/{order}");
    store.seed_record(
        CHANNELS_NAMESPACE,
        &format!("u7/thread/{thread}"),
        json!({"key": thread, "kind": "issue", "title": "source_guard update", "subscribers": []}),
    );
    store.seed_record(
        CHANNELS_NAMESPACE,
        &event_key,
        json!({
            "eventId": format!("{thread}/{ext_id}"),
            "thread": thread,
            "externalId": ext_id,
            "senderId": "85137475",
            "senderName": "Jikjii",
            "senderKind": "user",
            "text": "marginlab.ai no longer serves tests",
            "sentAtMs": 1700000010000i64,
            "disposition": "candidate",
            "state": "pending",
            "deliveries": [],
            "mentionedIds": [],
            "mentionsAll": false,
        }),
    );

    let routed = drain_pending_github_events(&routes, 7).await.unwrap();
    assert_eq!(
        routed, 1,
        "unmentioned event must route under repo watch rule"
    );
    let pairs = store.turn_create_pairs();
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0]["conversation_id"], "router-u7");
    let content = pairs[0]["input_projection"]["content"]
        .as_str()
        .unwrap_or("");
    assert!(
        content.contains("mode=\"watch\"") && content.contains("reply_policy=\"draft\""),
        "delivered channel-thread projection must carry inherited watch + draft: {content}"
    );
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

async fn spawn_mock_http_server_with_headers<F>(
    activity_notify: Arc<tokio::sync::Notify>,
    handler: F,
) -> (String, MockHttpHandle)
where
    F: Fn(&str, &str, &BTreeMap<String, String>, &[u8]) -> (u16, Value) + Send + Sync + 'static,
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
                let mut hdrs = BTreeMap::new();
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        hdrs.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                    }
                }
                let content_len: usize = hdrs
                    .get("content-length")
                    .and_then(|v| v.parse().ok())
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
                let (mut status, json_body) = h(method, path, &hdrs, body);
                conn_activity.notify_waiters();
                if status == 299 {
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
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    429 => "Too Many Requests",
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

#[tokio::test]
async fn channels_registry_endpoint_returns_active_channels_and_marks_dx_retired() {
    let store = MockChannelStore::new();
    let (_dir, routes) = setup_routes(Arc::clone(&store));
    let principal = admin_principal(1);

    let resp = super::handle(
        &routes,
        &Method::GET,
        "/api/v4/channels/registry",
        None,
        &HeaderMap::new(),
        b"",
        Some(&principal),
        "req-reg-active",
    )
    .await
    .expect("registry handled");
    let (status, body) = read_http_response(resp).await;
    assert_eq!(status, 200);
    let items = body["data"]["channels"].as_array().unwrap();
    let names: Vec<&str> = items.iter().filter_map(|c| c["channel"].as_str()).collect();
    for expected in [
        "feishu", "wecom", "qq", "wechat", "telegram", "webhook", "github",
    ] {
        assert!(
            names.contains(&expected),
            "registry missing active channel {expected}: {names:?}"
        );
    }
    assert!(
        !names.contains(&"dx"),
        "retired dx must be excluded by default: {names:?}"
    );
    let feishu = items.iter().find(|c| c["channel"] == "feishu").unwrap();
    assert_eq!(feishu["renderFormat"], "feishu_card");
    assert_eq!(feishu["supportsCards"], true);
    assert_eq!(feishu["botChannel"], true);

    let resp_all = super::handle(
        &routes,
        &Method::GET,
        "/api/v4/channels/registry",
        Some("include_retired=true"),
        &HeaderMap::new(),
        b"",
        Some(&principal),
        "req-reg-all",
    )
    .await
    .expect("registry all handled");
    let (status_all, body_all) = read_http_response(resp_all).await;
    assert_eq!(status_all, 200);
    let dx = body_all["data"]["channels"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["channel"] == "dx")
        .expect("dx present with include_retired=true");
    assert_eq!(dx["retired"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feishu_first_class_probe_card_send_token_refresh_and_inbound_challenge() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let token_issuance = Arc::new(AtomicUsize::new(0));
        let sent_cards = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let tok_c = Arc::clone(&token_issuance);
        let cards_c = Arc::clone(&sent_cards);
        let (base_url, http_server) = spawn_mock_http_server_with_headers(
            Arc::clone(&store.changed),
            move |_method, path, hdrs, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if path.ends_with("/auth/v3/tenant_access_token/internal") {
                    let n = tok_c.fetch_add(1, Ordering::AcqRel) + 1;
                    if parsed["app_secret"] != "sec-feishu-ok" {
                        return (200, json!({ "code": 10003, "msg": "invalid app_secret" }));
                    }
                    return (
                        200,
                        json!({ "code": 0, "tenant_access_token": format!("fs-tok-{n}"), "expire": 7200 }),
                    );
                }
                if path.starts_with("/im/v1/messages") {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    let mut guard = cards_c.lock().unwrap();
                    if guard.is_empty() {
                        // First send simulates token expiry (99991663) to prove transparent refresh.
                        guard.push((auth, json!({"expired": true})));
                        return (200, json!({ "code": 99991663, "msg": "token expired" }));
                    }
                    guard.push((auth, parsed));
                    return (
                        200,
                        json!({ "code": 0, "data": { "message_id": "om_feishu_sent_1" } }),
                    );
                }
                (404, json!({}))
            },
        )
        .await;

        let endpoints = super::feishu_bridge::FeishuEndpoints {
            api_base: base_url.clone(),
        };
        let (_dir, base_routes) = setup_routes(Arc::clone(&store));
        let routes = base_routes.with_feishu_endpoints(endpoints.clone());
        store.seed_router_and_conversation(&routes, 1, "router-fs");
        let principal = admin_principal(1);

        // Save Feishu credentials via first-class PUT /api/v4/channels/feishu (runs live probe).
        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/feishu",
            None,
            &json_headers(),
            br#"{"appId":"cli_fs_1","secret":"sec-feishu-ok","enabled":true}"#,
            Some(&principal),
            "req-fs-put",
        )
        .await
        .expect("feishu put handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(status, 200, "feishu PUT failed: {body}");
        let pairing_code = body["data"]["pairingCode"]
            .as_str()
            .expect("pairing code generated")
            .to_owned();

        // Inbound url_verification challenge returns exact challenge when authenticated
        // via X-Lark-Signature (public callback, no Bearer PAT required).
        let ch_body = br#"{"type":"url_verification","challenge":"verify-token-99"}"#;
        let ch_sig = tofu_channels_router::channels::protocol_host::sign_feishu_callback(
            "1730000010",
            "nonce-ch",
            "sec-feishu-ok",
            ch_body,
        );
        let mut ch_hdrs = json_headers();
        ch_hdrs.insert(
            http::header::HeaderName::from_static("x-lark-request-timestamp"),
            http::header::HeaderValue::from_static("1730000010"),
        );
        ch_hdrs.insert(
            http::header::HeaderName::from_static("x-lark-request-nonce"),
            http::header::HeaderValue::from_static("nonce-ch"),
        );
        ch_hdrs.insert(
            http::header::HeaderName::from_static("x-lark-signature"),
            http::header::HeaderValue::from_str(&ch_sig).unwrap(),
        );
        let ch_resp = super::handle(
            &routes,
            &Method::POST,
            "/api/v4/channels/feishu/inbound",
            None,
            &ch_hdrs,
            ch_body,
            None,
            "req-fs-challenge",
        )
        .await
        .expect("feishu inbound handled");
        let (ch_status, ch_body) = read_http_response(ch_resp).await;
        assert_eq!(ch_status, 200);
        assert_eq!(ch_body["data"]["challenge"], "verify-token-99");

        // Start supervisor so outbox drains when pairing completes.
        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                feishu_endpoints: Some(endpoints),
                ..Default::default()
            },
        );

        // Inbound im.message.receive_v1 with verification token & app_id pairs owner
        // without requiring a ToFu Bearer PAT.
        let inbound_event = json!({
            "schema": "2.0",
            "header": {
                "event_type": "im.message.receive_v1",
                "app_id": "cli_fs_1",
                "token": "sec-feishu-ok"
            },
            "event": {
                "sender": { "sender_id": { "open_id": "ou_owner_1" } },
                "message": {
                    "message_id": "om_pair_1",
                    "chat_id": "oc_dm_1",
                    "chat_type": "p2p",
                    "message_type": "text",
                    "content": json!({"text": pairing_code}).to_string(),
                    "create_time": "1730000000000"
                }
            }
        });
        let in_resp = super::handle(
            &routes,
            &Method::POST,
            "/api/v4/channels/feishu/inbound",
            None,
            &json_headers(),
            &serde_json::to_vec(&inbound_event).unwrap(),
            None,
            "req-fs-pair",
        )
        .await
        .expect("feishu pair handled");
        let (in_status, _) = read_http_response(in_resp).await;
        assert_eq!(in_status, 200);

        wait_until(&store.changed, Duration::from_secs(5), || {
            sent_cards.lock().unwrap().len() >= 2
        })
        .await;

        let calls = sent_cards.lock().unwrap().clone();
        assert_eq!(calls.len(), 2);
        // Second call must use refreshed token and Interactive Card Schema 2.0 + uuid idempotency.
        assert_ne!(calls[0].0, calls[1].0, "token must have refreshed after 99991663");
        assert_eq!(calls[1].1["msg_type"], "interactive");
        assert_eq!(calls[1].1["receive_id"], "ou_owner_1");
        assert!(calls[1].1["uuid"].as_str().is_some_and(|u| !u.is_empty()));
        assert!(calls[1].1["content"]
            .as_str()
            .unwrap()
            .contains("\"schema\":\"2.0\""));

        let acct = store
            .get_record(CHANNELS_NAMESPACE, "u1/account/feishu")
            .unwrap();
        assert_ne!(acct["status"]["state"], "needs_login");

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("feishu first-class test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn telegram_first_class_probe_long_poll_cursor_and_html_send_with_429_deferral() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let pairing_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let updates_delivered = Arc::new(AtomicBool::new(false));
        let send_calls = Arc::new(Mutex::new(Vec::<Value>::new()));
        let ps = Arc::clone(&pairing_slot);
        let ud = Arc::clone(&updates_delivered);
        let sc = Arc::clone(&send_calls);

        let (base_url, http_server) = spawn_mock_http_server_with_headers(
            Arc::clone(&store.changed),
            move |_method, path, _hdrs, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if path.ends_with("/getMe") {
                    return (
                        200,
                        json!({ "ok": true, "result": { "id": 9001, "username": "tofu_tg_bot" } }),
                    );
                }
                if path.ends_with("/getUpdates") {
                    let code = ps.lock().unwrap().clone();
                    if let Some(code) = code {
                        if !ud.swap(true, Ordering::AcqRel) {
                            return (
                                200,
                                json!({
                                    "ok": true,
                                    "result": [{
                                        "update_id": 700,
                                        "message": {
                                            "message_id": 11,
                                            "date": 1730000000,
                                            "from": { "id": 55501, "first_name": "Alice" },
                                            "chat": { "id": 55501, "type": "private" },
                                            "text": code
                                        }
                                    }]
                                }),
                            );
                        }
                    }
                    return (299, json!({ "ok": true, "result": [] }));
                }
                if path.ends_with("/sendMessage") {
                    let mut calls = sc.lock().unwrap();
                    calls.push(parsed);
                    if calls.len() == 1 {
                        return (
                            429,
                            json!({
                                "ok": false,
                                "error_code": 429,
                                "description": "Too Many Requests: retry after 1",
                                "parameters": { "retry_after": 1 }
                            }),
                        );
                    }
                    return (200, json!({ "ok": true, "result": { "message_id": 888 } }));
                }
                (404, json!({}))
            },
        )
        .await;

        let endpoints = super::telegram_bridge::TelegramEndpoints {
            api_base: base_url.clone(),
        };
        let (_dir, base_routes) = setup_routes(Arc::clone(&store));
        let routes = base_routes.with_telegram_endpoints(endpoints.clone());
        store.seed_router_and_conversation(&routes, 1, "router-tg");
        let principal = admin_principal(1);

        // PUT /api/v4/channels/telegram with only secret auto-discovers @tofu_tg_bot.
        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/telegram",
            None,
            &json_headers(),
            br#"{"secret":"9001:secret-tg","enabled":true}"#,
            Some(&principal),
            "req-tg-put",
        )
        .await
        .expect("tg put handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(status, 200, "telegram PUT failed: {body}");
        assert_eq!(body["data"]["appId"], "@tofu_tg_bot");
        let pairing_code = body["data"]["pairingCode"].as_str().unwrap().to_owned();
        *pairing_slot.lock().unwrap() = Some(pairing_code);

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                telegram_endpoints: Some(endpoints),
                ..Default::default()
            },
        );

        // Wait for pairing, cursor persistence ("701"), 429 deferral, and eventual 200 retry.
        wait_until(&store.changed, Duration::from_secs(8), || {
            let acct = store.get_record(CHANNELS_NAMESPACE, "u1/account/telegram");
            let cursor_ok = acct.as_ref().is_some_and(|a| a["cursor"] == "701");
            let paired_ok = acct.as_ref().is_some_and(|a| {
                a["commandChat"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("telegram:uid:"))
            });
            cursor_ok && paired_ok && send_calls.lock().unwrap().len() >= 2
        })
        .await;

        let calls = send_calls.lock().unwrap().clone();
        assert_eq!(calls[1]["parse_mode"], "HTML");
        assert_eq!(calls[1]["chat_id"], "55501");
        assert!(calls[1]["text"].as_str().unwrap().contains("配对完成"));

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("telegram first-class test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webhook_hmac_signed_outbound_and_verified_inbound() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let store = MockChannelStore::new();
        let received = Arc::new(Mutex::new(Vec::<(BTreeMap<String, String>, Vec<u8>)>::new()));
        let rec_c = Arc::clone(&received);
        let (base_url, http_server) = spawn_mock_http_server_with_headers(
            Arc::clone(&store.changed),
            move |_method, _path, hdrs, body| {
                rec_c.lock().unwrap().push((hdrs.clone(), body.to_vec()));
                (200, json!({ "id": "wh-msg-77" }))
            },
        )
        .await;

        let (_dir, routes) = setup_routes(Arc::clone(&store));
        let routes = routes.with_test_webhook_loopback();
        store.seed_router_and_conversation(&routes, 1, "router-wh");
        let principal = admin_principal(1);
        let secret = "whsec_super_secret_123";
        let target_url = format!("{base_url}/hook");

        let resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/webhook",
            None,
            &json_headers(),
            &serde_json::to_vec(&json!({
                "appId": target_url,
                "secret": secret,
                "enabled": true,
            }))
            .unwrap(),
            Some(&principal),
            "req-wh-put",
        )
        .await
        .expect("webhook put handled");
        let (status, body) = read_http_response(resp).await;
        assert_eq!(status, 200, "webhook PUT failed: {body}");
        let pairing_code = body["data"]["pairingCode"].as_str().unwrap().to_owned();

        let inbound_bytes = serde_json::to_vec(&json!({
            "messageId": "wh-in-1",
            "senderId": "ops-user",
            "peer": "ops-user",
            "kind": "uid",
            "text": pairing_code,
        }))
        .unwrap();

        // Reject invalid HMAC signature with 401.
        let mut bad_hdrs = json_headers();
        bad_hdrs.insert(
            http::header::HeaderName::from_static("x-tofu-signature-256"),
            http::header::HeaderValue::from_static("sha256=deadbeef"),
        );
        let bad_resp = super::handle(
            &routes,
            &Method::POST,
            "/api/v4/channels/webhook/inbound",
            None,
            &bad_hdrs,
            &inbound_bytes,
            None,
            "req-wh-bad-sig",
        )
        .await
        .expect("webhook bad sig handled");
        let (bad_status, _) = read_http_response(bad_resp).await;
        assert_eq!(bad_status, 401);

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                webhook_target_url: Some(target_url.clone()),
                ..Default::default()
            },
        );

        // Accept valid HMAC signature -> pairs owner -> supervisor delivers signed outbound JSON.
        let sig = tofu_channels_router::channels::protocol_host::sign_webhook_payload(
            secret,
            &inbound_bytes,
        );
        let mut ok_hdrs = json_headers();
        ok_hdrs.insert(
            http::header::HeaderName::from_static("x-tofu-signature-256"),
            http::header::HeaderValue::from_str(&sig).unwrap(),
        );
        let ok_resp = super::handle(
            &routes,
            &Method::POST,
            "/api/v4/channels/webhook/inbound",
            None,
            &ok_hdrs,
            &inbound_bytes,
            None,
            "req-wh-ok-sig",
        )
        .await
        .expect("webhook ok sig handled");
        let (ok_status, ok_body) = read_http_response(ok_resp).await;
        assert_eq!(ok_status, 200);
        assert_eq!(ok_body["data"]["ingested"], true);

        wait_until(&store.changed, Duration::from_secs(5), || {
            !received.lock().unwrap().is_empty()
        })
        .await;

        let (out_hdrs, out_bytes) = received.lock().unwrap()[0].clone();
        let out_sig = out_hdrs
            .get("x-tofu-signature-256")
            .expect("outbound HMAC signature header");
        assert!(
            tofu_channels_router::channels::protocol_host::verify_webhook_signature(
                secret, &out_bytes, out_sig
            ),
            "outbound HMAC signature verification failed"
        );
        assert!(out_hdrs
            .get("x-tofu-idempotency-key")
            .is_some_and(|k| !k.is_empty()));
        let out_json: Value = serde_json::from_slice(&out_bytes).unwrap();
        assert_eq!(out_json["channel"], "webhook");
        assert_eq!(out_json["peer"], "ops-user");

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("webhook HMAC test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbox_p4_unknown_holds_thread_without_blind_resend_until_owner_retry_and_protocol_reconcile(
) {
    tokio::time::timeout(Duration::from_secs(20), async {
        let store = MockChannelStore::new();
        let delivered_peers = Arc::new(Mutex::new(Vec::<String>::new()));
        let dp = Arc::clone(&delivered_peers);
        let (base_url, http_server) = spawn_mock_http_server_with_headers(
            Arc::clone(&store.changed),
            move |_method, _path, _hdrs, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if let Some(peer) = parsed["peer"].as_str() {
                    dp.lock().unwrap().push(peer.to_owned());
                }
                (200, json!({ "id": "wh-ok" }))
            },
        )
        .await;

        let (_dir, routes) = setup_routes(Arc::clone(&store));
        let principal = admin_principal(1);
        let peer_a_enc = tofu_channels_router::channels::model::bot_encode("thread-a").unwrap();
        let peer_b_enc = tofu_channels_router::channels::model::bot_encode("thread-b").unwrap();
        let thread_a = format!("webhook:uid:{peer_a_enc}");
        let thread_b = format!("webhook:uid:{peer_b_enc}");

        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/account/webhook",
            json!({
                "channel": "webhook",
                "enabled": true,
                "appId": format!("{base_url}/hook"),
                "identity": { "uid": "owner", "name": "Owner" },
                "status": { "state": "connected" },
            }),
        );

        let now = crate::routes::now_millis();
        // Thread A: item 1 is `unknown`, item 2 is `queued` behind it.
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/outbox/ob-unknown-a1",
            json!({
                "id": "ob-unknown-a1",
                "thread": thread_a,
                "state": "unknown",
                "text": "ambiguous message",
                "queueSeq": 1,
                "attemptAtMs": now,
                "createdAtMs": now,
                "updatedAtMs": now,
                "origin": { "kind": "tool", "conversationId": "", "turnId": "" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u1/outbox-active/{thread_a}/{:020}-ob-unknown-a1", 1),
            json!({ "itemId": "ob-unknown-a1" }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/outbox/ob-queued-a2",
            json!({
                "id": "ob-queued-a2",
                "thread": thread_a,
                "state": "queued",
                "text": "follow-up message",
                "queueSeq": 2,
                "createdAtMs": now,
                "updatedAtMs": now,
                "origin": { "kind": "tool", "conversationId": "", "turnId": "" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u1/outbox-active/{thread_a}/{:020}-ob-queued-a2", 2),
            json!({ "itemId": "ob-queued-a2" }),
        );

        // Thread B: independent `queued` item must NOT be blocked by Thread A's `unknown`.
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/outbox/ob-queued-b1",
            json!({
                "id": "ob-queued-b1",
                "thread": thread_b,
                "state": "queued",
                "text": "independent thread message",
                "queueSeq": 1,
                "createdAtMs": now,
                "updatedAtMs": now,
                "origin": { "kind": "tool", "conversationId": "", "turnId": "" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u1/outbox-active/{thread_b}/{:020}-ob-queued-b1", 1),
            json!({ "itemId": "ob-queued-b1" }),
        );

        // Part 2: also attach a real Node `channel_protocol_v1` stdio adapter for `feishu`
        // declaring `outbound.lookup: true` to test P4 Rung 1 automatic reconciliation.
        let script_dir = tempfile::tempdir().unwrap();
        let adapter_path = script_dir.path().join("lookup_adapter.mjs");
        std::fs::write(
            &adapter_path,
            r#"
import readline from 'node:readline';
const rl = readline.createInterface({ input: process.stdin });
function send(msg) { process.stdout.write(JSON.stringify(msg) + '\n'); }
rl.on('line', (line) => {
  if (!line.trim()) return;
  const req = JSON.parse(line);
  if (req.method === 'initialize') {
    send({
      jsonrpc: '2.0', id: req.id,
      result: {
        protocolVersion: 1,
        adapter: { name: 'lookup-test', version: '1.0.0' },
        capabilities: {
          channel: 'feishu',
          threadKinds: ['uid', 'gid'],
          commandChat: true,
          inbound: { mode: 'push', senderKinds: ['user'], mentions: false, quotes: false, edits: false, recalls: false, attachments: [], echoes: false },
          history: { read: false, threads: false, byMessageId: false },
          outbound: { lookup: true, idempotentResend: 'server', requiresInboundFirst: false, replyWindows: null },
          identities: {
            bot: { notifiesOwner: true, formats: ['plain'], maxTextBytes: 4096, quoteReply: false, markers: false, attachments: {}, rateLimits: [] }
          }
        }
      }
    });
  } else if (req.method === 'lookup') {
    send({
      jsonrpc: '2.0', id: req.id,
      result: { found: true, platformMessageId: 'reconciled-42' }
    });
  } else if (req.method === 'send') {
    send({
      jsonrpc: '2.0', id: req.id,
      result: { intentId: req.params.intentId, status: 'failed', identity: req.params.identity, code: 'should_not_resend', detail: 'blind resend forbidden' }
    });
  } else if (req.method === 'stop') {
    send({ jsonrpc: '2.0', id: req.id, result: { ok: true } });
    process.exit(0);
  }
});
"#,
        )
        .unwrap();

        let proto_handle = super::protocol_bridge::ProtocolAdapterHandle::spawn(
            Arc::clone(&routes),
            1,
            json!(["proto"]),
            tofu_channels_router::channels::protocol_host::StdioAdapterConfig {
                program: "node".to_owned(),
                args: vec![adapter_path.to_string_lossy().into_owned()],
                channel: "feishu".to_owned(),
                account_config: Map::new(),
                secret_env: std::collections::HashMap::new(),
            },
        )
        .await
        .expect("spawn stdio lookup adapter");

        let fs_peer_enc = tofu_channels_router::channels::model::bot_encode("fs-peer").unwrap();
        let fs_thread = format!("feishu:uid:{fs_peer_enc}");
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/account/feishu",
            json!({
                "channel": "feishu",
                "enabled": true,
                "appId": "cli_proto",
                "status": { "state": "connected" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            "u1/outbox/ob-proto-unknown",
            json!({
                "id": "ob-proto-unknown",
                "thread": fs_thread,
                "state": "unknown",
                "text": "reconcile me via lookup",
                "queueSeq": 1,
                "attemptAtMs": now,
                "createdAtMs": now,
                "updatedAtMs": now,
                "origin": { "kind": "tool", "conversationId": "", "turnId": "" },
            }),
        );
        store.seed_record(
            CHANNELS_NAMESPACE,
            &format!("u1/outbox-active/{fs_thread}/{:020}-ob-proto-unknown", 1),
            json!({ "itemId": "ob-proto-unknown" }),
        );

        let mut protocol_handles = std::collections::HashMap::new();
        protocol_handles.insert((1, "feishu".to_owned()), proto_handle);

        let supervisor = start_with_overrides(
            Arc::clone(&routes),
            SupervisorOverrides {
                webhook_target_url: Some(format!("{base_url}/hook")),
                protocol_handles,
                ..Default::default()
            },
        );

        // Wait until Thread B is sent AND Feishu protocol item reconciled `unknown -> sent` via lookup.
        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-queued-b1")
                .is_some_and(|v| v["state"] == "sent")
                && store
                    .get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-proto-unknown")
                    .is_some_and(|v| {
                        v["state"] == "sent" && v["externalId"] == "reconciled-42"
                    })
        })
        .await;

        // Assert Thread A stayed held (`unknown` + `queued`) with ZERO blind resend!
        assert_eq!(
            store.get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-unknown-a1").unwrap()["state"],
            "unknown"
        );
        assert_eq!(
            store.get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-queued-a2").unwrap()["state"],
            "queued"
        );
        assert_eq!(*delivered_peers.lock().unwrap(), vec!["thread-b".to_owned()]);

        // Now owner explicitly confirms retry via POST /api/v4/channels/outbox/ob-unknown-a1/retry.
        let retry_resp = super::handle(
            &routes,
            &Method::POST,
            "/api/v4/channels/outbox/ob-unknown-a1/retry",
            None,
            &HeaderMap::new(),
            b"",
            Some(&principal),
            "req-retry-a1",
        )
        .await
        .expect("retry handled");
        let (retry_status, retry_body) = read_http_response(retry_resp).await;
        assert_eq!(retry_status, 200);
        assert_eq!(retry_body["data"]["state"], "queued");

        wait_until(&store.changed, Duration::from_secs(5), || {
            store
                .get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-unknown-a1")
                .is_some_and(|v| v["state"] == "sent")
                && store
                    .get_record(CHANNELS_NAMESPACE, "u1/outbox/ob-queued-a2")
                    .is_some_and(|v| v["state"] == "sent")
        })
        .await;

        supervisor.stop().await;
        http_server.stop().await;
    })
    .await
    .expect("p4 unknown reconciliation test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qq_bridge_transparent_401_token_refresh_recovery_and_plain_formatting() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let store = MockChannelStore::new();
        let token_calls = Arc::new(AtomicUsize::new(0));
        let send_requests = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
        let tc = Arc::clone(&token_calls);
        let sr = Arc::clone(&send_requests);

        let (base_url, http_server) = spawn_mock_http_server_with_headers(
            Arc::clone(&store.changed),
            move |_method, path, hdrs, body| {
                let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                if path.ends_with("/app/getAppAccessToken") {
                    let n = tc.fetch_add(1, Ordering::AcqRel) + 1;
                    return (
                        200,
                        json!({ "access_token": format!("qq-tok-{n}"), "expires_in": "7200" }),
                    );
                }
                if path.starts_with("/v2/users/") && path.ends_with("/messages") {
                    let auth = hdrs.get("authorization").cloned().unwrap_or_default();
                    let mut guard = sr.lock().unwrap();
                    guard.push((auth.clone(), parsed));
                    if guard.len() == 1 {
                        return (401, json!({ "message": "token expired" }));
                    }
                    return (200, json!({ "id": "qq-sent-after-refresh" }));
                }
                (404, json!({}))
            },
        )
        .await;

        let endpoints = QQEndpoints {
            token_url: format!("{base_url}/app/getAppAccessToken"),
            api_base: base_url.clone(),
        };
        let (_dir, routes) = setup_routes(Arc::clone(&store));
        crate::routes::fernet::vault_set_entry(
            &routes.config_dir(),
            "channel.u1.qq.secret",
            "qq-sec-ok",
            None,
        )
        .ok()
        .expect("vault set");
        let peer_enc = tofu_channels_router::channels::model::bot_encode("qq-u1").unwrap();
        let thread_str = format!("qq:uid:{peer_enc}");
        let account: Map<String, Value> = serde_json::from_value(json!({
            "channel": "qq",
            "enabled": true,
            "appId": "1020001",
            "credential": { "name": "channel.u1.qq.secret", "managed": true },
        }))
        .unwrap();
        let cache = qq_bridge::QQTokenCache::default();

        let outcome = qq_bridge::send_outbox_text(
            &routes,
            1,
            &account,
            &cache,
            &thread_str,
            "uid",
            "qq-u1",
            "### **部署完成**\n- 进度 **100%**",
            "ob-qq-refresh",
            Some(&endpoints),
        )
        .await;

        assert!(
            matches!(
                outcome,
                super::inbound_delivery::SendOutcome::Sent { ref external_id, .. }
                if external_id == "qq-sent-after-refresh"
            ),
            "expected Sent after 401 refresh, got {outcome:?}"
        );
        let reqs = send_requests.lock().unwrap().clone();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].0, "QQBot qq-tok-1");
        assert_eq!(reqs[1].0, "QQBot qq-tok-2");
        let sent_content = reqs[1].1["content"].as_str().unwrap();
        assert!(
            !sent_content.contains("**") && !sent_content.contains("###"),
            "QQ plain-structured output must have zero raw Markdown syntax: {sent_content}"
        );

        http_server.stop().await;
    })
    .await
    .expect("qq 401 refresh test timed out");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn feishu_and_webhook_inbound_public_fail_closed_and_outbound_ssrf_blocked() {
    let store = MockChannelStore::new();
    let (_dir, routes) = setup_routes(Arc::clone(&store));
    let principal = admin_principal(1);

    // 1. Unconfigured public Feishu & Webhook inbound callbacks MUST fail closed with 403
    //    even with no Bearer PAT (`principal = None`).
    let unconf_fs = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/feishu/inbound",
        None,
        &json_headers(),
        br#"{"type":"url_verification","challenge":"c-unconf"}"#,
        None,
        "req-fs-unconf",
    )
    .await
    .expect("feishu inbound handled");
    assert_eq!(read_http_response(unconf_fs).await.0, 403);

    let unconf_wh = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/webhook/inbound",
        None,
        &json_headers(),
        br#"{"messageId":"m1","senderId":"u1","text":"hi"}"#,
        None,
        "req-wh-unconf",
    )
    .await
    .expect("webhook inbound handled");
    assert_eq!(read_http_response(unconf_wh).await.0, 403);

    // 2. Webhook account with missing vault secret MUST fail closed (403), NEVER fail-open!
    store.seed_record(
        CHANNELS_NAMESPACE,
        "u1/account/webhook",
        json!({
            "channel": "webhook",
            "enabled": true,
            "appId": "https://hooks.example.com/hook",
            "credential": { "name": "channel.u1.webhook.missing", "managed": true }
        }),
    );
    let missing_vault_wh = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/webhook/inbound",
        None,
        &json_headers(),
        br#"{"messageId":"m1","senderId":"u1","text":"hi"}"#,
        Some(&principal),
        "req-wh-missing-vault",
    )
    .await
    .expect("webhook missing vault handled");
    assert_eq!(
        read_http_response(missing_vault_wh).await.0,
        403,
        "missing vault secret must fail closed (403), never fail-open!"
    );

    // 3. Feishu configured with vault secret: unsigned callback rejected (401),
    //    forged X-Lark-Signature rejected (401) even when token matches,
    //    valid X-Lark-Signature or valid verification token accepted with `principal = None` (200).
    let feishu_secret = "feishu-inbound-secret-1";
    crate::routes::fernet::vault_set_entry(
        &routes.config_dir(),
        "channel.u1.feishu",
        feishu_secret,
        None,
    )
    .ok()
    .expect("vault set feishu");
    store.seed_record(
        CHANNELS_NAMESPACE,
        "u1/account/feishu",
        json!({
            "channel": "feishu",
            "enabled": true,
            "appId": "cli_feishu_sec_1",
            "credential": { "name": "channel.u1.feishu", "managed": true }
        }),
    );
    let unsigned_body = br#"{"type":"url_verification","challenge":"c-unsigned"}"#;
    let unsigned_fs = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/feishu/inbound",
        None,
        &json_headers(),
        unsigned_body,
        Some(&principal),
        "req-fs-unsigned",
    )
    .await
    .expect("feishu unsigned handled");
    assert_eq!(
        read_http_response(unsigned_fs).await.0,
        401,
        "unsigned Feishu callback must be rejected with 401"
    );

    // Valid token + forged X-Lark-Signature must still be rejected (no downgrade).
    let token_body = serde_json::to_vec(&json!({
        "type": "url_verification",
        "token": feishu_secret,
        "challenge": "c-downgrade"
    }))
    .unwrap();
    let mut forged_hdrs = json_headers();
    forged_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-request-timestamp"),
        http::header::HeaderValue::from_static("1730000001"),
    );
    forged_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-request-nonce"),
        http::header::HeaderValue::from_static("nonce-1"),
    );
    forged_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-signature"),
        http::header::HeaderValue::from_static("deadbeef"),
    );
    let forged_fs = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/feishu/inbound",
        None,
        &forged_hdrs,
        &token_body,
        None,
        "req-fs-forged",
    )
    .await
    .expect("feishu forged handled");
    assert_eq!(read_http_response(forged_fs).await.0, 401);

    // Valid X-Lark-Signature with `principal = None` succeeds (200).
    let sig_body = br#"{"type":"url_verification","challenge":"c-signed"}"#;
    let good_sig = tofu_channels_router::channels::protocol_host::sign_feishu_callback(
        "1730000002",
        "nonce-2",
        feishu_secret,
        sig_body,
    );
    let mut good_fs_hdrs = json_headers();
    good_fs_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-request-timestamp"),
        http::header::HeaderValue::from_static("1730000002"),
    );
    good_fs_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-request-nonce"),
        http::header::HeaderValue::from_static("nonce-2"),
    );
    good_fs_hdrs.insert(
        http::header::HeaderName::from_static("x-lark-signature"),
        http::header::HeaderValue::from_str(&good_sig).unwrap(),
    );
    let ok_fs = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/feishu/inbound",
        None,
        &good_fs_hdrs,
        sig_body,
        None,
        "req-fs-ok-sig",
    )
    .await
    .expect("feishu signed handled");
    let (ok_fs_status, ok_fs_json) = read_http_response(ok_fs).await;
    assert_eq!(ok_fs_status, 200);
    assert_eq!(ok_fs_json["data"]["challenge"], "c-signed");

    // Valid verification token with `principal = None` succeeds (200).
    let ok_tok = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/feishu/inbound",
        None,
        &json_headers(),
        &token_body,
        None,
        "req-fs-ok-tok",
    )
    .await
    .expect("feishu token handled");
    let (ok_tok_status, ok_tok_json) = read_http_response(ok_tok).await;
    assert_eq!(ok_tok_status, 200);
    assert_eq!(ok_tok_json["data"]["challenge"], "c-downgrade");

    // 4. Multi-owner public Webhook inbound routing without Bearer PAT.
    let wh_secret_u2 = "whsec-owner-2-distinct";
    crate::routes::fernet::vault_set_entry(
        &routes.config_dir(),
        "channel.u2.webhook",
        wh_secret_u2,
        None,
    )
    .ok()
    .expect("vault set webhook u2");
    store.seed_record(
        CHANNELS_NAMESPACE,
        "u2/account/webhook",
        json!({
            "channel": "webhook",
            "enabled": true,
            "appId": "https://hooks.example.com/u2",
            "credential": { "name": "channel.u2.webhook", "managed": true }
        }),
    );
    let wh_body = serde_json::to_vec(&json!({
        "messageId": "wh-u2-1",
        "senderId": "sender-u2",
        "peer": "sender-u2",
        "kind": "uid",
        "text": "hello owner 2",
    }))
    .unwrap();
    let wh_sig =
        tofu_channels_router::channels::protocol_host::sign_webhook_payload(wh_secret_u2, &wh_body);
    let mut wh_hdrs = json_headers();
    wh_hdrs.insert(
        http::header::HeaderName::from_static("x-tofu-signature-256"),
        http::header::HeaderValue::from_str(&wh_sig).unwrap(),
    );
    let ok_wh_u2 = super::handle(
        &routes,
        &Method::POST,
        "/api/v4/channels/webhook/inbound",
        None,
        &wh_hdrs,
        &wh_body,
        None,
        "req-wh-u2-public",
    )
    .await
    .expect("webhook u2 public handled");
    assert_eq!(read_http_response(ok_wh_u2).await.0, 200);
    let encoded_u2_peer = tofu_channels_router::channels::model::bot_encode("sender-u2").unwrap();
    assert!(
        store
            .get_record(
                CHANNELS_NAMESPACE,
                &format!("u2/thread/webhook:uid:{encoded_u2_peer}")
            )
            .is_some(),
        "public webhook callback must route to owner 2 whose secret verified the HMAC"
    );
    assert!(
        store
            .get_record(
                CHANNELS_NAMESPACE,
                &format!("u1/thread/webhook:uid:{encoded_u2_peer}")
            )
            .is_none(),
        "public webhook callback for owner 2 must not leak into owner 1"
    );

    // 5. Outbound webhook URL SSRF blocking: production paths NEVER self-grant allow_loopback.
    for evil_url in [
        "http://127.0.0.1:15000/hook",
        "http://localhost:15000/hook",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/hook",
        "https://nonexistent-tofu-channel-ssrf.invalid/hook",
    ] {
        let put_resp = super::handle(
            &routes,
            &Method::PUT,
            "/api/v4/channels/webhook",
            None,
            &json_headers(),
            &serde_json::to_vec(&json!({ "appId": evil_url, "enabled": false })).unwrap(),
            Some(&principal),
            "req-wh-ssrf-put",
        )
        .await
        .expect("webhook put handled");
        assert_eq!(
            read_http_response(put_resp).await.0,
            400,
            "PUT /api/v4/channels/webhook must reject SSRF URL {evil_url}"
        );

        let evil_account: Map<String, Value> = serde_json::from_value(json!({
            "channel": "webhook",
            "enabled": true,
            "appId": evil_url,
        }))
        .unwrap();
        let outcome = super::webhook_bridge::send_outbox_message(
            &routes,
            &evil_account,
            "webhook:uid:u1",
            "u1",
            "ping",
            "mk-ssrf",
            None,
        )
        .await;
        assert!(
            matches!(
                outcome,
                super::inbound_delivery::SendOutcome::Failed { ref code, .. }
                if code == "invalid_input"
            ),
            "send_outbox_message must fail closed for SSRF URL {evil_url}, got {outcome:?}"
        );
    }
}
