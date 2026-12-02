//! Pure-Rust HTTP/1.1 + JSON + Server-Sent Events (SSE) server for `tofu-harness-db`.
//!
//! ## Responsibility
//! Exposes the full [`HarnessDb`] API over HTTP/1.1 + JSON plus real-time
//! multi-tenant SSE commit streaming (`/v1/events/stream`) using `tokio`,
//! `hyper`, and `hyper-util` with zero external framework overhead.
//!
//! ## Security & Multi-Tenant Invariants
//! - Every API endpoint extracts `X-Tofu-Tenant-Id` and `X-Tofu-Owner-Id` into
//!   an explicit [`Scope`].
//! - When `bearer_token` is configured (or `require_explicit_scope` is set),
//!   every non-`/health` request MUST authenticate with `Authorization: Bearer <token>`
//!   (checked in constant time via `constant_time_eq`) AND supply explicit tenant
//!   and owner headers.
//! - Local single-user development mode (`bearer_token == None && !require_explicit_scope`)
//!   defaults omitted scope headers cleanly to `("default", "local")`.
//! - SSE streams filter committed events strictly by the caller's [`Scope`],
//!   preventing cross-tenant event leakage.
//! - Blocking storage I/O runs inside `tokio::task::spawn_blocking` so disk
//!   syncs never stall the async runtime.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body::{Body, Frame};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tofu_engine::{ConflictPolicy, Scope};
use tofu_harness_index::HybridQuery;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::db::{open_object_store_from_spec, CloudStoreTargetSpec, HarnessDb};
use crate::error::{HarnessError, Result};
use crate::model::{
    CheckpointInput, ContextCursor, CreateSessionRequest, ExecutionFrame, MemoryUpsert,
};

const HEADER_TENANT_ID: &str = "x-tofu-tenant-id";
const HEADER_OWNER_ID: &str = "x-tofu-owner-id";
const DEFAULT_LOCAL_TENANT: &str = "default";
const DEFAULT_LOCAL_OWNER: &str = "local";
const MAX_REQUEST_BODY_BYTES: usize = 64 * 1024 * 1024;

/// Configuration for the HTTP/JSON + SSE server.
#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Socket address to bind (e.g. `127.0.0.1:7432` or `127.0.0.1:0` for ephemeral test ports).
    pub bind_addr: SocketAddr,
    /// Optional bearer token verified in constant time on all non-`/health` routes.
    pub bearer_token: Option<String>,
    /// When `true`, requests omitting `X-Tofu-Tenant-Id` or `X-Tofu-Owner-Id` fail closed (`400`).
    /// Automatically enforced whenever `bearer_token` is `Some(_)`.
    pub require_explicit_scope: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], 7432)),
            bearer_token: None,
            require_explicit_scope: false,
        }
    }
}

/// Handle to a running background HTTP server, providing its bound `local_addr` and shutdown trigger.
pub struct RunningServer {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl RunningServer {
    /// Returns the actual bound socket address (useful when binding port `0`).
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Signals the accept loop and active SSE streams to stop and awaits clean termination.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Unified HTTP response body supporting both buffered JSON/binary payloads and streaming SSE.
pub enum ServerBody {
    Full(Full<Bytes>),
    Stream(mpsc::Receiver<Bytes>),
}

impl Body for ServerBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            ServerBody::Full(full) => Pin::new(full).poll_frame(cx),
            ServerBody::Stream(rx) => match rx.poll_recv(cx) {
                Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
                Poll::Ready(None) => Poll::Ready(None),
                Poll::Pending => Poll::Pending,
            },
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            ServerBody::Full(full) => full.is_end_stream(),
            ServerBody::Stream(_) => false,
        }
    }
}

struct ServerState {
    db: Arc<HarnessDb>,
    bearer_token: Option<String>,
    require_explicit_scope: bool,
    shutdown_rx: watch::Receiver<bool>,
}

/// Binds a TCP listener and starts serving the HTTP/JSON + SSE API in the background.
pub async fn start_server(db: Arc<HarnessDb>, config: ServerConfig) -> Result<RunningServer> {
    let listener = TcpListener::bind(config.bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let (shutdown_tx, mut shutdown_rx_once) = oneshot::channel::<()>();
    let (sse_stop_tx, sse_stop_rx) = watch::channel(false);

    let state = Arc::new(ServerState {
        db,
        bearer_token: config.bearer_token,
        require_explicit_scope: config.require_explicit_scope,
        shutdown_rx: sse_stop_rx,
    });

    let join_handle = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx_once => {
                    let _ = sse_stop_tx.send(true);
                    break;
                }
                accept_res = listener.accept() => {
                    match accept_res {
                        Ok((stream, _peer)) => {
                            let state_clone = Arc::clone(&state);
                            tokio::spawn(async move {
                                let io = TokioIo::new(stream);
                                let service = service_fn(move |req| {
                                    let st = Arc::clone(&state_clone);
                                    async move { Ok::<_, Infallible>(handle_request(st, req).await) }
                                });
                                let _ = hyper::server::conn::http1::Builder::new()
                                    .keep_alive(true)
                                    .serve_connection(io, service)
                                    .await;
                            });
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    }
                }
            }
        }
    });

    Ok(RunningServer {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
        join_handle: Some(join_handle),
    })
}

/// Runs the server in the foreground until Ctrl-C / SIGINT is received.
pub async fn serve_until_ctrl_c(db: Arc<HarnessDb>, config: ServerConfig) -> Result<()> {
    let running = start_server(db, config).await?;
    eprintln!(
        "tofu-harness-db listening on http://{}",
        running.local_addr()
    );
    let _ = tokio::signal::ctrl_c().await;
    running.shutdown().await;
    Ok(())
}

// ============================================================================
// HTTP Request Router & Handlers
// ============================================================================

async fn handle_request(state: Arc<ServerState>, req: Request<Incoming>) -> Response<ServerBody> {
    match dispatch_request(state, req).await {
        Ok(resp) => resp,
        Err(err) => error_response(&err),
    }
}

async fn dispatch_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Result<Response<ServerBody>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query_map = parse_query(req.uri().query());

    // Public health endpoint (always accessible without bearer token).
    if method == Method::GET && path == "/health" {
        return json_response(
            StatusCode::OK,
            &json!({
                "status": "ok",
                "store_uuid": state.db.store_uuid(),
                "current_sequence": state.db.current_sequence(),
            }),
        );
    }

    // Constant-time bearer authentication check when configured.
    verify_auth(&state, req.headers())?;

    // Extract & validate explicit multi-tenant Scope.
    let scope = extract_scope(&state, req.headers())?;

    // SSE stream endpoint (returns streaming response immediately).
    if method == Method::GET && path == "/v1/events/stream" {
        return Ok(start_sse_stream(state, scope, query_map));
    }

    // Parse URL path segments (percent-decoded).
    let segments: Vec<String> = path
        .trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(percent_decode)
        .collect::<Result<Vec<_>>>()?;

    let segs: Vec<&str> = segments.iter().map(String::as_str).collect();
    let content_type_header = req
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    match (method, segs.as_slice()) {
        // ---- Sessions ----
        (Method::POST, ["v1", "sessions"]) => {
            let body = read_body_bytes(req).await?;
            let create_req: CreateSessionRequest = if body.is_empty() {
                CreateSessionRequest::default()
            } else {
                serde_json::from_slice(&body)?
            };
            let db = Arc::clone(&state.db);
            let session =
                run_blocking(move || db.create_session(&scope, create_req)).await?;
            json_response(StatusCode::CREATED, &session)
        }
        (Method::GET, ["v1", "sessions"]) => {
            let db = Arc::clone(&state.db);
            let sessions = run_blocking(move || db.list_sessions(&scope)).await?;
            json_response(StatusCode::OK, &json!({ "sessions": sessions }))
        }
        (Method::GET, ["v1", "sessions", sid]) => {
            let sid = (*sid).to_string();
            let db = Arc::clone(&state.db);
            let session = run_blocking(move || db.get_session(&scope, &sid)).await?;
            json_response(StatusCode::OK, &session)
        }
        (Method::DELETE, ["v1", "sessions", sid]) => {
            let sid = (*sid).to_string();
            let db = Arc::clone(&state.db);
            run_blocking(move || db.delete_session(&scope, &sid)).await?;
            json_response(StatusCode::OK, &json!({ "deleted": true }))
        }

        // ---- Branches ----
        (Method::POST, ["v1", "sessions", sid, "branches", "fork"]) => {
            let sid = (*sid).to_string();
            let fork_req: ForkBranchHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let info = run_blocking(move || {
                db.fork_branch(
                    &scope,
                    &sid,
                    &fork_req.from_branch,
                    &fork_req.new_branch,
                    fork_req.metadata,
                )
            })
            .await?;
            json_response(StatusCode::CREATED, &info)
        }
        (Method::GET, ["v1", "sessions", sid, "branches"]) => {
            let sid = (*sid).to_string();
            let db = Arc::clone(&state.db);
            let branches = run_blocking(move || db.list_branches(&scope, &sid)).await?;
            json_response(StatusCode::OK, &json!({ "branches": branches }))
        }
        (Method::POST, ["v1", "sessions", sid, "branches", "diff"]) => {
            let sid = (*sid).to_string();
            let diff_req: DiffBranchHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let report = run_blocking(move || {
                db.diff_branches(&scope, &sid, &diff_req.base_branch, &diff_req.target_branch)
            })
            .await?;
            json_response(StatusCode::OK, &report)
        }
        (Method::POST, ["v1", "sessions", sid, "branches", "merge"]) => {
            let sid = (*sid).to_string();
            let merge_req: MergeBranchHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let report = run_blocking(move || {
                db.merge_branch(
                    &scope,
                    &sid,
                    &merge_req.src_branch,
                    &merge_req.dst_branch,
                    merge_req.policy,
                )
            })
            .await?;
            json_response(StatusCode::OK, &report)
        }
        (Method::GET, ["v1", "sessions", sid, "branches", branch]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let db = Arc::clone(&state.db);
            let info = run_blocking(move || db.get_branch(&scope, &sid, &branch)).await?;
            json_response(StatusCode::OK, &info)
        }
        (Method::DELETE, ["v1", "sessions", sid, "branches", branch]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let expected_gen = if let Some(val) = query_map.get("expected_generation") {
                val.parse::<u64>().map_err(|_| {
                    HarnessError::InvalidArgument("invalid expected_generation query param".into())
                })?
            } else {
                let body = read_body_bytes(req).await?;
                if body.is_empty() {
                    return Err(HarnessError::InvalidArgument(
                        "expected_generation query param or JSON field is required".into(),
                    ));
                }
                let del_req: DeleteBranchHttpReq = serde_json::from_slice(&body)?;
                del_req.expected_generation
            };
            let db = Arc::clone(&state.db);
            run_blocking(move || db.delete_branch(&scope, &sid, &branch, expected_gen)).await?;
            json_response(StatusCode::OK, &json!({ "deleted": true }))
        }

        // ---- Frames, Steps, Context, Recovery & Compaction ----
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "frames"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let frame: ExecutionFrame = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let receipt =
                run_blocking(move || db.commit_frame(&scope, &sid, &branch, frame)).await?;
            json_response(StatusCode::OK, &receipt)
        }
        (Method::GET, ["v1", "sessions", sid, "branches", branch, "steps"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let from_ordinal = query_map
                .get("from_ordinal")
                .map(|s| s.parse::<u64>())
                .transpose()
                .map_err(|_| HarnessError::InvalidArgument("invalid from_ordinal".into()))?
                .unwrap_or(0);
            let limit = query_map
                .get("limit")
                .map(|s| s.parse::<usize>())
                .transpose()
                .map_err(|_| HarnessError::InvalidArgument("invalid limit".into()))?;
            let db = Arc::clone(&state.db);
            let steps =
                run_blocking(move || db.list_steps(&scope, &sid, &branch, from_ordinal, limit))
                    .await?;
            json_response(StatusCode::OK, &json!({ "steps": steps }))
        }
        (Method::GET, ["v1", "sessions", sid, "branches", branch, "steps", step_id]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let step_id = (*step_id).to_string();
            let db = Arc::clone(&state.db);
            let step = run_blocking(move || db.get_step(&scope, &sid, &branch, &step_id)).await?;
            json_response(StatusCode::OK, &step)
        }
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "context"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let body = read_body_bytes(req).await?;
            let ctx_req: ContextHttpReq = if body.is_empty() {
                ContextHttpReq { cursor: None }
            } else {
                serde_json::from_slice(&body)?
            };
            let db = Arc::clone(&state.db);
            let delta =
                run_blocking(move || db.read_context_since(&scope, &sid, &branch, ctx_req.cursor))
                    .await?;
            json_response(StatusCode::OK, &delta)
        }
        (Method::GET, ["v1", "sessions", sid, "branches", branch, "recover"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let db = Arc::clone(&state.db);
            let report = run_blocking(move || db.recover_frontier(&scope, &sid, &branch)).await?;
            json_response(StatusCode::OK, &report)
        }
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "compact"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let comp_req: CompactHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let node = run_blocking(move || {
                db.compact_history(
                    &scope,
                    &sid,
                    &branch,
                    comp_req.up_to_ordinal,
                    comp_req.summary_content,
                )
            })
            .await?;
            json_response(StatusCode::OK, &node)
        }

        // ---- Branch-Isolated Hybrid Memory ----
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "memory", "upsert"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let mem: MemoryUpsert = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let rec = run_blocking(move || db.upsert_memory(&scope, &sid, &branch, mem)).await?;
            json_response(StatusCode::OK, &rec)
        }
        (Method::DELETE, ["v1", "sessions", sid, "branches", branch, "memory", mem_id]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let mem_id = (*mem_id).to_string();
            let db = Arc::clone(&state.db);
            let deleted =
                run_blocking(move || db.delete_memory(&scope, &sid, &branch, &mem_id)).await?;
            json_response(StatusCode::OK, &json!({ "deleted": deleted }))
        }
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "memory", "search"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let query: HybridQuery = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let hits =
                run_blocking(move || db.search_memory(&scope, &sid, &branch, &query)).await?;
            json_response(StatusCode::OK, &json!({ "hits": hits }))
        }

        // ---- Checkpoints & Time-Travel Fork ----
        (Method::POST, ["v1", "sessions", sid, "branches", branch, "checkpoints"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            let body = read_body_bytes(req).await?;
            let cp_in: CheckpointInput = if body.is_empty() {
                CheckpointInput::default()
            } else {
                serde_json::from_slice(&body)?
            };
            let db = Arc::clone(&state.db);
            let rec = run_blocking(move || db.put_checkpoint(&scope, &sid, &branch, cp_in)).await?;
            json_response(StatusCode::CREATED, &rec)
        }
        (Method::GET, ["v1", "sessions", sid, "branches", branch, "checkpoints"]) => {
            let sid = (*sid).to_string();
            let branch = (*branch).to_string();
            if let Some(cp_id) = query_map.get("checkpoint_id").cloned() {
                let db = Arc::clone(&state.db);
                let rec = run_blocking(move || {
                    db.get_checkpoint(&scope, &sid, &branch, Some(cp_id.as_str()))
                })
                .await?;
                json_response(StatusCode::OK, &json!({ "checkpoint": rec }))
            } else {
                let limit = query_map
                    .get("limit")
                    .map(|s| s.parse::<usize>())
                    .transpose()
                    .map_err(|_| HarnessError::InvalidArgument("invalid limit".into()))?;
                let db = Arc::clone(&state.db);
                let cps =
                    run_blocking(move || db.list_checkpoints(&scope, &sid, &branch, limit)).await?;
                json_response(StatusCode::OK, &json!({ "checkpoints": cps }))
            }
        }
        (Method::POST, ["v1", "sessions", sid, "checkpoints", cp_id, "fork"]) => {
            let sid = (*sid).to_string();
            let cp_id = (*cp_id).to_string();
            let fork_req: TimeTravelForkHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let info = run_blocking(move || {
                db.time_travel_fork(&scope, &sid, &cp_id, &fork_req.new_branch)
            })
            .await?;
            json_response(StatusCode::CREATED, &info)
        }

        // ---- Declarative Read-Only Analytical SQL ----
        #[cfg(feature = "sql")]
        (Method::POST, ["v1", "sql"]) => {
            let sql_req: SqlQueryHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let result =
                run_blocking(move || db.query_sql(scope, &sql_req.sql, &sql_req.params)).await?;
            json_response(StatusCode::OK, &result)
        }
        #[cfg(not(feature = "sql"))]
        (Method::POST, ["v1", "sql"]) => Err(HarnessError::InvalidArgument(
            "SQL analytics feature is disabled in this build".into(),
        )),

        // ---- Cloud Object-Storage Sync & Maintenance Telemetry ----
        (Method::POST, ["v1", "cloud", "push"]) => {
            let target: CloudStoreTargetSpec = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let report = run_blocking_isolated(move || {
                let store = open_object_store_from_spec(target)?;
                db.push_cloud(store.as_ref())
            })
            .await?;
            json_response(StatusCode::OK, &report)
        }
        (Method::POST, ["v1", "cloud", "pull-branch"]) => {
            let pull_req: CloudPullBranchHttpReq = read_json_body(req).await?;
            let db = Arc::clone(&state.db);
            let report = run_blocking_isolated(move || {
                let store = open_object_store_from_spec(pull_req.store)?;
                db.pull_branch_from_cloud(
                    store.as_ref(),
                    scope,
                    &pull_req.session_id,
                    &pull_req.remote_branch,
                    &pull_req.local_branch,
                )
            })
            .await?;
            json_response(StatusCode::OK, &report)
        }
        (Method::GET, ["v1", "stats", "maintenance"]) => {
            let stats = state.db.maintenance_stats();
            json_response(StatusCode::OK, &stats)
        }

        // ---- Content-Addressed Artifacts ----
        (Method::POST, ["v1", "artifacts"]) => {
            let body = read_body_bytes(req).await?;
            let is_json = content_type_header
                .as_deref()
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/json"));
            let (raw_bytes, mime_type, metadata) = if is_json {
                let parsed: PutArtifactJsonReq = serde_json::from_slice(&body)?;
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&parsed.data_base64)
                    .map_err(|e| {
                        HarnessError::InvalidArgument(format!("invalid data_base64: {e}"))
                    })?;
                (decoded, parsed.mime_type, parsed.metadata)
            } else {
                let mime = content_type_header
                    .unwrap_or_else(|| "application/octet-stream".to_string());
                (body.to_vec(), mime, Value::Null)
            };
            let db = Arc::clone(&state.db);
            let art =
                run_blocking(move || db.put_artifact(&scope, &raw_bytes, &mime_type, metadata))
                    .await?;
            json_response(StatusCode::CREATED, &art)
        }
        (Method::GET, ["v1", "artifacts", art_id]) => {
            let art_id = (*art_id).to_string();
            let meta_only = query_map.get("meta").is_some_and(|v| v == "true" || v == "1");
            let db = Arc::clone(&state.db);
            if meta_only {
                let art_ref = run_blocking(move || db.get_artifact_ref(&scope, &art_id)).await?;
                json_response(StatusCode::OK, &art_ref)
            } else {
                let (art_ref, bytes) = run_blocking(move || {
                    let art_ref = db.get_artifact_ref(&scope, &art_id)?;
                    let bytes = db.get_artifact(&scope, &art_id)?;
                    Ok((art_ref, bytes))
                })
                .await?;
                let mut builder = Response::builder().status(StatusCode::OK);
                builder = builder.header(CONTENT_TYPE, art_ref.mime_type);
                Ok(builder
                    .body(ServerBody::Full(Full::new(Bytes::from(bytes))))
                    .expect("valid binary response"))
            }
        }

        _ => Ok(Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(CONTENT_TYPE, "application/json")
            .body(ServerBody::Full(Full::new(Bytes::from(
                serde_json::to_vec(&json!({
                    "error": {
                        "code": "not_found",
                        "message": format!("route not found: {path}")
                    }
                }))?,
            ))))
            .expect("valid 404 response")),
    }
}

fn start_sse_stream(
    state: Arc<ServerState>,
    scope: Scope,
    query: HashMap<String, String>,
) -> Response<ServerBody> {
    let filter_session = query.get("session_id").cloned();
    let filter_branch = query.get("branch").cloned();
    let (tx, rx) = mpsc::channel::<Bytes>(256);
    let mut events_rx = state.db.subscribe_commits();
    let mut shutdown_rx = state.shutdown_rx.clone();

    tokio::spawn(async move {
        // Flush an immediate SSE comment so HTTP headers arrive without waiting for a commit.
        if tx.send(Bytes::from_static(b": connected\n\n")).await.is_err() {
            return;
        }
        let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Consume immediate first tick.
        heartbeat.tick().await;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = heartbeat.tick() => {
                    if tx.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        break;
                    }
                }
                recv = events_rx.recv() => {
                    match recv {
                        Ok(evt) => {
                            if evt.scope != scope {
                                continue;
                            }
                            if let Some(ref sid) = filter_session {
                                if &evt.session_id != sid {
                                    continue;
                                }
                            }
                            if let Some(ref br) = filter_branch {
                                if &evt.branch != br {
                                    continue;
                                }
                            }
                            if let Ok(json_str) = serde_json::to_string(&evt) {
                                let frame = format!("event: frame_committed\ndata: {json_str}\n\n");
                                if tx.send(Bytes::from(frame)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let msg = format!("event: lagged\ndata: {{\"skipped\":{skipped}}}\n\n");
                            if tx.send(Bytes::from(msg)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-cache")
        .body(ServerBody::Stream(rx))
        .expect("valid SSE response")
}

// ============================================================================
// HTTP DTOs & Helpers
// ============================================================================

#[derive(Deserialize)]
struct ForkBranchHttpReq {
    from_branch: String,
    new_branch: String,
    #[serde(default)]
    metadata: Value,
}

#[derive(Deserialize)]
struct DiffBranchHttpReq {
    base_branch: String,
    target_branch: String,
}

#[derive(Deserialize)]
struct MergeBranchHttpReq {
    src_branch: String,
    dst_branch: String,
    #[serde(default)]
    policy: ConflictPolicy,
}

#[derive(Deserialize)]
struct DeleteBranchHttpReq {
    expected_generation: u64,
}

#[derive(Deserialize)]
struct ContextHttpReq {
    #[serde(default)]
    cursor: Option<ContextCursor>,
}

#[derive(Deserialize)]
struct CompactHttpReq {
    up_to_ordinal: u64,
    summary_content: String,
}

#[derive(Deserialize)]
struct TimeTravelForkHttpReq {
    new_branch: String,
}

#[derive(Deserialize)]
struct PutArtifactJsonReq {
    data_base64: String,
    #[serde(default = "default_octet_stream")]
    mime_type: String,
    #[serde(default)]
    metadata: Value,
}

#[derive(Deserialize)]
struct CloudPullBranchHttpReq {
    session_id: String,
    remote_branch: String,
    local_branch: String,
    #[serde(flatten)]
    store: CloudStoreTargetSpec,
}

#[cfg(feature = "sql")]
#[derive(Deserialize)]
struct SqlQueryHttpReq {
    sql: String,
    #[serde(default)]
    params: Vec<Value>,
}

fn default_octet_stream() -> String {
    "application/octet-stream".to_string()
}

fn verify_auth(state: &ServerState, headers: &HeaderMap) -> Result<()> {
    let Some(ref expected) = state.bearer_token else {
        return Ok(());
    };
    let Some(raw) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) else {
        return Err(HarnessError::Unauthorized(
            "missing Authorization bearer token".into(),
        ));
    };
    let Some(provided) = raw.strip_prefix("Bearer ") else {
        return Err(HarnessError::Unauthorized(
            "Authorization header must use Bearer scheme".into(),
        ));
    };
    if !constant_time_eq::constant_time_eq(provided.as_bytes(), expected.as_bytes()) {
        return Err(HarnessError::Unauthorized("invalid bearer token".into()));
    }
    Ok(())
}

fn extract_scope(state: &ServerState, headers: &HeaderMap) -> Result<Scope> {
    let tenant_hdr = headers
        .get(HEADER_TENANT_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let owner_hdr = headers
        .get(HEADER_OWNER_ID)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let strict = state.bearer_token.is_some() || state.require_explicit_scope;
    let tenant = match tenant_hdr {
        Some(t) => t,
        None if !strict => DEFAULT_LOCAL_TENANT,
        None => {
            return Err(HarnessError::InvalidArgument(
                "missing required X-Tofu-Tenant-Id header".into(),
            ));
        }
    };
    let owner = match owner_hdr {
        Some(o) => o,
        None if !strict => DEFAULT_LOCAL_OWNER,
        None => {
            return Err(HarnessError::InvalidArgument(
                "missing required X-Tofu-Owner-Id header".into(),
            ));
        }
    };
    Ok(Scope::new(tenant, owner)?)
}

async fn read_body_bytes(req: Request<Incoming>) -> Result<Bytes> {
    let mut body = req.into_body();
    let mut buf = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res.map_err(|e| {
            HarnessError::InvalidArgument(format!("failed reading HTTP request body: {e}"))
        })?;
        if let Some(data) = frame.data_ref() {
            if buf.len().saturating_add(data.len()) > MAX_REQUEST_BODY_BYTES {
                return Err(HarnessError::InvalidArgument(format!(
                    "request body exceeds maximum size of {MAX_REQUEST_BODY_BYTES} bytes"
                )));
            }
            buf.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(buf))
}

async fn read_json_body<T: for<'de> Deserialize<'de>>(req: Request<Incoming>) -> Result<T> {
    let bytes = read_body_bytes(req).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

async fn run_blocking<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| HarnessError::Io(std::io::Error::other(format!("blocking task join: {e}"))))?
}

/// Runs a blocking closure on a dedicated OS thread outside the Tokio runtime context
/// so nested runtimes (such as `S3ObjectStore`'s internal HTTP/TLS I/O runtime) can
/// construct, execute, and drop cleanly without triggering Tokio's nested-drop guard.
async fn run_blocking_isolated<F, T>(f: F) -> Result<T>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("tofu-cloud-sync".to_string())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(HarnessError::Io)?;
    rx.await
        .map_err(|e| HarnessError::Io(std::io::Error::other(format!("cloud sync thread: {e}"))))?
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Result<Response<ServerBody>> {
    let bytes = serde_json::to_vec(payload)?;
    Ok(Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(ServerBody::Full(Full::new(Bytes::from(bytes))))
        .expect("valid json response"))
}

fn error_response(err: &HarnessError) -> Response<ServerBody> {
    let status = StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&json!({
        "error": {
            "code": err.error_code(),
            "message": err.to_string(),
        }
    }))
    .unwrap_or_else(|_| b"{\"error\":{\"code\":\"internal\",\"message\":\"serialization error\"}}".to_vec());

    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json")
        .body(ServerBody::Full(Full::new(Bytes::from(body))))
        .expect("valid error response")
}

fn parse_query(query: Option<&str>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(q) = query else {
        return map;
    };
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        if let (Ok(dk), Ok(dv)) = (percent_decode(k), percent_decode(v)) {
            map.insert(dk, dv);
        }
    }
    map
}

fn percent_decode(input: &str) -> Result<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(HarnessError::InvalidArgument(format!(
                    "truncated percent-encoding in '{input}'"
                )));
            }
            let hi = hex_val(bytes[i + 1])?;
            let lo = hex_val(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|e| HarnessError::InvalidArgument(format!("invalid UTF-8 in URL: {e}")))
}

fn hex_val(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(HarnessError::InvalidArgument(
            "invalid hex digit in URL percent-encoding".into(),
        )),
    }
}
