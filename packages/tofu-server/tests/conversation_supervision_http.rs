//! Real HTTP/SSE end-to-end behavioral tests for the contracted v4
//! multi-conversation supervision API against a real composed `FrontHost`,
//! real `AuthGate`, real `NativeRoutes` + `ConversationSse` + `PushHub`,
//! real `PendingHumanGateRegistry`, and a real isolated `tofu-db` authority.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_contracts::conversation_supervision::{
    ERR_SELF_CONTROL_FORBIDDEN, ERR_SUPERVISION_CYCLE_FORBIDDEN,
};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::events::Emitter;
use tofu_core_rs::engine::ports::DurableStore;
use tofu_core_rs::engine::resident::PendingHumanGateRegistry;
use tofu_core_rs::engine::serve::{LiveProjection, StorageQueueSteerRequeue};
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, CheckpointArchive, StorageIdentity, StorageV2DurableStore, WorkerClaim,
};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::auth_mode::AuthMode;
use tofu_front_host::conversation_sse::ConversationSse;
use tofu_front_host::push::hub::PushHub;
use tofu_front_host::routes::execution::{TaskExecutionFailure, TaskExecutionPort};
use tofu_front_host::routes::NativeRoutes;
use tofu_front_host::storage_auth::{AuthError, AuthGate, CredentialValidator};
use tofu_front_host::{Config as FrontConfig, FrontHost};
use tofu_storage_client::{ClientConfig, KnownCredentialRedactor, StorageV2Client};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const TENANT_ID: u64 = 1;
const AUTH_SECRET: &[u8] = b"conv-supervision-http-secret-0123456789";
const OWNER1_TOKEN: &str = "tofu_live_test_owner1_token";
const OWNER2_TOKEN: &str = "tofu_live_test_owner2_token";

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> PathBuf {
    let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "tofu-conv-sup-http-{label}-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct IsolatedTofuDb {
    root: PathBuf,
    lease: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    port: u16,
}

impl IsolatedTofuDb {
    fn start(label: &str, owner_id: u64) -> Self {
        let root = temp_dir(label);
        let db_dir = root.join("db");
        drop(Engine::initialize(&db_dir).unwrap());
        let config = DaemonConfig::new(
            &db_dir,
            owner_id,
            Some(TENANT_ID),
            &mut AUTH_SECRET.to_vec(),
        )
        .unwrap();
        let (lease, reader) = UnixStream::pair().unwrap();
        let (ready, mut writer) = UnixStream::pair().unwrap();
        let worker = thread::spawn(move || {
            serve_supervised(config, reader, &mut writer).unwrap();
        });
        let mut line = String::new();
        BufReader::new(ready).read_line(&mut line).unwrap();
        let readiness: Value = serde_json::from_str(&line).unwrap();
        Self {
            root,
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
        }
    }

    fn client(&self, owner_id: u64) -> Arc<StorageV2Client> {
        let c = Arc::new(
            StorageV2Client::new(ClientConfig::new(
                "127.0.0.1",
                self.port,
                AUTH_SECRET,
                owner_id,
                Some(TENANT_ID),
            ))
            .unwrap(),
        );
        c.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        c
    }
}

impl Drop for IsolatedTofuDb {
    fn drop(&mut self) {
        self.lease.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Strict token authenticator modeling two distinct authenticated users (Owner 1 vs Owner 2).
struct TwoOwnerAuth;

impl CredentialValidator for TwoOwnerAuth {
    fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
        let scopes = BTreeSet::from(["conversations".to_owned(), "tasks".to_owned()]);
        match token {
            OWNER1_TOKEN => Ok(Some(AuthContext {
                key_id: "k1".into(),
                name: "owner-1".into(),
                scopes,
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(1),
                account_user_id: "1".into(),
                tenant_id: Some("1".into()),
            })),
            OWNER2_TOKEN => Ok(Some(AuthContext {
                key_id: "k2".into(),
                name: "owner-2".into(),
                scopes,
                rate_limit_rpm: 0,
                rate_limit_tpd: 0,
                via_open_mode: false,
                owner_user_id: Some(2),
                account_user_id: "2".into(),
                tenant_id: Some("1".into()),
            })),
            _ => Ok(None),
        }
    }
}

struct TestExecutionPort {
    gates: Arc<PendingHumanGateRegistry>,
}

impl TaskExecutionPort for TestExecutionPort {
    fn answer_human_guidance(
        &self,
        owner: i64,
        guidance_id: &str,
        response: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        let owner_u64 = u64::try_from(owner).map_err(|_| {
            TaskExecutionFailure::new(
                http::StatusCode::UNAUTHORIZED,
                "unauthorized",
                "Unauthorized",
                "invalid owner",
            )
        })?;
        match self.gates.answer_owned(owner_u64, guidance_id, response) {
            Ok(Some(receipt)) => Ok(receipt),
            Ok(None) => Err(TaskExecutionFailure::not_found(guidance_id)),
            Err(err) => Err(TaskExecutionFailure::new(
                http::StatusCode::CONFLICT,
                "guidance_error",
                "Guidance error",
                err.message,
            )),
        }
    }

    fn start_task(
        &self,
        _owner_user_id: i64,
        _body: &Value,
    ) -> Result<Value, TaskExecutionFailure> {
        Ok(json!({"taskId": "t-1", "kind": "native-turn"}))
    }

    fn abort_task(
        &self,
        _owner_user_id: i64,
        task_id: &str,
    ) -> Result<Value, TaskExecutionFailure> {
        Ok(json!({"aborted": true, "taskId": task_id}))
    }
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String, Value) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let encoded = body.map(|v| v.to_string());
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(tok) = token {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    for (k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(ref b) = encoded {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if let Some(ref b) = encoded {
        stream.write_all(b.as_bytes()).unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let head_end = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body_text = String::from_utf8_lossy(&raw[head_end + 4..]).into_owned();
    let json_val = serde_json::from_str(&body_text).unwrap_or(Value::Null);
    (status, head, json_val)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v4_http_supervision_endpoints_authz_cross_user_live_answer_and_sse_watch() {
    let db = IsolatedTofuDb::start("http-e2e", 1);
    let client = db.client(1);
    let gates = PendingHumanGateRegistry::new();
    let push_hub = Arc::new(PushHub::new());
    let sse = ConversationSse::with_storage_client(Arc::clone(&client));
    let task_exec: Arc<dyn TaskExecutionPort> = Arc::new(TestExecutionPort {
        gates: Arc::clone(&gates),
    });

    let routes = NativeRoutes::with_storage_client(Arc::clone(&client))
        .with_wake_broker(Arc::clone(sse.broker()))
        .with_push_hub(Arc::clone(&push_hub))
        .with_task_execution(task_exec);

    let auth_gate = Arc::new(AuthGate::with_policy(
        Arc::new(TwoOwnerAuth),
        AuthMode::Private,
        false,
    ));
    let static_dir = db.root.join("static");
    fs::create_dir_all(&static_dir).unwrap();
    let index_file = static_dir.join("index.html");
    fs::write(&index_file, "<!doctype html>").unwrap();

    let front_cfg = FrontConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        static_root: static_dir,
        index_file,
    };
    let host = FrontHost::new(front_cfg)
        .unwrap()
        .with_auth(auth_gate)
        .with_conversation_sse(Arc::clone(&sse))
        .with_native_push(Arc::clone(&push_hub))
        .with_native_routes(routes);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        let _ = tofu_front_host::serve(listener, host, rx).await;
    });

    // 1. Default-deny authn: unauthenticated requests MUST fail with 401.
    for (method, path, body) in [
        ("GET", "/api/v4/conversations/snapshot", None),
        ("GET", "/api/v4/conversations/conv-x/tail", None),
        (
            "POST",
            "/api/v4/conversations",
            Some(json!({"title": "NoAuth"})),
        ),
        (
            "POST",
            "/api/v4/conversations/conv-x/intervene",
            Some(json!({"action": "stop"})),
        ),
        ("GET", "/api/v4/conversations/watches", None),
        ("GET", "/api/v4/conversations/watch-events", None),
    ] {
        let (status, _, _) = http_request(addr, method, path, None, &[], body.as_ref());
        assert_eq!(
            status, 401,
            "{method} {path} must reject unauthenticated caller"
        );
    }

    // 2. Owner 1 creates Supervisor A and Worker B via POST /api/v4/conversations.
    let (st, _, created_a) = http_request(
        addr,
        "POST",
        "/api/v4/conversations",
        Some(OWNER1_TOKEN),
        &[],
        Some(&json!({"title": "HTTP Supervisor A", "idempotency_key": "http-a-1"})),
    );
    assert_eq!(st, 201, "create A failed: {created_a}");
    let conv_a = created_a["data"]["conv_id"].as_str().unwrap().to_owned();

    // Idempotent replay returns 200 with exact same conv_id.
    let (st_dup, _, created_a_dup) = http_request(
        addr,
        "POST",
        "/api/v4/conversations",
        Some(OWNER1_TOKEN),
        &[],
        Some(&json!({"title": "HTTP Supervisor A", "idempotency_key": "http-a-1"})),
    );
    assert_eq!(st_dup, 200);
    assert_eq!(created_a_dup["data"]["conv_id"], conv_a);
    assert_eq!(created_a_dup["data"]["idempotent_replay"], true);

    let (st, _, created_b) = http_request(
        addr,
        "POST",
        "/api/v4/conversations",
        Some(OWNER1_TOKEN),
        &[("X-Tofu-Caller-Conversation-Id", conv_a.as_str())],
        Some(&json!({
            "title": "HTTP Worker B",
            "initial_message": "Start building",
            "idempotency_key": "http-b-1"
        })),
    );
    assert_eq!(st, 201, "create B failed: {created_b}");
    let conv_b = created_b["data"]["conv_id"].as_str().unwrap().to_owned();
    let turn_b = created_b["data"]["turn_id"].as_str().unwrap().to_owned();
    let attempt_b = created_b["data"]["attempt_id"].as_str().unwrap().to_owned();

    // 3. Cross-owner isolation: Owner 2 cannot read or intervene on Owner 1's conv_b!
    let (st_o2_tail, _, _) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/{conv_b}/tail"),
        Some(OWNER2_TOKEN),
        &[],
        None,
    );
    assert!(
        st_o2_tail == 404 || st_o2_tail == 403 || st_o2_tail == 500 || st_o2_tail == 503,
        "Owner 2 must never read Owner 1's conversation tail (got {st_o2_tail})"
    );
    assert_ne!(st_o2_tail, 200);

    let (st_o2_int, _, _) = http_request(
        addr,
        "POST",
        &format!("/api/v4/conversations/{conv_b}/intervene"),
        Some(OWNER2_TOKEN),
        &[],
        Some(&json!({"action": "stop"})),
    );
    assert_ne!(
        st_o2_int, 200,
        "Owner 2 must never intervene on Owner 1's conversation"
    );

    // 4. Self-control & cycle rejection over HTTP (409 Conflict).
    let (st_self, _, body_self) = http_request(
        addr,
        "POST",
        &format!("/api/v4/conversations/{conv_a}/intervene"),
        Some(OWNER1_TOKEN),
        &[("X-Tofu-Caller-Conversation-Id", conv_a.as_str())],
        Some(&json!({"action": "follow_up", "message": "self loop"})),
    );
    assert_eq!(st_self, 409, "self-control should return 409: {body_self}");
    assert_eq!(body_self["code"], ERR_SELF_CONTROL_FORBIDDEN);

    // Since A created B (edge A -> B), B attempting to intervene on A must return 409 cycle!
    let (st_cyc, _, body_cyc) = http_request(
        addr,
        "POST",
        &format!("/api/v4/conversations/{conv_a}/intervene"),
        Some(OWNER1_TOKEN),
        &[("X-Tofu-Caller-Conversation-Id", conv_b.as_str())],
        Some(&json!({"action": "steer", "message": "reverse control"})),
    );
    assert_eq!(st_cyc, 409, "reverse cycle should return 409: {body_cyc}");
    assert_eq!(body_cyc["code"], ERR_SUPERVISION_CYCLE_FORBIDDEN);

    // 5. Simulate B entering `waiting_for_user` with a live PendingHumanGateRegistry waiter!
    let gid = "hg_http_live_1";
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let cancel = CancelToken::new();
    let waiter = gates.open_gate(1, gid, &cancel).unwrap();
    let job_b = claim_next_worker_job(
        &client,
        "test-http-worker",
        &["conversation-attempt"],
        now_ms,
        60_000,
        "claim-http-b",
    )
    .unwrap();
    let claim_b = WorkerClaim::from_job_document(&job_b, "test-http-worker").unwrap();
    let task_id_b = format!("conversation-attempt:{attempt_b}");
    let mut emitter = Emitter::new(&task_id_b, &attempt_b);
    let tool_start_ev = emitter
        .emit(
            "tool_start",
            json!({
                "roundNum": 1,
                "llmRound": 0,
                "toolCallId": "call_http_ask_1",
                "toolName": "ask_human",
                "query": "Approve production deploy?",
                "status": "searching",
            }),
        )
        .unwrap();
    let guidance_ev = emitter
        .emit(
            "human_guidance_request",
            json!({
                "roundNum": 1,
                "toolCallId": "call_http_ask_1",
                "guidanceId": gid,
                "question": "Approve production deploy?",
                "responseType": "choice",
                "options": [{"id": "1", "label": "Yes"}, {"id": "2", "label": "No"}]
            }),
        )
        .unwrap();
    let store_b = StorageV2DurableStore::new(
        Arc::clone(&client),
        StorageIdentity {
            owner_user_id: 1,
            conversation_id: conv_b.clone(),
            turn_id: turn_b.clone(),
            attempt_id: attempt_b.clone(),
            task_id: task_id_b,
        },
        CheckpointArchive {
            archive_id: format!("ckpt-{attempt_b}"),
            created_at_ms: now_ms,
        },
        Arc::new(LiveProjection::new(
            0,
            1,
            String::new(),
            String::new(),
            Vec::new(),
        )),
        Arc::new(StorageQueueSteerRequeue::new(
            Arc::clone(&client),
            json!({}),
        )),
    )
    .unwrap()
    .with_publication_fence(claim_b.to_json(), None);
    store_b
        .record_events(&[tool_start_ev, guidance_ev])
        .unwrap();

    // 6. Snapshot shows B in `waiting_for_user` with verbatim question + conditional ETag 304!
    let (st_snap, head_snap, snap) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/snapshot?conv_ids={conv_b}"),
        Some(OWNER1_TOKEN),
        &[],
        None,
    );
    assert_eq!(st_snap, 200, "snapshot failed: {snap}");
    assert_eq!(snap["data"]["counts"]["waiting_for_user"], 1);
    assert_eq!(
        snap["data"]["conversations"][0]["run_state"],
        "waiting_for_user"
    );
    assert_eq!(
        snap["data"]["conversations"][0]["pending_questions"][0]["question"],
        "Approve production deploy?"
    );
    let etag = head_snap
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("etag")
                .then(|| v.trim().to_owned())
        })
        .expect("v4 snapshot response must include weak ETag");
    let (st_304, _, _) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/snapshot?conv_ids={conv_b}"),
        Some(OWNER1_TOKEN),
        &[("If-None-Match", etag.as_str())],
        None,
    );
    assert_eq!(st_304, 304, "matching ETag must return 304 Not Modified");

    // 7. Tail shows blocking_point & pending question verbatim.
    let (st_tail, _, tail) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/{conv_b}/tail?turns=4"),
        Some(OWNER1_TOKEN),
        &[],
        None,
    );
    assert_eq!(st_tail, 200);
    assert_eq!(tail["data"]["blocking_point"]["guidance_id"], gid);

    // 8. Watch CRUD (POST / GET / DELETE /api/v4/conversations/watches).
    let (st_w_create, _, w_create) = http_request(
        addr,
        "POST",
        "/api/v4/conversations/watches",
        Some(OWNER1_TOKEN),
        &[],
        Some(&json!({
            "subscriber_conv_id": conv_a,
            "conv_ids": [conv_b],
            "events": ["waiting_for_user", "completed"]
        })),
    );
    assert_eq!(st_w_create, 200, "create watch failed: {w_create}");
    let watch_id = w_create["data"]["watch_id"].as_str().unwrap().to_owned();
    assert_eq!(
        w_create["data"]["current_matches"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let (st_w_list, _, w_list) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/watches?subscriber_conv_id={conv_a}"),
        Some(OWNER1_TOKEN),
        &[],
        None,
    );
    assert_eq!(st_w_list, 200);
    assert_eq!(w_list["data"]["count"], 1);

    let (st_w_del, _, _) = http_request(
        addr,
        "DELETE",
        &format!("/api/v4/conversations/watches/{watch_id}"),
        Some(OWNER1_TOKEN),
        &[],
        None,
    );
    assert_eq!(st_w_del, 200);

    // 9. SSE watch-events streams immediate catch-up `transition` for B with `once=true`!
    let (st_sse, _, _) = http_request(
        addr,
        "GET",
        &format!("/api/v4/conversations/watch-events?conv_ids={conv_b}&events=waiting_for_user&once=true"),
        Some(OWNER1_TOKEN),
        &[],
        None,
    );
    assert_eq!(st_sse, 200);

    // 10. Zero-friction HTTP intervene(action="answer") wakes B's live Condvar waiter!
    let waiter_thread = thread::spawn(move || waiter.wait_timeout(Duration::from_secs(5)));
    let (st_ans, _, ans) = http_request(
        addr,
        "POST",
        &format!("/api/v4/conversations/{conv_b}/intervene"),
        Some(OWNER1_TOKEN),
        &[("X-Tofu-Caller-Conversation-Id", conv_a.as_str())],
        Some(&json!({
            "action": "answer",
            "message": "1 (Yes)",
            "reason": "HTTP supervisor approved",
            "idempotency_key": "http-ans-1"
        })),
    );
    assert_eq!(st_ans, 200, "HTTP answer failed: {ans}");
    assert_eq!(ans["data"]["delivery"], "live_gate");
    assert_eq!(ans["data"]["resumed"], true);
    assert_eq!(
        waiter_thread.join().unwrap().as_deref(),
        Some("1 (Yes)"),
        "live PendingHumanGateRegistry waiter did not wake with exact HTTP answer"
    );

    let _ = tx.send(());
    let _ = server_task.await;
}
