//! Cross-layer full-stack Rust-to-Frontend Golden E2E contract suite.
//!
//! Runs the REAL production execution & projection stack in-process:
//! `session::run_with_runtime`, `ProductionToolPort`, `LiveProjection`,
//! and `StorageV2DurableStore` -> REAL `tofu-db` authority (plus
//! `tofu-sql-authority` parity check) -> REAL `tofu-front-host`
//! (`NativeRoutes` `/sync` + `/turns/{turnId}` and
//! `/tool-results/{roundIndex}` and `ConversationSse` `/events`).
//!
//! Covers all 6 real-user streaming & projection scenarios and either updates
//! (`TOFU_UPDATE_STREAMING_GOLDEN=1`) or drift-checks the committed golden
//! fixture consumed by `frontend/src/conversation/golden-rust-engine-rendering.test.ts`:
//!   `frontend/src/conversation/__fixtures__/rust-engine-streaming-golden.json`.

#![cfg(unix)]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use tofu_core_rs::engine::cancel::CancelToken;
use tofu_core_rs::engine::ports::{
    EventSink, ProviderPort, ProviderRequest, StoreError, StreamItem,
};
use tofu_core_rs::engine::redaction::ExactValueRedactor;
use tofu_core_rs::engine::serve::LiveProjection;
use tofu_core_rs::engine::session::{run_with_runtime, Ports, RuntimeOptions, SessionConfig};
use tofu_core_rs::engine::storage_v2::{
    claim_next_worker_job, dispatch_attempt_worker, read_all_task_events, read_turn_record,
    start_attempt, CheckpointArchive, SteerRequeue, StorageIdentity, StorageV2DurableStore,
    WorkerClaim,
};
use tofu_core_rs::engine::tools::{ProductionToolPort, WebToolConfig};
use tofu_core_rs::engine::types::{Message, ProviderOutcome, Role, ToolCall};
use tofu_db::daemon::{serve_supervised, DaemonConfig};
use tofu_db::engine::Engine;
use tofu_front_host::auth::AuthContext;
use tofu_front_host::conversation_sse::{
    ChangesRequest, ConversationSse, ConversationSyncStore, StorageConversationSyncStore,
    SyncStorageError,
};
use tofu_front_host::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
use tofu_sql_authority::{
    backend::{Backend as SqlBackend, Config as SqlConfig},
    server::Server as SqlServer,
};
use tofu_storage_client::{
    Cancellation, ClientConfig, KnownCredentialRedactor, StorageBackend, StorageV2Client,
};

const AUTH_SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
const AUTH_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const OWNER_ID: u64 = 7;
const TENANT_ID: u64 = 1;
const SNAPSHOT_QUERY: &str =
    "segmentPayload=refs&toolPayload=lazy&turnWindow=tail-96&artifactHint=has-any&providerReplayPayload=none";
const GOLDEN_REL_PATH: &str =
    "frontend/src/conversation/__fixtures__/rust-engine-streaming-golden.json";
const GOLDEN_TIMESTAMP_MS: u64 = 1_700_000_000_000;
const GOLDEN_SERVER_BOOT_ID: &str = "golden-server-boot-0001";
const GOLDEN_WEB_PORT: u16 = 41999;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR = <repo>/packages/tofu-server
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("tofu-server lives under <repo>/packages/tofu-server")
        .to_path_buf()
}

fn owner_auth() -> AuthContext {
    AuthContext {
        key_id: "golden-owner".to_owned(),
        name: "golden-owner".to_owned(),
        scopes: BTreeSet::from(["admin".to_owned()]),
        rate_limit_rpm: 0,
        rate_limit_tpd: 0,
        via_open_mode: true,
        owner_user_id: Some(OWNER_ID as i64),
        account_user_id: String::new(),
        tenant_id: None,
    }
}

// ── Isolated Storage Authorities ─────────────────────────────────────────────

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
        let readiness: Value = serde_json::from_str(line.trim()).unwrap();
        Self {
            lease: Some(lease),
            worker: Some(worker),
            port: readiness["port"].as_u64().unwrap() as u16,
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
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        Arc::new(client)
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

struct IsolatedSqlSidecar {
    backend: Arc<SqlBackend>,
    server: Arc<SqlServer>,
    port: u16,
    accept: Option<JoinHandle<()>>,
}

impl IsolatedSqlSidecar {
    fn start(sql_dir: &Path) -> Self {
        let backend =
            Arc::new(SqlBackend::start(SqlConfig::for_data_dir(sql_dir.to_path_buf())).unwrap());
        let server = SqlServer::new(Arc::clone(&backend), AUTH_TOKEN.to_owned(), false);
        let listener = SqlServer::bind().unwrap();
        let port = listener.local_addr().unwrap().port();
        let srv = Arc::clone(&server);
        let accept = thread::spawn(move || srv.serve(listener));
        Self {
            backend,
            server,
            port,
            accept: Some(accept),
        }
    }

    fn client(&self) -> Arc<StorageV2Client> {
        let mut cfg = ClientConfig::new("127.0.0.1", self.port, AUTH_SECRET, OWNER_ID, None);
        cfg.backend = StorageBackend::Sqlite;
        let client = StorageV2Client::new(cfg).unwrap();
        client.set_write_redactor(Arc::new(KnownCredentialRedactor::default()));
        Arc::new(client)
    }
}

impl Drop for IsolatedSqlSidecar {
    fn drop(&mut self) {
        self.server.stop();
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        self.backend.close();
    }
}

// ── Local Deterministic HTTP Server for `web_fetch` ──────────────────────────

struct LocalWebFixture {
    port: u16,
    stopping: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl LocalWebFixture {
    fn start(html_body: &'static str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        let handle = thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut buf = [0u8; 2048];
                let _ = stream.read(&mut buf);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    html_body.len(),
                    html_body
                );
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.flush();
            }
        });
        Self {
            port,
            stopping,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for LocalWebFixture {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

// ── Real FrontHost NativeRoutes + ConversationSse Bridge ─────────────────────

struct FrontHostBridge {
    rt: tokio::runtime::Runtime,
    routes: Arc<NativeRoutes>,
    sse: Arc<ConversationSse>,
    auth: AuthContext,
}

#[derive(Debug, Clone)]
struct CapturedSseFrame {
    event: String,
    id: String,
    data: Value,
}

impl FrontHostBridge {
    fn from_client(client: Arc<StorageV2Client>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let routes = NativeRoutes::with_storage_client(Arc::clone(&client));
        let sse = ConversationSse::with_storage_client(client);
        Self {
            rt,
            routes,
            sse,
            auth: owner_auth(),
        }
    }

    fn with_custom(routes: Arc<NativeRoutes>, sse: Arc<ConversationSse>) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        Self {
            rt,
            routes,
            sse,
            auth: owner_auth(),
        }
    }

    fn get_json(&self, path: &str, query: Option<&str>) -> Value {
        let routes = Arc::clone(&self.routes);
        let auth = self.auth.clone();
        let path = path.to_owned();
        let query = query.map(str::to_owned);
        self.rt.block_on(async move {
            let resp = routes
                .handle(
                    &Method::GET,
                    &path,
                    query.as_deref(),
                    &HeaderMap::new(),
                    Bytes::new(),
                    Some(&auth),
                    "golden-req",
                )
                .await
                .unwrap_or_else(|| panic!("native route did not handle GET {path}"));
            let status = resp.status();
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            let text = String::from_utf8_lossy(&body);
            assert_eq!(
                status,
                StatusCode::OK,
                "GET {path}?{query:?} failed with {status}: {text}"
            );
            serde_json::from_slice(&body)
                .unwrap_or_else(|e| panic!("invalid JSON from GET {path}: {e}\nbody={text}"))
        })
    }

    fn get_sync_snapshot(&self, conv_id: &str) -> Value {
        self.get_json(
            &format!("/api/v4/conversations/{conv_id}/sync"),
            Some(SNAPSHOT_QUERY),
        )
    }

    fn get_turn_read(&self, conv_id: &str, turn_id: &str) -> Value {
        self.get_json(
            &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}"),
            None,
        )
    }

    fn get_tool_result(
        &self,
        conv_id: &str,
        turn_id: &str,
        round_index: u64,
        projection_revision: u64,
        owner_scope: &str,
    ) -> Value {
        self.get_json(
            &format!("/api/v4/conversations/{conv_id}/turns/{turn_id}/tool-results/{round_index}"),
            Some(&format!(
                "projectionRevision={projection_revision}&ownerScope={owner_scope}"
            )),
        )
    }

    fn collect_lazy_tool_results(&self, conv_id: &str, snapshot: &Value) -> Map<String, Value> {
        let mut out = Map::new();
        let Some(turns) = snapshot["turns"].as_array() else {
            return out;
        };
        for turn in turns {
            let Some(turn_id) = turn["turnId"].as_str() else {
                continue;
            };
            let Some(rounds) = turn["projection"]["toolRounds"].as_array() else {
                continue;
            };
            for round in rounds {
                let Some(meta) = round.get("_snapshotToolResult").and_then(Value::as_object) else {
                    continue;
                };
                let Some(round_index) = meta.get("roundIndex").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(proj_rev) = meta.get("projectionRevision").and_then(Value::as_u64) else {
                    continue;
                };
                let Some(owner_scope) = meta.get("ownerScope").and_then(Value::as_str) else {
                    continue;
                };
                let key = format!("{turn_id}:{round_index}");
                if !out.contains_key(&key) {
                    let result =
                        self.get_tool_result(conv_id, turn_id, round_index, proj_rev, owner_scope);
                    out.insert(key, result);
                }
            }
        }
        out
    }

    fn replay_sse_frames(
        &self,
        conv_id: &str,
        after_cursor: Option<&str>,
        until_sync_seq: i64,
    ) -> Vec<CapturedSseFrame> {
        let sse = Arc::clone(&self.sse);
        let auth = self.auth.clone();
        let conv_id = conv_id.to_owned();
        let query = match after_cursor {
            Some(c) if !c.is_empty() => format!(
                "diagnosticPayload=none&providerReplayPayload=none&after={}",
                c
            ),
            _ => "diagnosticPayload=none&providerReplayPayload=none".to_owned(),
        };
        self.rt.block_on(async move {
            let resp = sse
                .handle_single(
                    &conv_id,
                    &HeaderMap::new(),
                    Some(&query),
                    Some(&auth),
                    "golden-sse",
                )
                .await;
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "SSE handle_single failed for {conv_id}: {}",
                resp.status()
            );
            let mut body = resp.into_body();
            let mut raw_buf = String::new();
            let mut frames = Vec::new();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            loop {
                let next = tokio::time::timeout_at(deadline, body.frame())
                    .await
                    .unwrap_or_else(|_| {
                        panic!(
                            "timed out waiting for SSE frames up to syncSeq={until_sync_seq}; got {} frames so far",
                            frames.len()
                        )
                    });
                let Some(Ok(frame)) = next else {
                    break;
                };
                let Ok(bytes) = frame.into_data() else {
                    continue;
                };
                raw_buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(sep) = raw_buf.find("\n\n") {
                    let block = raw_buf[..sep].to_owned();
                    raw_buf = raw_buf[sep + 2..].to_owned();
                    if let Some(parsed) = parse_sse_block(&block) {
                        let seq = parsed
                            .data
                            .get("syncSeq")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let is_heartbeat = parsed.data["type"] == "sync.heartbeat";
                        if !is_heartbeat {
                            frames.push(parsed);
                        }
                        if seq >= until_sync_seq && until_sync_seq > 0 {
                            drop(body);
                            return frames;
                        }
                    }
                }
            }
            frames
        })
    }
}

fn parse_sse_block(block: &str) -> Option<CapturedSseFrame> {
    let mut event = String::new();
    let mut id = String::new();
    let mut data_lines = Vec::new();
    for line in block.lines() {
        if line.starts_with(':') || line.trim().is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            event = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("id:") {
            id = rest.trim().to_owned();
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        }
    }
    if data_lines.is_empty() {
        return None;
    }
    let data_str = data_lines.join("\n");
    let data: Value = serde_json::from_str(&data_str)
        .unwrap_or_else(|e| panic!("invalid SSE data JSON: {e}\nraw={data_str}"));
    if event.is_empty() {
        event = data["type"].as_str().unwrap_or("message").to_owned();
    }
    Some(CapturedSseFrame { event, id, data })
}

// ── Scripted Deterministic Provider & Noop Steer Requeue ─────────────────────

struct StreamStep {
    thinking_chunks: Vec<&'static str>,
    text_chunks: Vec<&'static str>,
    calls: Vec<ToolCall>,
}

struct ScriptedProvider {
    steps: Vec<StreamStep>,
    cursor: AtomicUsize,
}

impl ProviderPort for ScriptedProvider {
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
        let mut full_text = String::new();
        for chunk in &step.thinking_chunks {
            if !chunk.is_empty() {
                on_item(StreamItem::Thinking((*chunk).to_owned()));
            }
        }
        for chunk in &step.text_chunks {
            if !chunk.is_empty() {
                full_text.push_str(chunk);
                on_item(StreamItem::Text((*chunk).to_owned()));
            }
        }
        for call in &step.calls {
            on_item(StreamItem::ToolCall(call.clone()));
        }
        ProviderOutcome::Completed {
            text: full_text,
            tool_calls: step.calls.clone(),
            finish_reason: if step.calls.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            },
            usage: json!({
                "prompt_tokens": 120 + (idx as u64) * 30,
                "completion_tokens": 40 + (idx as u64) * 10
            }),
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

impl EventSink for RecordingSink {
    fn publish(&self, event: &Value) {
        self.events.lock().unwrap().push(event.clone());
    }
}

struct TestNoopRequeue;

impl SteerRequeue for TestNoopRequeue {
    fn confirm(&self, _: &StorageIdentity, _: &[Value]) -> Result<(), StoreError> {
        Ok(())
    }

    fn requeue(&self, _: &StorageIdentity, _: &Value, _: &str) -> Result<(), StoreError> {
        Ok(())
    }
}

// ── Session Bootstrap & Normalization Helpers ────────────────────────────────

struct BootstrappedAttempt {
    conv_id: String,
    input_turn_id: String,
    turn_id: String,
    attempt_id: String,
    task_id: String,
    claim: Option<WorkerClaim>,
    store: StorageV2DurableStore,
}

fn bootstrap_attempt(
    client: &Arc<StorageV2Client>,
    conv_id: &str,
    input_projection: Value,
    use_worker_claim: bool,
) -> BootstrappedAttempt {
    let now = now_unix_ms();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": format!("pair-{conv_id}"),
                "input_projection": input_projection,
                "config": {"model": "golden-model"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": conv_id,
                    "createdAt": now,
                    "settings": {},
                },
            })
            .as_object(),
            Some(&format!("pair-{conv_id}")),
            None,
        )
        .unwrap();
    let input_turn_id = pair["inputTurn"]["turnId"]
        .as_str()
        .or_else(|| pair["submittedTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = if use_worker_claim {
        format!("conversation-attempt:{attempt_id}")
    } else {
        format!("golden-stream:{attempt_id}")
    };

    let (claim, next_sequence) = if use_worker_claim {
        dispatch_attempt_worker(
            client,
            OWNER_ID,
            &attempt_id,
            now,
            &format!("dispatch-{attempt_id}"),
        )
        .unwrap();
        let worker_id = format!("golden-worker-{conv_id}");
        let job = claim_next_worker_job(
            client,
            &worker_id,
            &["conversation-attempt"],
            now,
            60_000,
            &format!("claim-{attempt_id}"),
        )
        .unwrap();
        let claim = WorkerClaim::from_job_document(&job, &worker_id).unwrap();
        start_attempt(
            client,
            OWNER_ID,
            &attempt_id,
            &task_id,
            &claim,
            None,
            &format!("start-{attempt_id}"),
        )
        .unwrap();
        (Some(claim), 2u64)
    } else {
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
        (None, 1u64)
    };

    let head = read_turn_record(client, OWNER_ID, conv_id, &turn_id).unwrap();
    let base_revision = head["projectionRevision"].as_u64().unwrap();
    let identity = StorageIdentity {
        owner_user_id: OWNER_ID,
        conversation_id: conv_id.to_owned(),
        task_id: task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let projection = Arc::new(LiveProjection::new(
        base_revision,
        next_sequence,
        String::new(),
        String::new(),
        Vec::new(),
    ));
    let mut store = StorageV2DurableStore::new(
        Arc::clone(client),
        identity,
        CheckpointArchive {
            archive_id: format!("ckpt-{attempt_id}"),
            created_at_ms: now,
        },
        projection,
        Arc::new(TestNoopRequeue),
    )
    .unwrap();
    if let Some(ref worker_claim) = claim {
        store = store.with_publication_fence(worker_claim.to_json(), None);
    }

    BootstrappedAttempt {
        conv_id: conv_id.to_owned(),
        input_turn_id,
        turn_id,
        attempt_id,
        task_id,
        claim,
        store,
    }
}

fn run_session(
    attempt: &BootstrappedAttempt,
    prompt: &str,
    provider: &ScriptedProvider,
    tools: &ProductionToolPort,
    runtime: RuntimeOptions<'_>,
) -> Vec<Value> {
    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id: attempt.task_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        turn_id: attempt.turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "golden-model".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(Role::User, prompt)],
        String::new(),
        &Ports {
            provider,
            tools,
            store: &attempt.store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &runtime,
        &CancelToken::new(),
    );
    assert!(
        outcome.terminal_committed,
        "session failed to commit terminal: settlement_error={:?} error_kind={:?} error_detail={:?}",
        outcome.settlement_error, outcome.error_kind, outcome.error_detail
    );
    sink.snapshot()
}

// ── Deterministic Golden Normalizer ──────────────────────────────────────────

struct GoldenNormalizer {
    exact_replacements: Vec<(String, String)>,
    hex32_map: BTreeMap<String, String>,
    epoch_map: BTreeMap<String, String>,
    digest_map: BTreeMap<String, String>,
    uuid_like_map: BTreeMap<String, String>,
}

impl GoldenNormalizer {
    fn new(
        scenario: &str,
        attempt: &BootstrappedAttempt,
        ws_dir: &Path,
        web_port: Option<u16>,
    ) -> Self {
        let mut exact = Vec::new();
        // Order longest-first so task_id (`conversation-attempt:<attempt_id>`) replaces cleanly.
        exact.push((
            attempt.task_id.clone(),
            format!("golden-task:att-{scenario}-1"),
        ));
        exact.push((attempt.attempt_id.clone(), format!("att-{scenario}-1")));
        exact.push((
            attempt.turn_id.clone(),
            format!("turn-{scenario}-assistant"),
        ));
        if !attempt.input_turn_id.is_empty() {
            exact.push((
                attempt.input_turn_id.clone(),
                format!("turn-{scenario}-human"),
            ));
        }
        if let Ok(canon) = fs::canonicalize(ws_dir) {
            let s = canon.to_string_lossy().into_owned();
            if !s.is_empty() {
                exact.push((s, "/golden/workspace".to_owned()));
            }
        }
        let raw_ws = ws_dir.to_string_lossy().into_owned();
        if !raw_ws.is_empty() && !exact.iter().any(|(k, _)| k == &raw_ws) {
            exact.push((raw_ws, "/golden/workspace".to_owned()));
        }
        if let Some(port) = web_port {
            exact.push((
                format!("127.0.0.1:{port}"),
                format!("127.0.0.1:{GOLDEN_WEB_PORT}"),
            ));
        }
        exact.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        Self {
            exact_replacements: exact,
            hex32_map: BTreeMap::new(),
            epoch_map: BTreeMap::new(),
            digest_map: BTreeMap::new(),
            uuid_like_map: BTreeMap::new(),
        }
    }

    fn map_hex32(&mut self, raw: &str) -> String {
        if let Some(existing) = self.hex32_map.get(raw) {
            return existing.clone();
        }
        let next = self.hex32_map.len() + 1;
        let stable = format!("{next:032x}");
        self.hex32_map.insert(raw.to_owned(), stable.clone());
        stable
    }

    fn map_hex16(map: &mut BTreeMap<String, String>, prefix: u64, raw: &str) -> String {
        if raw == "-" || raw.is_empty() {
            return raw.to_owned();
        }
        if let Some(existing) = map.get(raw) {
            return existing.clone();
        }
        let next = prefix + (map.len() as u64) + 1;
        let stable = format!("{next:016x}");
        map.insert(raw.to_owned(), stable.clone());
        stable
    }

    fn normalize_cursor(&mut self, cursor: &str) -> String {
        let parts: Vec<&str> = cursor.split('.').collect();
        if parts.len() == 5 && parts[0] == "c2" {
            let scope = parts[1];
            let epoch = Self::map_hex16(&mut self.epoch_map, 0x1000_0000_0000_0000, parts[2]);
            let seq = parts[3];
            let digest = Self::map_hex16(&mut self.digest_map, 0x2000_0000_0000_0000, parts[4]);
            return format!("c2.{scope}.{epoch}.{seq}.{digest}");
        }
        cursor.to_owned()
    }

    fn normalize_str(&mut self, key: Option<&str>, s: &str) -> String {
        if matches!(key, Some("serverBootId")) {
            return GOLDEN_SERVER_BOOT_ID.to_owned();
        }
        if matches!(key, Some("cursor" | "id")) && s.starts_with("c2.") {
            return self.normalize_cursor(s);
        }
        if matches!(key, Some("operationId" | "changeId"))
            && s.len() == 32
            && s.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return self.map_hex32(s);
        }
        if matches!(key, Some("eventId")) && !s.is_empty() {
            if let Some(existing) = self.uuid_like_map.get(s) {
                return existing.clone();
            }
            let next = self.uuid_like_map.len() + 1;
            let stable = format!("evt-golden-{next:04}");
            self.uuid_like_map.insert(s.to_owned(), stable.clone());
            return stable;
        }
        let mut out = s.to_owned();
        for (raw, stable) in &self.exact_replacements {
            if out.contains(raw.as_str()) {
                out = out.replace(raw.as_str(), stable.as_str());
            }
        }
        // Replace any already-mapped 32-hex operationId embedded in strings (e.g. paths/JSON).
        for (raw, stable) in &self.hex32_map {
            if out.contains(raw.as_str()) {
                out = out.replace(raw.as_str(), stable.as_str());
            }
        }
        out
    }

    fn normalize_value(&mut self, key: Option<&str>, val: &Value) -> Value {
        match val {
            Value::Null | Value::Bool(_) => val.clone(),
            Value::Number(_) => {
                if matches!(
                    key,
                    Some(
                        "createdAt"
                            | "updatedAt"
                            | "occurredAt"
                            | "startedAt"
                            | "settledAt"
                            | "tStart"
                            | "tEnd"
                            | "lastObservedAt"
                            | "execStartTs"
                            | "deadlineTs"
                            | "requestTimestampMs"
                    )
                ) {
                    json!(GOLDEN_TIMESTAMP_MS)
                } else if matches!(
                    key,
                    Some(
                        "totalMs"
                            | "llmMs"
                            | "toolMs"
                            | "waitMs"
                            | "retryWaitMs"
                            | "compactionMs"
                            | "approvalWaitMs"
                            | "orchestrationMs"
                            | "startupMs"
                            | "roundPrepMs"
                            | "roundSettleMs"
                            | "finalizeMs"
                            | "admissionWaitMs"
                            | "ttftMs"
                            | "ttft_ms"
                            | "unattributedMs"
                            | "stream_elapsed_ms"
                            | "projectionBytes"
                    )
                ) {
                    json!(0)
                } else {
                    val.clone()
                }
            }
            Value::String(s) => Value::String(self.normalize_str(key, s)),
            Value::Array(items) => {
                if matches!(key, Some("rootIdentity")) {
                    json!([1, 1])
                } else {
                    Value::Array(
                        items
                            .iter()
                            .map(|item| self.normalize_value(None, item))
                            .collect(),
                    )
                }
            }
            Value::Object(map) => {
                // Pre-register any operationId/changeId inside this object so sibling string
                // fields (such as toolContent JSON) pick up the same mapping.
                for id_key in ["operationId", "changeId"] {
                    if let Some(raw) = map.get(id_key).and_then(Value::as_str) {
                        if raw.len() == 32 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                            let _ = self.map_hex32(raw);
                        }
                    }
                }
                // When normalizing a `projectionPatch` op (`{op, path: [..., "tEnd"], value}`),
                // propagate the last string segment of `path` as the effective key for `value`
                // so patched timestamps / `rootIdentity` / `operationId` normalize consistently.
                let patch_value_key: Option<&str> =
                    if map.contains_key("op") && map.contains_key("value") {
                        map.get("path")
                            .and_then(Value::as_array)
                            .and_then(|arr| arr.last())
                            .and_then(Value::as_str)
                    } else {
                        None
                    };
                let mut out = Map::new();
                for (k, v) in map {
                    let nk = self.normalize_str(None, k);
                    let eff_key = if k == "value" && patch_value_key.is_some() {
                        patch_value_key
                    } else {
                        Some(k.as_str())
                    };
                    let nv = self.normalize_value(eff_key, v);
                    out.insert(nk, nv);
                }
                Value::Object(out)
            }
        }
    }

    fn normalize_sse_frames(&mut self, frames: &[CapturedSseFrame]) -> Value {
        Value::Array(
            frames
                .iter()
                .map(|f| {
                    json!({
                        "event": f.event,
                        "id": self.normalize_cursor(&f.id),
                        "data": self.normalize_value(None, &f.data),
                    })
                })
                .collect(),
        )
    }
}

// ── Scenario Packaging Helper ────────────────────────────────────────────────

struct CapturedScenario {
    initial_snapshot: Value,
    live_events: Value,
    settled_snapshot: Value,
    settled_turn_read: Value,
    lazy_tool_results: Value,
}

fn capture_scenario_artifacts(
    bridge: &FrontHostBridge,
    attempt: &BootstrappedAttempt,
    initial_snapshot: Value,
    norm: &mut GoldenNormalizer,
) -> CapturedScenario {
    let settled_snapshot = bridge.get_sync_snapshot(&attempt.conv_id);
    let settled_turn_read = bridge.get_turn_read(&attempt.conv_id, &attempt.turn_id);
    let settled_sync_seq = settled_snapshot["syncSeq"].as_i64().unwrap_or(0);
    let initial_cursor = initial_snapshot["cursor"].as_str().map(str::to_owned);
    let raw_frames = bridge.replay_sse_frames(
        &attempt.conv_id,
        initial_cursor.as_deref(),
        settled_sync_seq,
    );
    let lazy_results = bridge.collect_lazy_tool_results(&attempt.conv_id, &settled_snapshot);

    // Pre-pass settled snapshot so any 32-hex operationIds/changeIds are registered in
    // deterministic encounter order before normalizing earlier frames.
    let norm_initial = norm.normalize_value(None, &initial_snapshot);
    let norm_events = norm.normalize_sse_frames(&raw_frames);
    let norm_settled = norm.normalize_value(None, &settled_snapshot);
    let norm_turn_read = norm.normalize_value(None, &settled_turn_read);
    let norm_lazy = norm.normalize_value(None, &Value::Object(lazy_results));

    CapturedScenario {
        initial_snapshot: norm_initial,
        live_events: norm_events,
        settled_snapshot: norm_settled,
        settled_turn_read: norm_turn_read,
        lazy_tool_results: norm_lazy,
    }
}

fn find_assistant_turn<'a>(snapshot: &'a Value, turn_id: &str) -> &'a Value {
    snapshot["turns"]
        .as_array()
        .expect("snapshot.turns array")
        .iter()
        .find(|t| t["turnId"] == turn_id)
        .unwrap_or_else(|| panic!("missing assistant turn {turn_id} in snapshot"))
}

// ── Scenario 1: execute_json_batch ───────────────────────────────────────────

fn run_scenario_1_execute_json_batch() -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("alpha.txt"),
        "line 1: setup\nline 2: GOLDEN_MARKER value=42\n",
    )
    .unwrap();

    let conv_id = "conv-golden-execute-json-batch";
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({"content": "Run a batched read, grep, and write via execute."}),
        false,
    );
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None)
        .with_storage(Arc::clone(&client), conv_id);

    let batch_readonly = json!({
        "calls": [
            {"name": "read_file", "arguments": {"path": "alpha.txt"}, "call_id": "batch-read-1"},
            {"name": "grep_search", "arguments": {"query": "GOLDEN_MARKER"}, "call_id": "batch-grep-1"}
        ]
    });
    let batch_mutating = json!({
        "execution": "sequential",
        "calls": [
            {"name": "write_file", "arguments": {"path": "summary.txt", "content": "Batch summary written.\n"}, "call_id": "batch-write-1"}
        ]
    });

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec![
                    "Plan: inspect alpha.txt and search ",
                    "for the marker, then write summary.txt.",
                ],
                text_chunks: vec!["Running a batched ", "workspace check and update."],
                calls: vec![
                    ToolCall {
                        id: "call-exec-readonly".into(),
                        name: "execute".into(),
                        // Exercise the exact unified `execute({ input: "{\"calls\": ...}" })` wire shape.
                        arguments: json!({"input": batch_readonly.to_string()}).to_string(),
                    },
                    ToolCall {
                        id: "call-exec-mutate".into(),
                        name: "execute".into(),
                        arguments: batch_mutating.to_string(),
                    },
                ],
            },
            StreamStep {
                thinking_chunks: vec!["All batched tools succeeded."],
                text_chunks: vec!["Batched workspace check ", "and summary write completed."],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let emitted = run_session(
        &attempt,
        "Run a batched read, grep, and write via execute.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
    );

    assert_eq!(
        fs::read_to_string(ws.join("summary.txt")).unwrap(),
        "Batch summary written.\n"
    );

    // Assert mutating child committed BOTH entered & returned tool_effect barriers in TofuDB.
    let task_events = read_all_task_events(&client, &attempt.task_id).unwrap();
    let write_effects: Vec<&Value> = task_events
        .iter()
        .map(|row| &row["event"])
        .filter(|ev| ev["type"] == "tool_effect" && ev["toolCallId"] == "batch-write-1")
        .collect();
    assert!(
        write_effects
            .iter()
            .any(|ev| ev["executionEffect"]["state"] == "entered"),
        "mutating batch child must commit entered tool_effect barrier: {write_effects:?}"
    );
    assert!(
        write_effects
            .iter()
            .any(|ev| ev["executionEffect"]["state"] == "returned"),
        "mutating batch child must commit returned tool_effect barrier: {write_effects:?}"
    );

    // Assert child tool_start and tool_complete events were emitted with real toolName & query.
    for (cid, expected_tool) in [
        ("batch-read-1", "read_file"),
        ("batch-grep-1", "grep_search"),
        ("batch-write-1", "write_file"),
    ] {
        let start = emitted
            .iter()
            .find(|e| e["type"] == "tool_start" && e["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing tool_start for {cid}"));
        assert_eq!(start["toolName"], expected_tool);
        assert_eq!(start["llmRound"], 0);
        let q = start["query"].as_str().unwrap_or("");
        assert!(
            !q.is_empty() && !q.eq_ignore_ascii_case("execute") && !q.trim_start().starts_with('{'),
            "child {cid} start query must be human-readable, got {q:?}"
        );
        let complete = emitted
            .iter()
            .find(|e| e["type"] == "tool_complete" && e["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing tool_complete for {cid}"));
        assert_eq!(complete["toolName"], expected_tool);
        assert_eq!(complete["llmRound"], 0);
    }

    let mut norm = GoldenNormalizer::new("execute-json-batch", &attempt, &ws, None);
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);

    // Verify intermediate live SSE attempt.event frames exist while turn is still running.
    let live_arr = cap.live_events.as_array().unwrap();
    let running_frames = live_arr
        .iter()
        .filter(|f| {
            f["data"]["type"] == "attempt.event"
                && f["data"]["payload"]["event"]["type"] == "projection_updated"
        })
        .count();
    assert!(
        running_frames >= 4,
        "expected rich live running attempt.event frames, got {running_frames} in {live_arr:?}"
    );
    assert!(
        live_arr.iter().any(|f| {
            f["data"]["type"] == "attempt.event"
                && f["data"]["payload"]["event"]["type"] == "terminal_settlement"
        }),
        "expected terminal_settlement SSE frame"
    );

    // Verify settled snapshot & turn read.
    let turn = find_assistant_turn(&cap.settled_snapshot, "turn-execute-json-batch-assistant");
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
    for outer_id in ["call-exec-readonly", "call-exec-mutate"] {
        let outer = rounds
            .iter()
            .find(|r| r["toolCallId"] == outer_id)
            .unwrap_or_else(|| panic!("missing outer execute row {outer_id}"));
        assert_eq!(outer["_hiddenToolAdapter"], true);
        assert!(outer.get("toolArgs").is_some_and(|v| !v.is_null()));
        assert_eq!(outer["llmRound"], 0);
    }
    for (cid, expected_tool) in [
        ("batch-read-1", "read_file"),
        ("batch-grep-1", "grep_search"),
        ("batch-write-1", "write_file"),
    ] {
        let child = rounds
            .iter()
            .find(|r| r["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing child round {cid}: {rounds:?}"));
        assert_eq!(child["toolName"], expected_tool);
        assert_eq!(child["llmRound"], 0);
        assert_eq!(child["status"], "done");
        assert!(child.get("toolArgs").is_some_and(|v| !v.is_null()));
        let q = child["query"].as_str().unwrap_or("");
        assert!(
            !q.is_empty() && !q.eq_ignore_ascii_case("execute") && !q.trim_start().starts_with('{'),
            "settled child {cid} query must be human-readable, got {q:?}"
        );
    }

    // Verify final answer segment appears AFTER tools!
    let segments = turn["projection"]["segments"].as_array().unwrap();
    let last_tool_idx = segments
        .iter()
        .rposition(|s| s["type"] == "tool_use")
        .expect("at least one tool_use segment");
    let final_text_idx = segments
        .iter()
        .rposition(|s| s["type"] == "text" && s["terminal"] == true)
        .expect("terminal text segment");
    assert!(
        final_text_idx > last_tool_idx,
        "terminal text segment ({final_text_idx}) must appear AFTER tools ({last_tool_idx}): {segments:?}"
    );

    // Ensure settledTurnRead matches adapt_turn_read cleanly.
    assert_eq!(
        cap.settled_turn_read["turn"]["turnId"],
        "turn-execute-json-batch-assistant"
    );

    json!({
        "conversationId": conv_id,
        "turnId": "turn-execute-json-batch-assistant",
        "attemptId": "att-execute-json-batch-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
    })
}

// ── Scenario 2: execute_js_ptc_program ───────────────────────────────────────

fn run_scenario_2_execute_js_ptc_program() -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("metrics.txt"),
        "METRIC_KEY=99\ncandidate=A\nstatus=ready\n",
    )
    .unwrap();

    let conv_id = "conv-golden-execute-js-ptc";
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({"content": "Inspect metrics programmatically and ask if candidate A needs confirmation."}),
        false,
    );
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None)
        .with_storage(Arc::clone(&client), conv_id);

    let prog_parallel = r#"
const [fileText, grepText] = await Promise.all([
  tools.read_file({ path: "metrics.txt" }),
  tools.grep_search({ query: "METRIC_KEY" }),
]);
return {
  bytes: fileText.length,
  foundMetric: grepText.includes("METRIC_KEY=99"),
};
"#
    .trim();

    let prog_observe = r#"
const content = await tools.read_file({ path: "metrics.txt" });
if (content.includes("candidate=A")) {
  tools.observe("need user choice", { candidate: "A" });
}
return { skipped: true };
"#
    .trim();

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec!["Use a parallel PTC program to read and search metrics.txt."],
                text_chunks: vec![],
                calls: vec![ToolCall {
                    id: "call-ptc-parallel".into(),
                    name: "execute".into(),
                    arguments: json!({"input": prog_parallel}).to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec!["Check candidate selection with tools.observe."],
                text_chunks: vec![],
                calls: vec![ToolCall {
                    id: "call-ptc-observe".into(),
                    name: "execute".into(),
                    arguments: json!({"input": prog_observe}).to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec!["Ready to report the observation."],
                text_chunks: vec![
                    "Programmatic checks found METRIC_KEY=99; ",
                    "candidate A needs your confirmation.",
                ],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let _emitted = run_session(
        &attempt,
        "Inspect metrics programmatically and ask if candidate A needs confirmation.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
    );

    let mut norm = GoldenNormalizer::new("execute-js-ptc", &attempt, &ws, None);
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);

    let turn = find_assistant_turn(&cap.settled_snapshot, "turn-execute-js-ptc-assistant");
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();

    // First PTC program: parallel Promise.all([tools.read_file, tools.grep_search])
    let p1 = rounds
        .iter()
        .find(|r| r["_programSynthetic"] == true && r["_programCallId"] == "call-ptc-parallel")
        .expect("missing synthetic program row for call-ptc-parallel");
    assert_eq!(p1["programSource"], "execute_program");
    assert_eq!(p1["programBackend"], "local_javascript");
    assert_eq!(p1["programCode"], prog_parallel);
    assert_eq!(p1["llmRound"], 0);
    assert_eq!(p1["programStats"]["tool_calls"], 2);
    assert_eq!(p1["programStats"]["successful_tool_calls"], 2);
    assert_eq!(p1["programStats"]["parallel_stages"], 1);
    assert!(p1["programStats"]["steps"].as_u64().unwrap_or(0) > 0);
    assert_eq!(p1["programStats"]["outcome"], "completed");
    assert_eq!(p1["programResult"]["foundMetric"], true);

    let p1_children: Vec<&Value> = rounds
        .iter()
        .filter(|r| r["parentToolCallId"] == "call-ptc-parallel")
        .collect();
    assert_eq!(p1_children.len(), 2, "expected 2 PTC children: {rounds:?}");
    let p1_child_tools: BTreeSet<&str> = p1_children
        .iter()
        .filter_map(|r| r["toolName"].as_str())
        .collect();
    assert_eq!(p1_child_tools, BTreeSet::from(["read_file", "grep_search"]));

    // Outer execute row matches toolCallId + llmRound
    let outer1 = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-ptc-parallel")
        .expect("outer execute row for call-ptc-parallel");
    assert_eq!(outer1["llmRound"], 0);

    // Second PTC program: tools.observe("need user choice", { candidate: "A" })
    let p2 = rounds
        .iter()
        .find(|r| r["_programSynthetic"] == true && r["_programCallId"] == "call-ptc-observe")
        .expect("missing synthetic program row for call-ptc-observe");
    assert_eq!(p2["programSource"], "execute_program");
    assert_eq!(p2["programBackend"], "local_javascript");
    assert_eq!(p2["programCode"], prog_observe);
    assert_eq!(p2["llmRound"], 1);
    assert_eq!(p2["programStats"]["outcome"], "needs_model");
    assert_eq!(p2["programStats"]["tool_calls"], 1);
    assert_eq!(p2["programStats"]["successful_tool_calls"], 1);
    assert!(p2["programStats"]["steps"].as_u64().unwrap_or(0) > 0);
    assert_eq!(
        p2["programResult"],
        json!({
            "kind": "observation",
            "reason": "need user choice",
            "data": { "candidate": "A" }
        })
    );
    let p2_children: Vec<&Value> = rounds
        .iter()
        .filter(|r| r["parentToolCallId"] == "call-ptc-observe")
        .collect();
    assert_eq!(p2_children.len(), 1);
    assert_eq!(p2_children[0]["toolName"], "read_file");

    let outer2 = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-ptc-observe")
        .expect("outer execute row for call-ptc-observe");
    assert_eq!(outer2["llmRound"], 1);

    json!({
        "conversationId": conv_id,
        "turnId": "turn-execute-js-ptc-assistant",
        "attemptId": "att-execute-js-ptc-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
    })
}

// ── Scenario 3: direct_readonly_and_search_tools ─────────────────────────────

fn run_scenario_3_direct_readonly_and_search_tools() -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(
        ws.join("readme.md"),
        "# Golden Spec\nDIRECT_TOKEN=verified\n",
    )
    .unwrap();

    let web_fixture = LocalWebFixture::start(
        "<!doctype html><html><head><title>Golden Spec Doc</title></head>\
         <body><h1>Golden Spec Doc</h1><p>Deterministic fetched documentation body.</p></body></html>",
    );
    let fetch_url = web_fixture.url("/golden-spec");

    let conv_id = "conv-golden-direct-readonly";
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({"content": "Read readme, grep token, search tools, and fetch spec URL."}),
        false,
    );
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None)
        .with_storage(Arc::clone(&client), conv_id)
        .with_web(WebToolConfig {
            allow_private_ips: true,
            ..WebToolConfig::default()
        });

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec!["Gather workspace and web facts directly."],
                text_chunks: vec!["Checking local files, tool catalog, and spec page."],
                calls: vec![
                    ToolCall {
                        id: "call-direct-read".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "readme.md"}).to_string(),
                    },
                    ToolCall {
                        id: "call-direct-grep".into(),
                        name: "grep_search".into(),
                        arguments: json!({"query": "DIRECT_TOKEN"}).to_string(),
                    },
                    ToolCall {
                        id: "call-direct-search-tools".into(),
                        name: "search_tools".into(),
                        arguments: json!({"query": "git"}).to_string(),
                    },
                    ToolCall {
                        id: "call-direct-web-fetch".into(),
                        name: "web_fetch".into(),
                        arguments: json!({"url": fetch_url}).to_string(),
                    },
                ],
            },
            StreamStep {
                thinking_chunks: vec!["All 4 direct read-only tools succeeded."],
                text_chunks: vec![
                    "Verified DIRECT_TOKEN, git tool catalog entries, and Golden Spec Doc.",
                ],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let _emitted = run_session(
        &attempt,
        "Read readme, grep token, search tools, and fetch spec URL.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
    );

    let mut norm = GoldenNormalizer::new("direct-readonly", &attempt, &ws, Some(web_fixture.port));
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);

    // Assert live SSE events contain active ("searching"/"running") frames BEFORE settled "done".
    let live_arr = cap.live_events.as_array().unwrap();
    let saw_active_live = live_arr.iter().any(|f| {
        f["data"]["type"] == "attempt.event"
            && f["data"]["payload"]["event"]["payload"]["status"] == "running"
    });
    assert!(
        saw_active_live,
        "expected running live frames in direct_readonly_and_search_tools"
    );

    let turn = find_assistant_turn(&cap.settled_snapshot, "turn-direct-readonly-assistant");
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();
    let segments = turn["projection"]["segments"].as_array().unwrap();

    for (cid, tool_name) in [
        ("call-direct-read", "read_file"),
        ("call-direct-grep", "grep_search"),
        ("call-direct-search-tools", "search_tools"),
        ("call-direct-web-fetch", "web_fetch"),
    ] {
        let round = rounds
            .iter()
            .find(|r| r["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing ReadOnly tool round {cid} ({tool_name})"));
        assert_eq!(round["toolName"], tool_name);
        assert_eq!(round["status"], "done");
        assert!(
            segments
                .iter()
                .any(|s| s["type"] == "tool_use" && s["id"] == cid),
            "ReadOnly tool {cid} vanished from segments: {segments:?}"
        );
    }

    let search_round = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-direct-search-tools")
        .unwrap();
    assert!(
        search_round["toolSearchTotal"].as_i64().unwrap_or(0) > 0,
        "search_tools must populate toolSearchTotal: {search_round}"
    );
    let search_results = search_round["results"]
        .as_array()
        .expect("search_tools results array");
    assert!(
        search_results
            .iter()
            .any(|item| item["type"] == "tool_catalog_match"),
        "search_tools results must include tool_catalog_match rows: {search_results:?}"
    );

    let fetch_round = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-direct-web-fetch")
        .unwrap();
    let fetch_query = fetch_round["query"].as_str().unwrap_or("");
    assert!(
        !fetch_query.is_empty() && !fetch_query.trim_start().starts_with('{'),
        "web_fetch must carry human-readable query, got {fetch_query:?}"
    );

    drop(web_fixture);

    json!({
        "conversationId": conv_id,
        "turnId": "turn-direct-readonly-assistant",
        "attemptId": "att-direct-readonly-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
    })
}

// ── Scenario 4: direct_mutating_command_and_edit ─────────────────────────────

fn run_scenario_4_direct_mutating_command_and_edit() -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();
    let ws = root.path().join("ws");
    let data_root = root.path().join("data");
    fs::create_dir_all(&ws).unwrap();
    fs::create_dir_all(&data_root).unwrap();
    fs::write(ws.join("config.txt"), "mode=draft\nretries=1\n").unwrap();

    let conv_id = "conv-golden-direct-mutating";
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({"content": "Run echo hello-golden, edit config.txt, and write artifact.txt."}),
        true,
    );
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let claim = attempt
        .claim
        .clone()
        .expect("worker claim required for managed_file_write");
    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None)
        .with_storage(Arc::clone(&client), conv_id)
        .with_data_root(data_root.clone())
        .with_managed_file_write(data_root, attempt.turn_id.clone(), claim);

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec!["Run shell echo and update config.txt."],
                text_chunks: vec!["Running shell check and updating config.txt."],
                calls: vec![
                    ToolCall {
                        id: "call-mut-cmd".into(),
                        name: "run_command".into(),
                        arguments: json!({
                            "command": "echo hello-golden",
                            "description": "Echo golden verification greeting"
                        })
                        .to_string(),
                    },
                    ToolCall {
                        id: "call-mut-edit".into(),
                        name: "edit_file".into(),
                        arguments: json!({
                            "path": "config.txt",
                            "old_str": "mode=draft",
                            "new_str": "mode=golden"
                        })
                        .to_string(),
                    },
                ],
            },
            StreamStep {
                thinking_chunks: vec!["Now create artifact.txt."],
                text_chunks: vec![],
                calls: vec![ToolCall {
                    id: "call-mut-write".into(),
                    name: "write_file".into(),
                    arguments: json!({
                        "path": "artifact.txt",
                        "content": "golden-file-body\n"
                    })
                    .to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec!["All mutating steps completed."],
                text_chunks: vec![
                    "Executed echo hello-golden, updated config.txt, and wrote artifact.txt.",
                ],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let _emitted = run_session(
        &attempt,
        "Run echo hello-golden, edit config.txt, and write artifact.txt.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
    );

    assert_eq!(
        fs::read_to_string(ws.join("config.txt")).unwrap(),
        "mode=golden\nretries=1\n"
    );
    assert_eq!(
        fs::read_to_string(ws.join("artifact.txt")).unwrap(),
        "golden-file-body\n"
    );

    let mut norm = GoldenNormalizer::new("direct-mutating", &attempt, &ws, None);
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);

    let turn = find_assistant_turn(&cap.settled_snapshot, "turn-direct-mutating-assistant");
    assert_eq!(turn["status"], "completed");
    let rounds = turn["projection"]["toolRounds"].as_array().unwrap();

    let cmd = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-mut-cmd")
        .expect("missing run_command round");
    assert_eq!(cmd["status"], "done");
    assert_eq!(cmd["query"], "Echo golden verification greeting");
    assert!(cmd.get("toolArgs").is_some_and(|v| !v.is_null()));
    assert_eq!(cmd["results"][0]["command"], "echo hello-golden");
    assert_eq!(cmd["results"][0]["exitCode"], 0);

    for (cid, tool_name) in [
        ("call-mut-edit", "edit_file"),
        ("call-mut-write", "write_file"),
    ] {
        let r = rounds
            .iter()
            .find(|row| row["toolCallId"] == cid)
            .unwrap_or_else(|| panic!("missing {tool_name} round {cid}"));
        assert_eq!(r["status"], "done");
        assert!(r.get("toolArgs").is_some_and(|v| !v.is_null()));
        assert_eq!(
            r["results"][0]["writeOk"], true,
            "{tool_name} must report results[0].writeOk == true: {r}"
        );
    }

    let file_changes = &turn["projection"]["fileChanges"];
    assert_eq!(
        file_changes["count"], 2,
        "expected 2 fileChanges entries (config.txt + artifact.txt): {file_changes}"
    );
    let paths: BTreeSet<&str> = file_changes["files"]
        .as_array()
        .expect("fileChanges.files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(paths, BTreeSet::from(["artifact.txt", "config.txt"]));

    json!({
        "conversationId": conv_id,
        "turnId": "turn-direct-mutating-assistant",
        "attemptId": "att-direct-mutating-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
    })
}

// ── Scenario 5: multi_round_narration_and_storage_parity ─────────────────────

fn run_multi_round_against_client(
    client: Arc<StorageV2Client>,
    ws: &Path,
    conv_id: &str,
    scenario_tag: &str,
) -> CapturedScenario {
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({"content": "Check status.txt and report."}),
        true,
    );
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let tools = ProductionToolPort::new(
        ws.to_path_buf(),
        OWNER_ID,
        attempt.task_id.clone(),
        None,
        None,
    )
    .with_storage(Arc::clone(&client), conv_id);

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec!["R1 thinking"],
                text_chunks: vec!["Checking workspace..."],
                calls: vec![ToolCall {
                    id: "call-parity-read".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "status.txt"}).to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec!["R2 final thought"],
                text_chunks: vec!["All checked."],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let _emitted = run_session(
        &attempt,
        "Check status.txt and report.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            ..RuntimeOptions::default()
        },
    );

    let mut norm = GoldenNormalizer::new(scenario_tag, &attempt, ws, None);
    capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm)
}

fn segment_signature(turn: &Value) -> Vec<(String, String, Option<String>)> {
    turn["projection"]["segments"]
        .as_array()
        .expect("projection.segments array")
        .iter()
        .map(|s| {
            (
                s["type"].as_str().unwrap_or("").to_owned(),
                s["blockId"].as_str().unwrap_or("").to_owned(),
                s.get("text").and_then(Value::as_str).map(str::to_owned),
            )
        })
        .collect()
}

fn run_scenario_5_multi_round_narration_and_storage_parity() -> Value {
    let root = tempfile::tempdir().unwrap();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("status.txt"), "workspace=healthy\n").unwrap();

    let conv_id = "conv-golden-multi-round-parity";

    // Run against REAL TofuDB
    let tofudb = IsolatedTofuDb::start(&root.path().join("tofudb"));
    let tofudb_cap =
        run_multi_round_against_client(tofudb.client(), &ws, conv_id, "multi-round-parity");

    // Run identical session against REAL tofu-sql-authority (SQLite)
    let sqlite = IsolatedSqlSidecar::start(&root.path().join("sqlite"));
    let sqlite_cap =
        run_multi_round_against_client(sqlite.client(), &ws, conv_id, "multi-round-parity");

    let tofudb_turn = find_assistant_turn(
        &tofudb_cap.settled_snapshot,
        "turn-multi-round-parity-assistant",
    );
    let sqlite_turn = find_assistant_turn(
        &sqlite_cap.settled_snapshot,
        "turn-multi-round-parity-assistant",
    );

    let expected_segments = vec![
        (
            "thinking".to_owned(),
            "thinking:attempt-att-multi-round-parity-1:llm-0".to_owned(),
            Some("R1 thinking".to_owned()),
        ),
        (
            "text".to_owned(),
            "text:attempt-att-multi-round-parity-1:llm-0".to_owned(),
            Some("Checking workspace...".to_owned()),
        ),
        (
            "tool_use".to_owned(),
            "tool:call-parity-read".to_owned(),
            None,
        ),
        (
            "thinking".to_owned(),
            "thinking:terminal".to_owned(),
            Some("R2 final thought".to_owned()),
        ),
        (
            "text".to_owned(),
            "text:terminal".to_owned(),
            Some("All checked.".to_owned()),
        ),
    ];

    let tofudb_sig = segment_signature(tofudb_turn);
    let sqlite_sig = segment_signature(sqlite_turn);
    assert_eq!(
        tofudb_sig, expected_segments,
        "TofuDB multi-round segments drifted: {tofudb_turn}"
    );
    assert_eq!(
        sqlite_sig, expected_segments,
        "SQLite authority multi-round segments drifted: {sqlite_turn}"
    );
    assert_eq!(
        tofudb_sig, sqlite_sig,
        "TofuDB vs SQLite segment ordering parity mismatch!"
    );

    // Also verify settled turn.read parity on both authorities.
    assert_eq!(
        segment_signature(&tofudb_cap.settled_turn_read["turn"]),
        expected_segments
    );
    assert_eq!(
        segment_signature(&sqlite_cap.settled_turn_read["turn"]),
        expected_segments
    );

    json!({
        "conversationId": conv_id,
        "turnId": "turn-multi-round-parity-assistant",
        "attemptId": "att-multi-round-parity-1",
        "initialSnapshot": tofudb_cap.initial_snapshot,
        "liveEvents": tofudb_cap.live_events,
        "settledSnapshot": tofudb_cap.settled_snapshot,
        "settledTurnRead": tofudb_cap.settled_turn_read,
        "lazyToolResults": tofudb_cap.lazy_tool_results,
        "sqliteSettledSnapshot": sqlite_cap.settled_snapshot,
        "sqliteSettledTurnRead": sqlite_cap.settled_turn_read,
    })
}

// ── Scenario 6: schema_rejection_and_legacy_initiator ────────────────────────

/// Thin adapter over real `StorageV2Client` that simulates an unmigrated legacy
/// stored row still containing top-level `projection.initiator` on read, proving
/// `NativeRoutes` (`adapt_turn_read`) folds it cleanly into `projection.origin`.
struct LegacyInitiatorInjectingApiPort {
    client: Arc<StorageV2Client>,
    target_turn_id: String,
}

fn inject_legacy_initiator_on_turn(turn: &mut Value, target_turn_id: &str) {
    if turn.get("turnId").and_then(Value::as_str) != Some(target_turn_id) {
        return;
    }
    if let Some(proj) = turn.get_mut("projection").and_then(Value::as_object_mut) {
        proj.remove("origin");
        proj.insert("initiator".to_owned(), json!("operator"));
        proj.insert("_fromConv".to_owned(), json!("conv-legacy-root"));
    }
}

impl ApiStoragePort for LegacyInitiatorInjectingApiPort {
    fn bound_tenant_id(&self) -> Option<u64> {
        self.client.tenant_id()
    }

    fn bound_tofudb_tenant(&self) -> Option<u64> {
        self.client.tenant_id()
    }

    fn query(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
    ) -> Result<Value, RouteStorageError> {
        let mut val = self
            .client
            .query(operation, Some(payload), None, None)
            .map_err(RouteStorageError::from_storage_error)?;
        if operation == "turn.sync.snapshot" {
            if let Some(turns) = val.get_mut("turns").and_then(Value::as_array_mut) {
                for t in turns {
                    inject_legacy_initiator_on_turn(t, &self.target_turn_id);
                }
            }
        } else if operation == "turn.get" {
            inject_legacy_initiator_on_turn(&mut val, &self.target_turn_id);
        }
        Ok(val)
    }

    fn command(
        &self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
    ) -> Result<Value, RouteStorageError> {
        self.client
            .command(operation, Some(payload), command_id, None)
            .map_err(RouteStorageError::from_storage_error)
    }
}

/// Thin adapter over real `StorageConversationSyncStore` that injects a legacy
/// top-level `projection.initiator` into `turn.upsert` change rows returned by
/// `turn.sync.changes`, proving `ConversationSse` folds it cleanly on SSE wire.
struct LegacyInitiatorInjectingSyncStore {
    inner: StorageConversationSyncStore,
    target_turn_id: String,
}

impl ConversationSyncStore for LegacyInitiatorInjectingSyncStore {
    fn changes(
        &self,
        request: &ChangesRequest,
        cancellation: Option<&Cancellation>,
    ) -> Result<Option<Value>, SyncStorageError> {
        let mut result = self.inner.changes(request, cancellation)?;
        if let Some(ref mut page) = result {
            if let Some(changes) = page.get_mut("changes").and_then(Value::as_array_mut) {
                for ch in changes {
                    if let Some(turns) = ch
                        .get_mut("payload")
                        .and_then(|p| p.get_mut("turns"))
                        .and_then(Value::as_array_mut)
                    {
                        for t in turns {
                            inject_legacy_initiator_on_turn(t, &self.target_turn_id);
                        }
                    }
                }
            }
        }
        Ok(result)
    }

    fn task_event(
        &self,
        task_id: &str,
        sequence: i64,
        user_id: i64,
    ) -> Result<Option<Value>, SyncStorageError> {
        self.inner.task_event(task_id, sequence, user_id)
    }
}

fn run_scenario_6_schema_rejection_and_legacy_initiator() -> Value {
    let root = tempfile::tempdir().unwrap();
    let db = IsolatedTofuDb::start(&root.path().join("db"));
    let client = db.client();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("valid.txt"), "recovered-after-rejection\n").unwrap();

    let conv_id = "conv-golden-rejection-and-legacy";
    // Seed input turn with legacy top-level `projection.initiator` + `_fromConv` so TofuDB
    // write-side folding is verified directly too.
    let attempt = bootstrap_attempt(
        &client,
        conv_id,
        json!({
            "content": "Validate malformed read_file arguments and legacy initiator folding.",
            "initiator": "operator",
            "_fromConv": "conv-legacy-root"
        }),
        false,
    );

    // Direct TofuDB read must already have folded `initiator` on write.
    let raw_input_turn =
        read_turn_record(&client, OWNER_ID, conv_id, &attempt.input_turn_id).unwrap();
    assert!(
        raw_input_turn["projection"].get("initiator").is_none(),
        "TofuDB write path must fold projection.initiator into origin: {raw_input_turn}"
    );
    assert_eq!(
        raw_input_turn["projection"]["origin"],
        json!({
            "blockId": "origin",
            "initiator": "operator",
            "sourceConversationId": "conv-legacy-root"
        })
    );

    // Mount FrontHost over the LegacyInitiatorInjecting adapters so read-side `adapt_turn_read`
    // AND `conversation_sse` ALSO receive an unmigrated raw legacy `projection.initiator` row
    // and must fold it cleanly before reaching the wire!
    let legacy_routes = NativeRoutes::with_store(Arc::new(LegacyInitiatorInjectingApiPort {
        client: Arc::clone(&client),
        target_turn_id: attempt.input_turn_id.clone(),
    }));
    let legacy_sse = ConversationSse::new(Arc::new(LegacyInitiatorInjectingSyncStore {
        inner: StorageConversationSyncStore::new(Arc::clone(&client)),
        target_turn_id: attempt.input_turn_id.clone(),
    }));
    let bridge = FrontHostBridge::with_custom(legacy_routes, legacy_sse);

    let initial_snapshot = bridge.get_sync_snapshot(conv_id);
    // Also capture SSE frames from sequence 0 so the `turn.upsert` carrying the legacy input turn
    // passes through `ConversationSse`'s `fold_change_projection_initiator`!
    let pre_run_sync_seq = initial_snapshot["syncSeq"].as_i64().unwrap_or(0);
    let legacy_upsert_frames = bridge.replay_sse_frames(conv_id, None, pre_run_sync_seq);

    let mut schemas = HashMap::new();
    schemas.insert(
        "read_file".to_owned(),
        json!({
            "type": "object",
            "required": ["path"],
            "additionalProperties": false,
            "properties": {
                "path": { "type": "string", "minLength": 1 }
            }
        }),
    );

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None)
        .with_storage(Arc::clone(&client), conv_id);

    let provider = ScriptedProvider {
        steps: vec![
            StreamStep {
                thinking_chunks: vec![
                    "Attempt read_file with missing required path to exercise rejection.",
                ],
                text_chunks: vec![],
                calls: vec![ToolCall {
                    id: "call-invalid-schema".into(),
                    name: "read_file".into(),
                    arguments: json!({"badField": 42}).to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec![
                    "The malformed tool call was rejected; retry with valid path.",
                ],
                text_chunks: vec![],
                calls: vec![ToolCall {
                    id: "call-valid-recovery".into(),
                    name: "read_file".into(),
                    arguments: json!({"path": "valid.txt"}).to_string(),
                }],
            },
            StreamStep {
                thinking_chunks: vec!["Recovery read succeeded."],
                text_chunks: vec!["Schema rejection handled cleanly and valid.txt was read."],
                calls: Vec::new(),
            },
        ],
        cursor: AtomicUsize::new(0),
    };

    let _emitted = run_session(
        &attempt,
        "Validate malformed read_file arguments and legacy initiator folding.",
        &provider,
        &tools,
        RuntimeOptions {
            enable_tool_input_repair: true,
            tool_schemas: Some(&schemas),
            ..RuntimeOptions::default()
        },
    );

    let mut norm = GoldenNormalizer::new("rejection-legacy", &attempt, &ws, None);
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);
    let legacy_input_turn_read =
        norm.normalize_value(None, &bridge.get_turn_read(conv_id, &attempt.input_turn_id));
    let legacy_upsert_sse = norm.normalize_sse_frames(&legacy_upsert_frames);

    // Assert schema rejection descriptor on the assistant turn.
    let assistant_turn =
        find_assistant_turn(&cap.settled_snapshot, "turn-rejection-legacy-assistant");
    assert_eq!(
        assistant_turn["status"], "completed",
        "unexpected assistant_turn status: {assistant_turn}"
    );
    let rounds = assistant_turn["projection"]["toolRounds"]
        .as_array()
        .unwrap();
    let rejected = rounds
        .iter()
        .find(|r| r["toolCallId"] == "call-invalid-schema")
        .expect("missing rejected tool round");
    assert_eq!(rejected["status"], "rejected");
    let desc = rejected["rejection"]
        .as_object()
        .expect("structured rejection descriptor");
    assert_eq!(desc["kind"], "schema_validation");
    assert_eq!(desc["tool"], "read_file");
    assert!(desc
        .get("attempted")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty()));
    assert!(desc
        .get("reason")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty()));

    // Assert legacy `projection.initiator` was folded cleanly in snapshot, turn.read, AND SSE!
    let human_turn = find_assistant_turn(&cap.settled_snapshot, "turn-rejection-legacy-human");
    assert!(
        human_turn["projection"].get("initiator").is_none(),
        "settledSnapshot must not contain top-level projection.initiator: {human_turn}"
    );
    assert_eq!(
        human_turn["projection"]["origin"],
        json!({
            "blockId": "origin",
            "initiator": "operator",
            "sourceConversationId": "conv-legacy-root"
        })
    );
    assert!(
        legacy_input_turn_read["turn"]["projection"]
            .get("initiator")
            .is_none(),
        "turn.read (adapt_turn_read) must not contain top-level projection.initiator"
    );
    assert_eq!(
        legacy_input_turn_read["turn"]["projection"]["origin"],
        json!({
            "blockId": "origin",
            "initiator": "operator",
            "sourceConversationId": "conv-legacy-root"
        })
    );
    let upsert_frames = legacy_upsert_sse.as_array().unwrap();
    let mut saw_folded_upsert = false;
    for frame in upsert_frames {
        if let Some(turns) = frame["data"]["payload"]["turns"].as_array() {
            for t in turns {
                assert!(
                    t["projection"].get("initiator").is_none(),
                    "SSE frame leaked top-level projection.initiator: {frame}"
                );
                if t["turnId"] == "turn-rejection-legacy-human" {
                    assert_eq!(
                        t["projection"]["origin"],
                        json!({
                            "blockId": "origin",
                            "initiator": "operator",
                            "sourceConversationId": "conv-legacy-root"
                        })
                    );
                    saw_folded_upsert = true;
                }
            }
        }
    }
    assert!(
        saw_folded_upsert,
        "expected SSE turn.upsert frame with folded legacy initiator"
    );

    json!({
        "conversationId": conv_id,
        "turnId": "turn-rejection-legacy-assistant",
        "humanTurnId": "turn-rejection-legacy-human",
        "attemptId": "att-rejection-legacy-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "legacyUpsertSseEvents": legacy_upsert_sse,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "legacyInputTurnRead": legacy_input_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
    })
}

// ── Canonical Drift Comparison (Thread-Order Tolerant for Parallel Batches) ──

/// Canonicalize a scenario value so concurrent OS-thread scheduling order within
/// Merge contiguous backpressure-coalesceable `delta` `attempt.event` frames
/// into a single logical delta frame carrying the exact concatenated `thinking`
/// and `content` text, so asynchronous delta coalescing in `StreamingDeltaShared`
/// never causes flaky drift failures while every emitted character, `phase`,
/// structural frame, and settled projection is checked with exact equality.
fn merge_contiguous_delta_frames(events: &[Value]) -> Vec<Value> {
    fn is_pure_delta(ev: &Value) -> bool {
        ev["data"]["type"] == "attempt.event"
            && ev["data"]["payload"]["event"]["type"] == "projection_updated"
            && ev["data"]["payload"]["event"]["payload"]["updateKind"] == "delta"
    }
    fn collect_append_text(ev: &Value, thinking: &mut String, content: &mut String) {
        if let Some(ops) = ev
            .pointer("/data/payload/event/payload/projectionPatch/operations")
            .and_then(Value::as_array)
        {
            for op in ops {
                if op["op"] == "append_text" {
                    let path = op["path"].as_array();
                    let val = op["value"].as_str().unwrap_or("");
                    if path.is_some_and(|p| p.len() == 1 && p[0] == "thinking") {
                        thinking.push_str(val);
                    } else if path.is_some_and(|p| p.len() == 1 && p[0] == "content") {
                        content.push_str(val);
                    }
                }
            }
        }
    }
    let mut merged: Vec<Value> = Vec::with_capacity(events.len());
    let mut i = 0;
    while i < events.len() {
        if !is_pure_delta(&events[i]) {
            merged.push(events[i].clone());
            i += 1;
            continue;
        }
        let mut thinking = String::new();
        let mut content = String::new();
        let mut representative = events[i].clone();
        while i < events.len() && is_pure_delta(&events[i]) {
            collect_append_text(&events[i], &mut thinking, &mut content);
            representative = events[i].clone();
            i += 1;
        }
        let mut ops = Vec::new();
        if !thinking.is_empty() {
            ops.push(json!({"op": "append_text", "path": ["thinking"], "value": thinking}));
        }
        if !content.is_empty() {
            ops.push(json!({"op": "append_text", "path": ["content"], "value": content}));
        }
        if let Some(patch) = representative
            .pointer_mut("/data/payload/event/payload/projectionPatch")
            .and_then(Value::as_object_mut)
        {
            patch.insert("operations".into(), Value::Array(ops));
        }
        merged.push(representative);
    }
    merged
}

fn strip_delta_coalescing_sequence_fields(scenario: &mut Value) {
    if let Some(events) = scenario.get_mut("liveEvents").and_then(Value::as_array_mut) {
        *events = merge_contiguous_delta_frames(events);
        for ev in events.iter_mut() {
            if let Some(obj) = ev.as_object_mut() {
                obj.remove("id");
            }
            if let Some(data) = ev.get_mut("data").and_then(Value::as_object_mut) {
                data.remove("syncSeq");
                data.remove("cursor");
                data.remove("conversationRevision");
            }
            if let Some(attempt_ev) = ev
                .pointer_mut("/data/payload/event")
                .and_then(Value::as_object_mut)
            {
                attempt_ev.remove("eventId");
                attempt_ev.remove("seq");
                attempt_ev.remove("projectionRevision");
                if let Some(payload) = attempt_ev.get_mut("payload").and_then(Value::as_object_mut)
                {
                    payload.remove("projectionRevision");
                    if let Some(patch) = payload
                        .get_mut("projectionPatch")
                        .and_then(Value::as_object_mut)
                    {
                        patch.remove("baseProjectionRevision");
                        patch.remove("targetProjectionRevision");
                    }
                    if let Some(turn_state) =
                        payload.get_mut("turnState").and_then(Value::as_object_mut)
                    {
                        turn_state.remove("projectionRevision");
                    }
                }
            }
            if let Some(turn) = ev
                .pointer_mut("/data/payload/turn")
                .and_then(Value::as_object_mut)
            {
                turn.remove("projectionRevision");
            }
        }
    }
    for key in [
        "settledSnapshot",
        "settledTurnRead",
        "sqliteSettledSnapshot",
        "sqliteSettledTurnRead",
    ] {
        if let Some(holder) = scenario.get_mut(key) {
            if let Some(turns) = holder.get_mut("turns").and_then(Value::as_array_mut) {
                for t in turns {
                    if let Some(proj) = t.get_mut("projection") {
                        canonicalize_streaming_status_counts(proj);
                    }
                    if let Some(obj) = t.as_object_mut() {
                        obj.remove("projectionRevision");
                        obj.remove("modelContextRevision");
                    }
                }
            }
            if let Some(turn) = holder.get_mut("turn") {
                if let Some(proj) = turn.get_mut("projection") {
                    canonicalize_streaming_status_counts(proj);
                }
                if let Some(obj) = turn.as_object_mut() {
                    obj.remove("projectionRevision");
                    obj.remove("modelContextRevision");
                }
            }
            if let Some(obj) = holder.as_object_mut() {
                obj.remove("cursor");
                obj.remove("syncSeq");
                obj.remove("conversationRevision");
            }
        }
    }
}

/// Canonicalize non-deterministic sibling ordering and delta coalescing counts
/// so OS thread scheduling in `std::thread::scope` (parallel tool batches and
/// asynchronous delta coalescing) cannot cause spurious drift failures while
/// every emitted character, contract field, status, phase, segment type, and
/// per-tool lifecycle transition is checked with exact equality.
fn canonicalize_for_drift_check(scenario_name: &str, scenario: &Value) -> Value {
    let is_parallel_scenario = matches!(
        scenario_name,
        "execute_json_batch" | "execute_js_ptc_program" | "direct_readonly_and_search_tools"
    );
    let mut out = scenario.clone();
    if !is_parallel_scenario {
        strip_delta_coalescing_sequence_fields(&mut out);
        return out;
    }

    for key in ["settledSnapshot", "settledTurnRead"] {
        if let Some(val) = out.get_mut(key) {
            canonicalize_parallel_projection_holder(val);
        }
    }
    // For liveEvents in parallel scenarios, merge contiguous delta frames first
    // so backpressure coalescing does not vary frameCount, then compare the
    // sorted per-frame signature (including merged delta text & phase) and the
    // exact terminal_settlement frame.
    if let Some(raw_events) = out["liveEvents"].as_array().cloned() {
        let events = merge_contiguous_delta_frames(&raw_events);
        let mut signatures: Vec<Value> = events
            .iter()
            .map(|ev| {
                let ev_type = ev["data"]["type"].as_str().unwrap_or("");
                let attempt_ev_type = ev["data"]["payload"]["event"]["type"]
                    .as_str()
                    .unwrap_or("");
                let update_kind = ev["data"]["payload"]["event"]["payload"]["updateKind"]
                    .as_str()
                    .unwrap_or("");
                let status = ev["data"]["payload"]["event"]["payload"]["status"]
                    .as_str()
                    .unwrap_or("");
                let phase_name = ev
                    .pointer("/data/payload/event/payload/phase/phase")
                    .cloned()
                    .unwrap_or(Value::Null);
                let delta_ops = if update_kind == "delta" {
                    ev.pointer("/data/payload/event/payload/projectionPatch/operations")
                        .cloned()
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                };
                json!({
                    "type": ev_type,
                    "eventType": attempt_ev_type,
                    "updateKind": update_kind,
                    "status": status,
                    "phase": phase_name,
                    "deltaOps": delta_ops,
                })
            })
            .collect();
        signatures.sort_by_key(|v| v.to_string());
        let mut terminal = events
            .iter()
            .rev()
            .find(|ev| ev["data"]["payload"]["event"]["type"] == "terminal_settlement")
            .cloned()
            .unwrap_or(Value::Null);
        if let Some(proj) = terminal.pointer_mut("/data/payload/event/payload/projection") {
            canonicalize_projection(proj);
        }
        // Strip seq/revision/cursor numbers that vary only with thread interleaving order.
        if let Some(obj) = terminal.as_object_mut() {
            obj.remove("id");
        }
        if let Some(data_obj) = terminal.get_mut("data").and_then(Value::as_object_mut) {
            data_obj.remove("syncSeq");
        }
        if let Some(ev_obj) = terminal
            .pointer_mut("/data/payload/event")
            .and_then(Value::as_object_mut)
        {
            ev_obj.remove("eventId");
            ev_obj.remove("seq");
            ev_obj.remove("projectionRevision");
            if let Some(p_obj) = ev_obj.get_mut("payload").and_then(Value::as_object_mut) {
                p_obj.remove("projectionRevision");
                p_obj.remove("projectionPatch");
            }
        }
        out["liveEvents"] = json!({
            "frameCount": events.len(),
            "sortedFrameSignatures": signatures,
            "terminalFrame": terminal,
        });
    }
    if let Some(lazy) = out
        .get_mut("lazyToolResults")
        .and_then(Value::as_object_mut)
    {
        // Round indices inside a parallel batch can swap if thread completion swaps;
        // compare the sorted values instead of raw index keys.
        let mut vals: Vec<Value> = lazy.values().cloned().collect();
        vals.sort_by_key(|v| v.to_string());
        out["lazyToolResults"] = Value::Array(vals);
    }
    out
}

fn canonicalize_streaming_status_counts(proj: &mut Value) {
    if let Some(history) = proj
        .pointer_mut("/timingTrace/statusHistory")
        .and_then(Value::as_array_mut)
    {
        for entry in history.iter_mut() {
            if let Some(obj) = entry.as_object_mut() {
                if obj.get("phase").and_then(Value::as_str) == Some("streaming")
                    && obj.get("count").and_then(Value::as_u64).unwrap_or(0) >= 1
                {
                    obj.insert("count".into(), json!(1));
                }
            }
        }
    }
}

fn canonicalize_parallel_projection_holder(val: &mut Value) {
    if let Some(turns) = val.get_mut("turns").and_then(Value::as_array_mut) {
        for t in turns {
            if let Some(proj) = t.get_mut("projection") {
                canonicalize_projection(proj);
            }
            if let Some(obj) = t.as_object_mut() {
                obj.remove("projectionRevision");
                obj.remove("modelContextRevision");
            }
        }
    }
    if let Some(turn) = val.get_mut("turn") {
        if let Some(proj) = turn.get_mut("projection") {
            canonicalize_projection(proj);
        }
        if let Some(obj) = turn.as_object_mut() {
            obj.remove("projectionRevision");
            obj.remove("modelContextRevision");
        }
    }
    if let Some(obj) = val.as_object_mut() {
        obj.remove("cursor");
        obj.remove("syncSeq");
        obj.remove("conversationRevision");
    }
}

fn canonicalize_gw_child_id(s: &str) -> String {
    if let Some((prefix, rest)) = s.split_once("__gw_") {
        if let Some((digits, tail)) = rest.split_once('_') {
            if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                return format!("{prefix}__gw_N_{tail}");
            }
        }
    }
    s.to_owned()
}

fn canonicalize_projection(proj: &mut Value) {
    canonicalize_streaming_status_counts(proj);
    let Some(map) = proj.as_object_mut() else {
        return;
    };
    // Build a stable sort key for toolRounds by (llmRound, toolName, query, toolCallId_prefix)
    // and clear thread-assigned roundNum & parallel childCallIds ordering.
    if let Some(rounds) = map.get_mut("toolRounds").and_then(Value::as_array_mut) {
        for r in rounds.iter_mut() {
            if let Some(robj) = r.as_object_mut() {
                if robj.get("roundNum").and_then(Value::as_i64).unwrap_or(0) >= 8_700_000 {
                    robj.insert("roundNum".into(), json!(8_700_000));
                }
                if let Some(cid) = robj.get("toolCallId").and_then(Value::as_str) {
                    robj.insert("toolCallId".into(), json!(canonicalize_gw_child_id(cid)));
                }
                if let Some(arr) = robj.get_mut("childCallIds").and_then(Value::as_array_mut) {
                    for item in arr.iter_mut() {
                        if let Some(s) = item.as_str() {
                            *item = json!(canonicalize_gw_child_id(s));
                        }
                    }
                    arr.sort_by_key(|v| v.as_str().unwrap_or("").to_owned());
                }
                if let Some(arr) = robj.get_mut("childToolNames").and_then(Value::as_array_mut) {
                    arr.sort_by_key(|v| v.as_str().unwrap_or("").to_owned());
                }
                if let Some(snap) = robj
                    .get_mut("_snapshotToolResult")
                    .and_then(Value::as_object_mut)
                {
                    snap.remove("roundIndex");
                    snap.remove("projectionRevision");
                }
                // `toolContent` for parallel `execute` batches is a JSON summary whose `results`
                // order matches execution order, already verified in exact assertions above.
                if robj.get("toolName").and_then(Value::as_str) == Some("execute") {
                    robj.remove("toolContent");
                }
            }
        }
        rounds.sort_by_key(|r| {
            format!(
                "{:04}:{}:{}:{}:{}",
                r["llmRound"].as_i64().unwrap_or(-1) + 1,
                r["_programSynthetic"].as_bool().unwrap_or(false),
                r["toolName"].as_str().unwrap_or(""),
                r["toolCallId"].as_str().unwrap_or(""),
                r["_programCallId"].as_str().unwrap_or(""),
            )
        });
    }
    if let Some(segments) = map.get_mut("segments").and_then(Value::as_array_mut) {
        for seg in segments.iter_mut() {
            if let Some(sobj) = seg.as_object_mut() {
                if sobj.get("roundNum").and_then(Value::as_i64).unwrap_or(0) >= 8_700_000 {
                    sobj.insert("roundNum".into(), json!(8_700_000));
                }
                if let Some(id) = sobj.get("id").and_then(Value::as_str) {
                    sobj.insert("id".into(), json!(canonicalize_gw_child_id(id)));
                }
                if let Some(bid) = sobj.get("blockId").and_then(Value::as_str) {
                    if let Some(rest) = bid.strip_prefix("tool:") {
                        sobj.insert(
                            "blockId".into(),
                            json!(format!("tool:{}", canonicalize_gw_child_id(rest))),
                        );
                    }
                }
            }
        }
        // Preserve chronological order across rounds and relative to text/thinking segments,
        // sorting only contiguous runs of `tool_use` segments with the same `llmRound`.
        let mut i = 0;
        while i < segments.len() {
            if segments[i]["type"] == "tool_use" {
                let llm_round = segments[i]["llmRound"].clone();
                let start = i;
                while i < segments.len()
                    && segments[i]["type"] == "tool_use"
                    && segments[i]["llmRound"] == llm_round
                {
                    i += 1;
                }
                segments[start..i].sort_by_key(|s| {
                    format!(
                        "{}:{}",
                        s["name"].as_str().unwrap_or(""),
                        s["id"].as_str().unwrap_or(""),
                    )
                });
            } else {
                i += 1;
            }
        }
    }
    if let Some(spans) = map
        .get_mut("timingTrace")
        .and_then(Value::as_object_mut)
        .and_then(|tt| tt.get_mut("spans"))
        .and_then(Value::as_array_mut)
    {
        // Parallel tool batches finish in OS thread order, so sort contiguous `tool`
        // spans deterministically and re-number positional `tool-<idx>` spanIds.
        let mut i = 0;
        let mut tool_idx = 0usize;
        while i < spans.len() {
            if spans[i]["kind"] == "tool" {
                let start = i;
                while i < spans.len() && spans[i]["kind"] == "tool" {
                    i += 1;
                }
                spans[start..i].sort_by_key(|s| {
                    format!(
                        "{}:{}:{}",
                        s["parent"].as_str().unwrap_or(""),
                        s["name"].as_str().unwrap_or(""),
                        s["attrs"]["query"].as_str().unwrap_or(""),
                    )
                });
                for s in &mut spans[start..i] {
                    if let Some(obj) = s.as_object_mut() {
                        obj.insert("spanId".into(), json!(format!("tool-{tool_idx}")));
                    }
                    tool_idx += 1;
                }
            } else {
                i += 1;
            }
        }
    }
}

// ── Scenario 7: telemetry_usage_cost_and_interrupted_accounting ──────────────

struct MeteredScriptedProvider {
    steps: Vec<(StreamStep, Value, bool)>,
    cursor: AtomicUsize,
}

impl ProviderPort for MeteredScriptedProvider {
    fn stream(
        &self,
        _request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let idx = self.cursor.fetch_add(1, Ordering::SeqCst);
        let Some((step, usage, cancel_mid_stream)) = self.steps.get(idx) else {
            return ProviderOutcome::Internal {
                detail: format!("metered scripted provider exhausted at step {idx}"),
            };
        };
        let mut full_text = String::new();
        for chunk in &step.thinking_chunks {
            if !chunk.is_empty() {
                on_item(StreamItem::Thinking((*chunk).to_owned()));
            }
        }
        for chunk in &step.text_chunks {
            if !chunk.is_empty() {
                full_text.push_str(chunk);
                on_item(StreamItem::Text((*chunk).to_owned()));
            }
        }
        if *cancel_mid_stream {
            cancel.cancel("user_abort");
            if usage.as_object().is_some_and(|m| !m.is_empty()) {
                on_item(StreamItem::Usage(usage.clone()));
            }
            return ProviderOutcome::Cancelled {
                partial_text: full_text,
            };
        }
        for call in &step.calls {
            on_item(StreamItem::ToolCall(call.clone()));
        }
        ProviderOutcome::Completed {
            text: full_text,
            tool_calls: step.calls.clone(),
            finish_reason: if step.calls.is_empty() {
                "stop".into()
            } else {
                "tool_calls".into()
            },
            usage: usage.clone(),
            reasoning_blocks: Vec::new(),
        }
    }
}

fn run_scenario_7_telemetry_usage_cost_and_interrupted_accounting() -> Value {
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    fs::create_dir_all(&ws).unwrap();
    fs::write(ws.join("metrics.txt"), "revenue=4200\n").unwrap();

    let db = IsolatedTofuDb::start(&dir.path().join("tofudb"));
    let client = db.client();
    let bridge = FrontHostBridge::from_client(Arc::clone(&client));

    // 7a: Completed multi-round turn on real claude-opus-4-6 with cache read/write + reasoning tokens.
    let conv_id = "conv-golden-telemetry-usage-cost";
    let now = now_unix_ms();
    let pair = client
        .command(
            "turn.create_pair",
            json!({
                "conversation_id": conv_id,
                "user_id": OWNER_ID,
                "command_id": format!("pair-{conv_id}"),
                "input_projection": {"content": "Check metrics.txt and summarize."},
                "config": {"model": "claude-opus-4-6"},
                "now": now,
                "conversation_defaults": {
                    "allowCreate": true,
                    "title": conv_id,
                    "createdAt": now,
                    "settings": {"model": "claude-opus-4-6", "thinkingDepth": "high"},
                },
            })
            .as_object(),
            Some(&format!("pair-{conv_id}")),
            None,
        )
        .unwrap();
    let input_turn_id = pair["inputTurn"]["turnId"]
        .as_str()
        .or_else(|| pair["submittedTurn"]["turnId"].as_str())
        .unwrap_or("")
        .to_owned();
    let turn_id = pair["attempt"]["turnId"].as_str().unwrap().to_owned();
    let attempt_id = pair["attempt"]["attemptId"].as_str().unwrap().to_owned();
    let task_id = format!("golden-stream:{attempt_id}");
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
    let head = read_turn_record(&client, OWNER_ID, conv_id, &turn_id).unwrap();
    let base_revision = head["projectionRevision"].as_u64().unwrap();
    let identity = StorageIdentity {
        owner_user_id: OWNER_ID,
        conversation_id: conv_id.to_owned(),
        task_id: task_id.clone(),
        turn_id: turn_id.clone(),
        attempt_id: attempt_id.clone(),
    };
    let projection = Arc::new(
        LiveProjection::new(base_revision, 1, String::new(), String::new(), Vec::new())
            .with_turn_metadata(
                Some("claude-opus-4-6".to_owned()),
                Some("anthropic-direct".to_owned()),
                Some("high".to_owned()),
            ),
    );
    let store = StorageV2DurableStore::new(
        Arc::clone(&client),
        identity,
        CheckpointArchive {
            archive_id: format!("ckpt-{attempt_id}"),
            created_at_ms: now,
        },
        projection,
        Arc::new(TestNoopRequeue),
    )
    .unwrap();
    let attempt = BootstrappedAttempt {
        conv_id: conv_id.to_owned(),
        input_turn_id,
        turn_id,
        attempt_id,
        task_id,
        claim: None,
        store,
    };
    let initial_snapshot = bridge.get_sync_snapshot(conv_id);

    let tools = ProductionToolPort::new(ws.clone(), OWNER_ID, attempt.task_id.clone(), None, None);
    let provider = MeteredScriptedProvider {
        steps: vec![
            (
                StreamStep {
                    thinking_chunks: vec!["Inspect metrics.txt first."],
                    text_chunks: vec!["Reading `metrics.txt` (`x^2 + y^2`)."],
                    calls: vec![ToolCall {
                        id: "call-telemetry-read".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": "metrics.txt"}).to_string(),
                    }],
                },
                json!({
                    "input_tokens": 1_200,
                    "output_tokens": 350,
                    "cache_read_input_tokens": 8_000,
                    "cache_creation_input_tokens": 500,
                    "reasoning_tokens": 180,
                    "stream_elapsed_ms": 1400,
                    "_dispatch": {
                        "model": "claude-opus-4-6",
                        "provider_id": "anthropic-direct",
                        "key": "prod-key",
                        "key_tail": "abcd"
                    }
                }),
                false,
            ),
            (
                StreamStep {
                    thinking_chunks: vec!["Summarize the metric concisely."],
                    text_chunks: vec!["Revenue is 4200."],
                    calls: Vec::new(),
                },
                json!({
                    "input_tokens": 400,
                    "output_tokens": 220,
                    "cache_read_input_tokens": 9_700,
                    "reasoning_tokens": 110,
                    "stream_elapsed_ms": 900,
                    "_dispatch": {
                        "model": "claude-opus-4-6",
                        "provider_id": "anthropic-direct",
                        "key": "prod-key",
                        "key_tail": "abcd"
                    }
                }),
                false,
            ),
        ],
        cursor: AtomicUsize::new(0),
    };

    let sink = RecordingSink::new();
    let redactor = ExactValueRedactor::new([]);
    let pause = |_: f64| {};
    let cfg = SessionConfig {
        task_id: attempt.task_id.clone(),
        attempt_id: attempt.attempt_id.clone(),
        turn_id: attempt.turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "claude-opus-4-6".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let outcome = run_with_runtime(
        &cfg,
        vec![Message::text(
            Role::User,
            "Check metrics.txt and summarize.",
        )],
        String::new(),
        &Ports {
            provider: &provider,
            tools: &tools,
            store: &attempt.store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions {
            emit_round_usage: true,
            ..RuntimeOptions::default()
        },
        &CancelToken::new(),
    );
    assert!(outcome.terminal_committed, "telemetry scenario must settle");

    let mut norm = GoldenNormalizer::new("telemetry-usage", &attempt, &ws, None);
    let cap = capture_scenario_artifacts(&bridge, &attempt, initial_snapshot, &mut norm);
    let turn = find_assistant_turn(&cap.settled_snapshot, "turn-telemetry-usage-assistant");
    assert_eq!(turn["status"], "completed");
    let proj = &turn["projection"];
    assert_eq!(proj["model"], "claude-opus-4-6");
    assert_eq!(proj["providerId"], "anthropic-direct");
    assert_eq!(proj["thinkingDepth"], "high");
    assert_eq!(proj["usage"]["rounds"], 2);
    assert_eq!(proj["usage"]["prompt_tokens"], 19_800);
    assert_eq!(proj["usage"]["inputTokens"], 19_800);
    assert_eq!(proj["usage"]["completion_tokens"], 570);
    assert_eq!(proj["usage"]["outputTokens"], 570);
    assert_eq!(proj["usage"]["cache_read_tokens"], 17_700);
    assert_eq!(proj["usage"]["cacheReadTokens"], 17_700);
    assert_eq!(proj["usage"]["cache_write_tokens"], 500);
    assert_eq!(proj["usage"]["reasoning_tokens"], 290);
    assert_eq!(proj["usage"]["thinkingTokens"], 290);
    assert!(
        proj["cost"]["costCny"].as_f64().unwrap_or(0.0) > 0.0,
        "missing costCny: {proj}"
    );
    assert!(
        proj["cost"]["costUsd"].as_f64().unwrap_or(0.0) > 0.0,
        "missing costUsd: {proj}"
    );
    assert!(
        proj["cost"]["cacheSavingsCny"].as_f64().unwrap_or(0.0) > 0.0,
        "missing cacheSavingsCny: {proj}"
    );
    assert_eq!(proj["apiRounds"].as_array().map(Vec::len), Some(2));
    assert_eq!(proj["lastRoundUsage"]["round"], 2);
    assert_eq!(proj["lastRoundUsage"]["tokensIn"], 10_100);
    assert_eq!(proj["lastRoundUsage"]["model"], "claude-opus-4-6");
    assert_eq!(proj["timingTrace"]["running"], false);
    assert_eq!(proj["timingTrace"]["clockSource"], "server-monotonic");
    assert_eq!(proj["timingTrace"]["coverage"], "full");

    // 7b: Mid-stream user-interrupted thinking stream (reproducing mxmguofz97n7r4)
    // retains honest estimated usage, cost, apiRounds, lastRoundUsage, timingTrace,
    // and marks `usageComplete: false` + `usage.estimated: true`.
    let abort_conv_id = "conv-golden-interrupted-usage";
    let abort_attempt =
        bootstrap_attempt(&client, abort_conv_id, json!({"content": "你好"}), false);
    let abort_tools = ProductionToolPort::new(
        ws.clone(),
        OWNER_ID,
        abort_attempt.task_id.clone(),
        None,
        None,
    );
    let abort_provider = MeteredScriptedProvider {
        steps: vec![(
            StreamStep {
                thinking_chunks: vec![
                    "Long reasoning chain that gets interrupted before provider usage arrives. ",
                    "Second reasoning chunk before user clicks Stop.",
                ],
                text_chunks: vec!["Partial answer start"],
                calls: Vec::new(),
            },
            json!({}),
            true,
        )],
        cursor: AtomicUsize::new(0),
    };
    let abort_sink = RecordingSink::new();
    let abort_cancel = CancelToken::new();
    let abort_cfg = SessionConfig {
        task_id: abort_attempt.task_id.clone(),
        attempt_id: abort_attempt.attempt_id.clone(),
        turn_id: abort_attempt.turn_id.clone(),
        owner_user_id: OWNER_ID,
        primary_model: "claude-opus-4-6".into(),
        fallback_model: None,
        resumed_accepted_model: None,
        auto_turn_retry_max: 1,
    };
    let abort_outcome = run_with_runtime(
        &abort_cfg,
        vec![Message::text(Role::User, "你好")],
        String::new(),
        &Ports {
            provider: &abort_provider,
            tools: &abort_tools,
            store: &abort_attempt.store,
            sink: &abort_sink,
            redactor: &redactor,
            pause: &pause,
        },
        &RuntimeOptions {
            emit_round_usage: true,
            ..RuntimeOptions::default()
        },
        &abort_cancel,
    );
    assert!(abort_outcome.terminal_committed);
    // ATIF consumers need the same distinction as the live Turn. A stopped
    // stream can mix confirmed usage with an estimate from the final round.
    let trajectory = |run| {
        tofu_core_rs::engine::jsonl_session::export_atif_trajectory(
            "usage",
            "claude-opus-4-6",
            "test",
            None,
            run,
        )
    };
    let measured = trajectory(&outcome);
    assert!(measured["final_metrics"]["extra"]
        .get("estimated")
        .is_none());
    let partial = trajectory(&abort_outcome);
    assert_eq!(partial["final_metrics"]["extra"]["estimated"], true);
    assert_eq!(
        partial["final_metrics"]["total_prompt_tokens"],
        abort_outcome.usage_totals.input_tokens
    );
    let abort_snapshot = bridge.get_sync_snapshot(abort_conv_id);
    let abort_turn = find_assistant_turn(&abort_snapshot, &abort_attempt.turn_id);
    assert_eq!(abort_turn["status"], "interrupted");
    assert_eq!(abort_turn["projection"]["usageComplete"], false);
    assert_eq!(abort_turn["projection"]["usage"]["estimated"], true);
    assert!(
        abort_turn["projection"]["usage"]["inputTokens"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "interrupted turn must retain non-zero input tokens: {abort_turn}"
    );
    assert!(
        abort_turn["projection"]["usage"]["thinkingTokens"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "interrupted turn must retain non-zero thinking tokens: {abort_turn}"
    );
    assert!(
        abort_turn["projection"]["cost"]["costCny"]
            .as_f64()
            .unwrap_or(0.0)
            > 0.0,
        "interrupted turn must retain estimated cost: {abort_turn}"
    );
    assert_eq!(
        abort_turn["projection"]["apiRounds"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let mut abort_norm = GoldenNormalizer::new("interrupted-usage", &abort_attempt, &ws, None);
    let normalized_abort_snapshot = abort_norm.normalize_value(None, &abort_snapshot);

    json!({
        "conversationId": conv_id,
        "turnId": "turn-telemetry-usage-assistant",
        "attemptId": "att-telemetry-usage-1",
        "initialSnapshot": cap.initial_snapshot,
        "liveEvents": cap.live_events,
        "settledSnapshot": cap.settled_snapshot,
        "settledTurnRead": cap.settled_turn_read,
        "lazyToolResults": cap.lazy_tool_results,
        "interruptedSnapshot": normalized_abort_snapshot,
    })
}

// ── Master Golden E2E Test + Fixture Writer / Drift Gate ─────────────────────

#[test]
fn golden_streaming_e2e_all_scenarios_and_fixture_parity() {
    let (s1, s2, s3, s4, s5, s6, s7) = thread::scope(|scope| {
        let h1 = scope.spawn(run_scenario_1_execute_json_batch);
        let h2 = scope.spawn(run_scenario_2_execute_js_ptc_program);
        let h3 = scope.spawn(run_scenario_3_direct_readonly_and_search_tools);
        let h4 = scope.spawn(run_scenario_4_direct_mutating_command_and_edit);
        let h5 = scope.spawn(run_scenario_5_multi_round_narration_and_storage_parity);
        let h6 = scope.spawn(run_scenario_6_schema_rejection_and_legacy_initiator);
        let h7 = scope.spawn(run_scenario_7_telemetry_usage_cost_and_interrupted_accounting);
        (
            h1.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h2.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h3.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h4.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h5.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h6.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            h7.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
        )
    });
    let mut scenarios = Map::new();
    scenarios.insert("execute_json_batch".to_owned(), s1);
    scenarios.insert("execute_js_ptc_program".to_owned(), s2);
    scenarios.insert("direct_readonly_and_search_tools".to_owned(), s3);
    scenarios.insert("direct_mutating_command_and_edit".to_owned(), s4);
    scenarios.insert("multi_round_narration_and_storage_parity".to_owned(), s5);
    scenarios.insert("schema_rejection_and_legacy_initiator".to_owned(), s6);
    scenarios.insert(
        "telemetry_usage_cost_and_interrupted_accounting".to_owned(),
        s7,
    );

    let fixture = json!({
        "format": "tofu.golden-streaming-e2e/v1",
        "scenarios": Value::Object(scenarios),
    });

    let golden_path = repo_root().join(GOLDEN_REL_PATH);
    let update_mode = std::env::var("TOFU_UPDATE_STREAMING_GOLDEN")
        .ok()
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));

    if update_mode {
        if let Some(parent) = golden_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut pretty = serde_json::to_string_pretty(&fixture).unwrap();
        pretty.push('\n');
        fs::write(&golden_path, pretty).unwrap();
        eprintln!(
            "Updated Rust-to-Frontend streaming golden fixture at {}",
            golden_path.display()
        );
        return;
    }

    assert!(
        golden_path.exists(),
        "Missing committed golden fixture at {}. Run:\n  TOFU_UPDATE_STREAMING_GOLDEN=1 cargo test --locked --offline -p tofu-server --test golden_streaming_e2e",
        golden_path.display()
    );
    let committed_raw = fs::read_to_string(&golden_path).unwrap();
    let committed: Value = serde_json::from_str(&committed_raw)
        .unwrap_or_else(|e| panic!("invalid JSON in {}: {e}", golden_path.display()));
    assert_eq!(committed["format"], fixture["format"]);

    let actual_scenarios = fixture["scenarios"].as_object().unwrap();
    let expected_scenarios = committed["scenarios"].as_object().unwrap();
    let actual_keys: BTreeSet<&String> = actual_scenarios.keys().collect();
    let expected_keys: BTreeSet<&String> = expected_scenarios.keys().collect();
    assert_eq!(actual_keys, expected_keys, "golden scenario list drifted");

    for (name, actual_val) in actual_scenarios {
        let expected_val = &expected_scenarios[name];
        let canon_actual = canonicalize_for_drift_check(name, actual_val);
        let canon_expected = canonicalize_for_drift_check(name, expected_val);
        assert_eq!(
            canon_actual,
            canon_expected,
            "Golden fixture drift detected in scenario `{name}`!\n\
             If this wire-format change is intentional, regenerate with:\n\
               TOFU_UPDATE_STREAMING_GOLDEN=1 cargo test --locked --offline -p tofu-server --test golden_streaming_e2e"
        );
    }
}
