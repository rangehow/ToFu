//! Authenticated loopback RPC server for `storage.v1`
//! (`packages/tofu-sql-authority/src`, `packages/tofu-storage-client/src`).
//!
//! Framing: a 4-byte big-endian length, then one JSON object of at most
//! 64 MiB. Authentication, protocol version and deadline are inside every
//! frame. One thread serves each accepted connection (no admission cap:
//! "Hardware never limits work"); `keep_alive: true` keeps an authenticated
//! socket for the next frame, otherwise the server half-closes and waits for
//! the client's EOF before closing (response delivery before close).

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::backend::Backend;
use crate::control::{WorkerControl, CONVERSATION_WATCH_OPERATION, WORKER_WATCH_OPERATION};
use crate::error::{OpResult, StorageError};
use crate::json;
use crate::logical_outbox::LogicalOutboxPipeline;
use crate::native_checkpoint::NativeCheckpointService;
use crate::ops::{self, Kind};
use crate::pg_backend::PgBackend;
use crate::session::Session;

pub const PROTOCOL_VERSION: &str = "storage.v1";
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
pub const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_LIFETIME: Duration = Duration::from_secs(3600);

pub enum AuthorityBackend {
    Sqlite(Arc<Backend>),
    Postgres(Arc<PgBackend>),
}

impl AuthorityBackend {
    pub fn backend_name(&self) -> &'static str {
        match self {
            AuthorityBackend::Sqlite(_) => "sqlite",
            AuthorityBackend::Postgres(_) => "postgres",
        }
    }

    pub fn rpc_capacity(&self) -> i64 {
        match self {
            AuthorityBackend::Sqlite(b) => b.config.rpc_capacity,
            AuthorityBackend::Postgres(b) => b.config.rpc_capacity,
        }
    }

    pub fn worker_control(&self) -> &WorkerControl {
        match self {
            AuthorityBackend::Sqlite(b) => &b.worker_control,
            AuthorityBackend::Postgres(b) => &b.worker_control,
        }
    }

    pub fn logical_outbox(&self) -> Option<&Arc<LogicalOutboxPipeline>> {
        match self {
            AuthorityBackend::Sqlite(b) => b.logical_outbox.get(),
            AuthorityBackend::Postgres(_) => None,
        }
    }

    pub fn health(&self, deadline: Instant) -> Value {
        match self {
            AuthorityBackend::Sqlite(b) => b.health(),
            AuthorityBackend::Postgres(b) => b.health(deadline),
        }
    }

    pub fn metrics(&self) -> Value {
        match self {
            AuthorityBackend::Sqlite(b) => b.metrics(),
            AuthorityBackend::Postgres(b) => b.metrics(),
        }
    }

    pub fn integrity_check(&self, deadline: Instant) -> Result<Value, StorageError> {
        match self {
            AuthorityBackend::Sqlite(b) => b.integrity_check(deadline),
            AuthorityBackend::Postgres(b) => b.integrity_check(deadline),
        }
    }

    pub fn backup(&self, deadline: Instant) -> Result<Value, StorageError> {
        match self {
            AuthorityBackend::Sqlite(b) => b.backup(deadline),
            AuthorityBackend::Postgres(b) => b.backup(deadline),
        }
    }

    pub fn baseline(&self, deadline: Instant) -> Result<Value, StorageError> {
        match self {
            AuthorityBackend::Sqlite(b) => b.baseline(deadline),
            AuthorityBackend::Postgres(b) => b.baseline(deadline),
        }
    }

    pub fn query(
        &self,
        operation_name: &str,
        operation: impl Fn(&Session<'_>) -> OpResult<Value>,
        deadline: Instant,
    ) -> Result<Value, StorageError> {
        match self {
            AuthorityBackend::Sqlite(b) => b.query(operation, deadline),
            AuthorityBackend::Postgres(b) => b.query(operation_name, operation, deadline),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn command(
        &self,
        operation_name: &str,
        payload_digest: &str,
        command_id: Option<&str>,
        operation: &dyn Fn(&Session<'_>) -> OpResult<Value>,
        deadline: Instant,
        receipt_required: bool,
        transaction_timeout_s: Option<f64>,
    ) -> Result<Value, StorageError> {
        match self {
            AuthorityBackend::Sqlite(b) => b.command(
                operation_name,
                payload_digest,
                command_id,
                operation,
                deadline,
                receipt_required,
                transaction_timeout_s,
            ),
            AuthorityBackend::Postgres(b) => b.command(
                operation_name,
                payload_digest,
                command_id,
                operation,
                deadline,
                receipt_required,
                transaction_timeout_s,
            ),
        }
    }
}

pub struct Server {
    pub backend: AuthorityBackend,
    token: String,
    read_only_preview: bool,
    pub native_checkpoint: Option<NativeCheckpointService>,
    active: AtomicU64,
    peak_active: AtomicU64,
    rejected: AtomicU64,
    stopping: AtomicBool,
    listen_addr: Mutex<Option<SocketAddr>>,
}

struct ActiveRpcGuard<'a>(&'a AtomicU64);

impl<'a> ActiveRpcGuard<'a> {
    fn enter(active: &'a AtomicU64, peak: &AtomicU64) -> Self {
        let count = active.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(count, Ordering::SeqCst);
        Self(active)
    }
}

impl Drop for ActiveRpcGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct ListenAddrGuard<'a>(&'a Mutex<Option<SocketAddr>>);

impl Drop for ListenAddrGuard<'_> {
    fn drop(&mut self) {
        *crate::sync_util::lock_unpoisoned(self.0) = None;
    }
}

fn closed_mid_frame() -> StorageError {
    StorageError::retryable("database_unavailable", "Storage connection closed mid-frame", 100)
}

/// Read one frame from a buffered reader; `Ok(None)` is a clean EOF before any byte.
fn recv_frame<R: Read>(reader: &mut R) -> Result<Option<Value>, (StorageError, bool)> {
    let mut header = [0u8; 4];
    let mut read = 0;
    while read < 4 {
        match reader.read(&mut header[read..]) {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err((closed_mid_frame(), false)),
            Ok(count) => read += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err((StorageError::retryable("database_timeout", "Storage frame timed out", 25), true));
            }
            Err(_) => return Err((closed_mid_frame(), false)),
        }
    }
    let size = u32::from_be_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME_BYTES {
        return Err((StorageError::protocol("Invalid storage frame length"), true));
    }
    let mut body = vec![0u8; size];
    let mut offset = 0;
    while offset < size {
        match reader.read(&mut body[offset..]) {
            Ok(0) => return Err((closed_mid_frame(), false)),
            Ok(count) => offset += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                return Err((StorageError::retryable("database_timeout", "Storage frame timed out", 25), true));
            }
            Err(_) => return Err((closed_mid_frame(), false)),
        }
    }
    match json::loads(&body) {
        Ok(value @ Value::Object(_)) => Ok(Some(value)),
        Ok(_) => Err((StorageError::protocol("Storage frame must be an object"), true)),
        Err(_) => Err((StorageError::protocol("Invalid storage frame JSON"), true)),
    }
}

fn encode_frame(message: &Value) -> Result<Vec<u8>, StorageError> {
    let body = json::dumps(message);
    if body.is_empty() || body.len() > MAX_FRAME_BYTES {
        return Err(StorageError::protocol("Storage frame exceeds the size limit"));
    }
    let mut frame = Vec::with_capacity(body.len() + 4);
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

/// `validate_operation`.
fn valid_operation_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 192
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_.:-".contains(b))
}

fn unix_now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

/// `_StorageTCPServer.process_metrics` from procfs (Unix) or Win32 process counters.
fn process_metrics() -> Value {
    crate::platform::process_metrics()
}

use tofu_bytes_util::constant_time_eq as constant_time_equal;

fn failure_response(request_id: &str, mut error: StorageError) -> Value {
    if error.operation_id.is_empty() {
        error.operation_id = request_id.to_owned();
    }
    json!({"protocol": PROTOCOL_VERSION, "request_id": request_id, "ok": false, "error": error.to_payload()})
}

impl Server {
    pub fn new(backend: Arc<Backend>, token: String, read_only_preview: bool) -> Arc<Self> {
        let native_config = backend.config.native_checkpoint.clone();
        let native_checkpoint = NativeCheckpointService::new(Arc::clone(&backend), native_config, read_only_preview);
        Arc::new(Self {
            backend: AuthorityBackend::Sqlite(backend),
            token,
            read_only_preview,
            native_checkpoint: Some(native_checkpoint),
            active: AtomicU64::new(0),
            peak_active: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            listen_addr: Mutex::new(None),
        })
    }

    pub fn new_postgres(backend: Arc<PgBackend>, token: String, read_only_preview: bool) -> Arc<Self> {
        Arc::new(Self {
            backend: AuthorityBackend::Postgres(backend),
            token,
            read_only_preview,
            native_checkpoint: None,
            active: AtomicU64::new(0),
            peak_active: AtomicU64::new(0),
            rejected: AtomicU64::new(0),
            stopping: AtomicBool::new(false),
            listen_addr: Mutex::new(None),
        })
    }

    pub fn bind() -> io::Result<TcpListener> {
        TcpListener::bind(("127.0.0.1", 0))
    }

    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        *crate::sync_util::lock_unpoisoned(&self.listen_addr) = listener.local_addr().ok();
        let _addr_guard = ListenAddrGuard(&self.listen_addr);
        loop {
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    if self.stopping.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }
            };
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let server = Arc::clone(self);
            let spawned = std::thread::Builder::new().name("tofu-storage-rpc".into()).spawn(move || {
                server.handle(stream);
            });
            if spawned.is_err() {
                self.rejected.fetch_add(1, Ordering::SeqCst);
                eprintln!("storage worker could not start");
            }
        }
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(addr) = *crate::sync_util::lock_unpoisoned(&self.listen_addr) {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        }
        if let Some(nc) = &self.native_checkpoint {
            nc.close();
        }
    }

    fn handle(&self, stream: TcpStream) {
        use std::io::BufRead;
        let _active_guard = ActiveRpcGuard::enter(&self.active, &self.peak_active);
        let _ = stream.set_read_timeout(Some(FRAME_TIMEOUT));
        let _ = stream.set_nodelay(true);
        let mut reader = io::BufReader::new(&stream);
        let mut writer = &stream;
        while let Some(true) = self.handle_one(&mut reader, &mut writer) {
            let has_more = loop {
                match reader.fill_buf() {
                    Ok(buf) => break !buf.is_empty(),
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break false,
                }
            };
            if !has_more {
                break;
            }
        }
    }

    /// Serve one frame; `Some(true)` keeps the socket for another.
    fn handle_one<R: Read>(&self, reader: &mut R, stream: &mut &TcpStream) -> Option<bool> {
        let mut request_id = String::new();
        let mut keep_alive_requested = false;
        let mut authenticated = false;
        let response = match recv_frame(reader) {
            Ok(None) => return None,
            Err((error, _)) => failure_response("", error),
            Ok(Some(request)) => {
                request_id = match request.get("request_id") {
                    Some(value) if json::truthy(value) => json::python_str(value),
                    _ => String::new(),
                };
                keep_alive_requested = request.get("keep_alive") == Some(&Value::Bool(true));
                match self.dispatch(&request, &request_id, &mut authenticated) {
                    Ok(result) => {
                        json!({"protocol": PROTOCOL_VERSION, "request_id": request_id, "ok": true, "result": result})
                    }
                    Err(error) => failure_response(&request_id, error),
                }
            }
        };
        let keep_alive = keep_alive_requested && authenticated;
        let response = if keep_alive {
            let mut response = response;
            response["keep_alive"] = json!({
                "idle_timeout_ms": FRAME_TIMEOUT.as_millis() as i64,
                "idle_reuse_connections": self.backend.rpc_capacity(),
            });
            response
        } else {
            response
        };
        let frame = match encode_frame(&response) {
            Ok(frame) => frame,
            Err(error) => match encode_frame(&failure_response(&request_id, error)) {
                Ok(frame) => frame,
                Err(_) => return None,
            },
        };
        if stream.write_all(&frame).is_err() {
            return None;
        }
        if keep_alive {
            return Some(true);
        }
        // Half-close and wait (bounded by the frame timeout) for the reader's EOF.
        let _ = stream.shutdown(Shutdown::Write);
        let mut byte = [0u8; 1];
        let _ = stream.read(&mut byte);
        Some(false)
    }

    fn dispatch(&self, request: &Value, request_id: &str, authenticated: &mut bool) -> Result<Value, StorageError> {
        if request.get("protocol").and_then(Value::as_str) != Some(PROTOCOL_VERSION) {
            return Err(StorageError::protocol("Storage protocol version mismatch"));
        }
        if request_id.is_empty() || request_id.chars().count() > 64 {
            return Err(StorageError::protocol("Invalid storage request id"));
        }
        match request.get("auth") {
            Some(Value::String(supplied)) if constant_time_equal(supplied.as_bytes(), self.token.as_bytes()) => {}
            _ => return Err(StorageError::protocol("Storage authentication failed")),
        }
        *authenticated = true;
        let deadline_ms = match request.get("deadline_unix_ms") {
            Some(Value::Number(number)) if number.is_i64() || number.is_u64() => number.as_f64().unwrap_or(0.0),
            _ => return Err(StorageError::protocol("Storage deadline is required")),
        };
        let remaining_ms = deadline_ms - unix_now_ms();
        if remaining_ms <= 0.0 {
            return Err(StorageError::retryable("database_timeout", "Storage request deadline expired", 25));
        }
        let deadline = Instant::now() + Duration::from_secs_f64(remaining_ms / 1000.0).min(MAX_REQUEST_LIFETIME);
        let kind = match request.get("kind") {
            Some(value) if json::truthy(value) => json::python_str(value),
            _ => String::new(),
        };
        let operation = match request.get("operation") {
            Some(value) if json::truthy(value) => json::python_str(value),
            _ => String::new(),
        };
        if !valid_operation_name(&operation) {
            return Err(StorageError::protocol("Invalid storage operation name"));
        }
        let read_only =
            || StorageError::retryable("database_unavailable", "Distributed preview storage is read-only", 1000);
        if self.read_only_preview && kind == "command" {
            return Err(read_only());
        }
        let payload_value = request.get("payload").cloned().unwrap_or(Value::Null);
        if operation == tofu_contracts::swarm_result_watch::OPERATION {
            if kind != "query" || request.get("command_id").is_some_and(|value| !value.is_null()) {
                return Err(StorageError::protocol("Swarm watch requires a query without a receipt"));
            }
            let watch: tofu_contracts::swarm_result_watch::Request = serde_json::from_value(payload_value)
                .map_err(|_| StorageError::protocol("Invalid Swarm watch request"))?;
            if !watch.scope.validated() || i64::try_from(watch.scope.user_id).is_err() {
                return Err(StorageError::protocol("Invalid Swarm watch scope"));
            }
            return self.backend.worker_control().swarms.watch_filtered(
                &json!({"cursor":watch.cursor}),
                deadline,
                Some(crate::control::Hint::Swarm(watch.scope)),
                None,
            );
        }
        if operation == WORKER_WATCH_OPERATION || operation == CONVERSATION_WATCH_OPERATION {
            if kind != "query" || request.get("command_id").is_some_and(|value| !value.is_null()) {
                return Err(StorageError::protocol("Worker watch requires a query without a receipt"));
            }
            let control = self.backend.worker_control();
            let channel =
                if operation == CONVERSATION_WATCH_OPERATION { &control.conversations } else { &control.workers };
            if operation == WORKER_WATCH_OPERATION && payload_value.get("user_id").is_some() {
                let owner = payload_value["user_id"].as_i64().filter(|owner| *owner > 0);
                let Some(owner) = owner.filter(|_| {
                    payload_value.as_object().is_some_and(|body| body.len() == 2 && body.contains_key("cursor"))
                }) else {
                    return Err(StorageError::protocol("Invalid owner-scoped worker watch request"));
                };
                return channel.watch_filtered(&json!({"cursor":payload_value["cursor"]}), deadline, None, Some(owner));
            }
            return channel.watch(&payload_value, deadline);
        }
        if operation.starts_with("native_checkpoint.") {
            if request.get("command_id").is_some_and(|value| !value.is_null()) {
                return Err(StorageError::protocol("Native checkpoint controls cannot use command receipts"));
            }
            let Some(nc) = &self.native_checkpoint else {
                return Err(StorageError::new(
                    "database_unsupported",
                    "Native checkpoint controls require the SQLite backend",
                ));
            };
            return nc.dispatch(&kind, &operation, &payload_value, deadline);
        }
        if kind == "maintenance" && self.read_only_preview {
            return Err(read_only());
        }
        let admitted_command_id = request.get("command_id").and_then(Value::as_str);
        if kind == "command" && !crate::receipt::command_id_valid(admitted_command_id) {
            return Err(StorageError::protocol("A valid command_id is required"));
        }
        match (kind.as_str(), operation.as_str()) {
            ("health", "system.health") => {
                let mut health = self.backend.health(deadline);
                let is_sqlite = matches!(self.backend, AuthorityBackend::Sqlite(_));
                health["ownerScopedWorkerClaims"] = json!(1);
                health["ownerScopedProjectIntegration"] = json!(1);
                health["ownerScopedAssignmentPublication"] = json!(1);
                health[tofu_contracts::worker_assignment::SQL_OWNER_SCOPED_CAPABILITY] = json!(1);
                if !self.read_only_preview {
                    health[tofu_contracts::coordinator_report::PUBLICATION_CAPABILITY] = json!(1);
                    health[tofu_contracts::coordinator_board::CAPABILITY] = json!(1);
                    health[tofu_contracts::coordinator_deadline::CAPABILITY] = json!(1);
                    health[tofu_contracts::coordinator_deadline::RECOVERY_CAPABILITY] = json!(1);
                    health[tofu_contracts::coordinator_deadline::DUE_WITNESS_CAPABILITY] = json!(1);
                    if is_sqlite {
                        health[tofu_contracts::live_guidance::SQLITE_COORDINATOR_CAPABILITY] = json!(1);
                        health[tofu_contracts::live_guidance::SQLITE_MANAGED_CAPABILITY] = json!(1);
                        health[tofu_contracts::pending_guidance::SQLITE_MANAGED_LATE_CAPABILITY] = json!(1);
                    }
                    health[tofu_contracts::router_report_notice::CAPABILITY] = json!(1);
                    health[tofu_contracts::coordinator_report::FILES_CAPABILITY] = json!(1);
                    health[tofu_contracts::conversation_dispatch::OWNER_SCOPED_SETTLED_EDIT_CAPABILITY] = json!(1);
                    health[tofu_contracts::conversation_dispatch::OWNER_SCOPED_TURN_RECOVERY_CAPABILITY] = json!(1);
                }
                health["ownerScopedTurnEvents"] = json!(1);
                health["ownerScopedConversationAttemptBounds"] = json!(1);
                health["ownerScopedConversationAttemptEvents"] = json!(1);
                health["ownerScopedConversationAttemptRoundReceipts"] = json!(1);
                health["ownerScopedConversationAttemptTimingList"] = json!(1);
                health["ownerScopedManualCompaction"] = json!(1);
                health["ownerScopedSwarmStatus"] = json!(1);
                if is_sqlite {
                    health[tofu_contracts::swarm_native_dispatch::SQLITE_CAPABILITY] = json!(1);
                }
                health[tofu_contracts::account_read::BILLING_HEALTH_FIELD] = json!(1);
                health[tofu_contracts::account_read::WALLET_LEDGER_HEALTH_FIELD] = json!(1);
                health[tofu_contracts::account_read::ADMIN_USER_HEALTH_FIELD] = json!(1);
                health[tofu_contracts::account_read::ADMIN_DIRECTORY_HEALTH_FIELD] = json!(1);
                health["ownerScopedProjectConsultationDispatch"] = json!(1);
                if !self.read_only_preview {
                    health[tofu_contracts::account_patch::ADMIN_USER_PATCH_HEALTH_FIELD] = json!(1);
                    health[tofu_contracts::account_patch::ADMIN_USER_KEY_MINT_HEALTH_FIELD] = json!(1);
                    health[tofu_contracts::account_patch::OPERATOR_KEY_HEALTH_FIELD] = json!(1);
                    health[tofu_contracts::account_patch::ADMIN_USER_CREATE_HEALTH_FIELD] = json!(1);
                    health[tofu_contracts::password_session::HEALTH_FIELD] = json!(1);
                    health["ownerScopedAutomationExecution"] = json!(1);
                    health["ownerScopedDesktopPairing"] = json!(1);
                    health["ownerScopedDesktopDeviceWaits"] = json!(1);
                    health["ownerScopedDesktopDeviceWaitRegistration"] = json!(1);
                    health["ownerScopedDesktopDeviceWaitDelivery"] = json!(1);
                    health["ownerScopedDesktopConnectionObservation"] = json!(1);
                    health["ownerScopedDesktopDeviceWaitSelector"] = json!(1);
                    health["ownerScopedDesktopConfirmation"] = json!(1);
                    health["ownerScopedDesktopDefaults"] = json!(1);
                    health["ownerScopedDesktopReplacement"] = json!(1);
                    health["ownerScopedOrchestrationRoleAdmission"] = json!(1);
                    health["ownerScopedOrchestrationRoleExecution"] = json!(1);
                    if is_sqlite {
                        health[tofu_contracts::headless_completion_sqlite::CAPABILITY] = json!(1);
                        health[tofu_contracts::headless_completion_sqlite::EVENTS_CAPABILITY] = json!(1);
                        health[tofu_contracts::headless_completion_sqlite::STREAM_CAPABILITY] = json!(1);
                        health[tofu_contracts::headless_completion_sqlite::STOP_CAPABILITY] = json!(1);
                        health[tofu_contracts::headless_completion_sqlite::FREE_AGENT_CAPABILITY] = json!(1);
                        health[tofu_contracts::headless_client_sqlite::CAPABILITY] = json!(1);
                    }
                    health["ownerScopedOrchestrationRoleChain"] = json!(1);
                    health["ownerScopedOrchestrationFirstEdgeBranch"] = json!(1);
                    health["ownerScopedOrchestrationChecklistRole"] = json!(1);
                    health["ownerScopedOrchestrationFirstEdgeChecklist"] = json!(1);
                    health["ownerScopedOrchestrationControlRecovery"] = json!(1);
                    health["ownerScopedOrchestrationHumanGate"] = json!(1);
                    health["ownerScopedOrchestrationHumanGateOpen"] = json!(1);
                }
                if let Some(pipeline) = self.backend.logical_outbox() {
                    health["logical_outbox"] = pipeline.status();
                    if !pipeline.health_ready() {
                        health["ready"] = Value::Bool(false);
                    }
                }
                return Ok(health);
            }
            ("metrics", "system.metrics") => {
                let mut metrics = self.backend.metrics();
                metrics["rpc"] = json!({
                    "active": self.active.load(Ordering::SeqCst),
                    "capacity": 0,
                    "backlog_hint": self.backend.rpc_capacity(),
                    "peak_active": self.peak_active.load(Ordering::SeqCst),
                    "waiting": 0,
                    "rejected": self.rejected.load(Ordering::SeqCst),
                    // No glibc idle heap trim exists in this process; the
                    // counters stay at their truthful zero.
                    "idle_trim_attempts": 0,
                    "idle_trim_successes": 0,
                    "idle_trim_reclaimed_bytes": 0,
                    "idle_trim_last_before_bytes": 0,
                    "idle_trim_last_after_bytes": 0,
                    "idle_trim_duration_ns_total": 0,
                    "idle_trim_last_duration_ns": 0,
                });
                if let Some(pipeline) = self.backend.logical_outbox() {
                    metrics["logical_outbox"] = pipeline.status();
                }
                metrics["process"] = process_metrics();
                metrics["attempt_events"] = crate::attempt_event_metrics::snapshot();
                let faults = crate::faults::status();
                if faults["enabled"] == Value::Bool(true) {
                    metrics["fault_injection"] = faults;
                }
                return Ok(metrics);
            }
            ("maintenance", "system.integrity_check") => return self.backend.integrity_check(deadline),
            ("maintenance", "system.preflight") => {
                return Ok(match &self.backend {
                    AuthorityBackend::Sqlite(backend) => backend.health()["preflight"].clone(),
                    AuthorityBackend::Postgres(backend) => backend.startup_preflight().clone(),
                })
            }
            ("command" | "maintenance", "system.backup") => return self.backend.backup(deadline),
            ("maintenance", "system.baseline") => return self.backend.baseline(deadline),
            _ => {}
        }
        if !matches!(kind.as_str(), "maintenance" | "query" | "command") {
            return Err(StorageError::protocol("Invalid storage request kind"));
        }
        let Value::Object(payload) = &payload_value else {
            return Err(StorageError::protocol("Storage payload must be an object"));
        };
        use tofu_contracts::account_patch::{
            AccountPatch, AdminUserCreate, AdminUserKeyMint, OperatorKeyMutation, ADMIN_USER_CREATE,
            ADMIN_USER_CREATE_PROOF_FIELD, ADMIN_USER_KEY_MINT, ADMIN_USER_KEY_MINT_PROOF_FIELD, ADMIN_USER_PATCH,
            ADMIN_USER_PATCH_PROOF_FIELD, OPERATOR_KEY_FIELD, OPERATOR_KEY_PROOF_FIELD,
        };
        use tofu_contracts::password_session::{self, PasswordSessionMint};
        let account_proof_field = match operation.as_str() {
            "credential.create" | "credential.update"
                if payload.contains_key(OPERATOR_KEY_FIELD) && payload.contains_key(OPERATOR_KEY_PROOF_FIELD) =>
            {
                Some(OPERATOR_KEY_PROOF_FIELD)
            }
            ADMIN_USER_PATCH => Some(ADMIN_USER_PATCH_PROOF_FIELD),
            ADMIN_USER_CREATE if payload.contains_key(ADMIN_USER_CREATE_PROOF_FIELD) => {
                Some(ADMIN_USER_CREATE_PROOF_FIELD)
            }
            ADMIN_USER_KEY_MINT if payload.contains_key(ADMIN_USER_KEY_MINT_PROOF_FIELD) => {
                Some(ADMIN_USER_KEY_MINT_PROOF_FIELD)
            }
            "credential.create" if payload.contains_key(password_session::PROOF_FIELD) => {
                Some(password_session::PROOF_FIELD)
            }
            _ => None,
        };
        let account_body = if let Some(proof_field) = account_proof_field {
            use hmac::{Hmac, Mac};
            let refused = || StorageError::new("database_forbidden", "Invalid scoped account command proof");
            if kind != "command" {
                return Err(refused());
            }
            let mut body = payload.clone();
            let proof = body.remove(proof_field).ok_or_else(refused)?;
            let signature = proof
                .as_str()
                .filter(|text| text.len() == 64)
                .and_then(|text| hex::decode(text).ok())
                .ok_or_else(refused)?;
            let command_id = request.get("command_id").and_then(Value::as_str).ok_or_else(refused)?;
            let signed_body = Value::Object(body);
            let message = if operation == ADMIN_USER_PATCH {
                let patch: AccountPatch = serde_json::from_value(signed_body.clone()).map_err(|_| refused())?;
                patch.sqlite_proof_message(command_id)
            } else if proof_field == OPERATOR_KEY_PROOF_FIELD {
                let key: OperatorKeyMutation = serde_json::from_value(signed_body.clone()).map_err(|_| refused())?;
                if key.sqlite_actor_owner(&operation).is_none() {
                    return Err(refused());
                }
                key.sqlite_proof_message(&operation, command_id)
            } else if proof_field == ADMIN_USER_KEY_MINT_PROOF_FIELD {
                let mint: AdminUserKeyMint = serde_json::from_value(signed_body.clone()).map_err(|_| refused())?;
                mint.sqlite_proof_message(command_id)
            } else if proof_field == ADMIN_USER_CREATE_PROOF_FIELD {
                let create: AdminUserCreate = serde_json::from_value(signed_body.clone()).map_err(|_| refused())?;
                create.sqlite_proof_message(command_id)
            } else {
                let mint: PasswordSessionMint = serde_json::from_value(signed_body.clone()).map_err(|_| refused())?;
                mint.sqlite_proof_message(command_id)
            }
            .map_err(|_| refused())?;
            let mut mac = Hmac::<Sha256>::new_from_slice(self.token.as_bytes()).map_err(|_| refused())?;
            mac.update(&message);
            mac.verify_slice(&signature).map_err(|_| refused())?;
            Some(signed_body)
        } else {
            if payload.contains_key(ADMIN_USER_PATCH_PROOF_FIELD)
                || payload.contains_key(ADMIN_USER_CREATE_PROOF_FIELD)
                || payload.contains_key(ADMIN_USER_KEY_MINT_PROOF_FIELD)
                || payload.contains_key(OPERATOR_KEY_FIELD)
                || payload.contains_key(OPERATOR_KEY_PROOF_FIELD)
                || payload.contains_key(password_session::PROOF_FIELD)
            {
                return Err(StorageError::new("database_forbidden", "Unexpected scoped account command proof"));
            }
            None
        };
        let payload_value = account_body.as_ref().unwrap_or(&payload_value);
        let Some(payload) = payload_value.as_object() else {
            return Err(StorageError::protocol("Authority payload must be a JSON object"));
        };
        if payload.contains_key(password_session::LOOKUP_SCOPE_FIELD)
            && (operation != password_session::AUTHENTICATION
                || kind != "query"
                || payload.get(password_session::LOOKUP_SCOPE_FIELD) != Some(&Value::Bool(true))
                || payload.len() != 3
                || !payload.get("user_id").and_then(Value::as_i64).is_some_and(|owner| owner > 0)
                || !payload.get("email").is_some_and(Value::is_string))
        {
            return Err(StorageError::new("database_forbidden", "Invalid scoped password lookup"));
        }
        use tofu_contracts::account_read::{
            AccountReadAccess, AccountReadScope, ADMIN_USER_GET, ADMIN_USER_LIST, ADMIN_USER_SCOPE_FIELD,
            BILLING_SCOPE_FIELD, LEDGER_LIST, PAYMENT_LIST, WALLET_GET,
        };
        let (scope_field, other_field) = if matches!(operation.as_str(), ADMIN_USER_GET | ADMIN_USER_LIST) {
            (ADMIN_USER_SCOPE_FIELD, BILLING_SCOPE_FIELD)
        } else {
            (BILLING_SCOPE_FIELD, ADMIN_USER_SCOPE_FIELD)
        };
        let read_scope_error = || StorageError::new("database_forbidden", "Invalid native account read scope");
        if payload.contains_key(other_field) {
            return Err(read_scope_error());
        }
        let account_read = payload
            .get(scope_field)
            .map(|scope| serde_json::from_value::<AccountReadScope>(scope.clone()))
            .transpose()
            .map_err(|_| read_scope_error())?;
        if account_read.is_some_and(|scope| {
            kind != "query"
                || !scope.permits(&operation)
                || (operation == ADMIN_USER_LIST
                    && payload.get("user_id").and_then(Value::as_u64) != Some(scope.owner_user_id))
        }) {
            return Err(read_scope_error());
        }
        let billing_account =
            if account_read.is_some() && matches!(operation.as_str(), PAYMENT_LIST | WALLET_GET | LEDGER_LIST) {
                Some(
                    payload
                        .get("user_id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(|| StorageError::new("database_forbidden", "Billing read requires an account"))?,
                )
            } else {
                None
            };
        let compaction = payload.get("_nativeManualCompaction") == Some(&Value::Bool(true));
        let private_compaction_record =
            payload.get("namespace").and_then(Value::as_str) == Some(crate::native_manual_compaction::RECORD_NAMESPACE);
        if private_compaction_record && !compaction {
            return Err(StorageError::new("database_forbidden", "Invalid native manual compaction scope"));
        }
        let device_wait = payload.get(tofu_contracts::desktop_device_waits::NATIVE_SCOPE) == Some(&Value::Bool(true));
        if (payload.contains_key(tofu_contracts::desktop_device_waits::REGISTER)
            || payload.contains_key(tofu_contracts::desktop_device_waits::DELIVER)
            || payload.contains_key(tofu_contracts::desktop_device_waits::OBSERVE))
            && !device_wait
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Native desktop wait mutation requires its owner scope",
            ));
        }
        let draft_scope = payload.get("namespace").and_then(Value::as_str)
            == Some(tofu_contracts::research_protocol_draft::NAMESPACE)
            || (operation.starts_with("billing.")
                && payload
                    .get("ref_id")
                    .and_then(Value::as_str)
                    .and_then(tofu_contracts::research_protocol_draft::request_digest)
                    .is_some());
        if draft_scope && !compaction {
            return Err(StorageError::new(
                "database_forbidden",
                "Research protocol draft requires its scoped authority",
            ));
        }
        let direct_chat_wallet = operation.starts_with("billing.")
            && payload.get("ref_id").and_then(Value::as_str).is_some_and(|request| {
                request.starts_with(tofu_contracts::direct_model_pricing::DIRECT_CHAT_REQUEST_PREFIX)
            });
        if direct_chat_wallet && !compaction {
            return Err(StorageError::new("database_forbidden", "Direct chat wallet requires its scoped authority"));
        }
        let spec = self.resolve(&operation, &kind)?;
        let receipt_required = spec.requires_receipt(payload)
            || (matches!(operation.as_str(), "turn.event.record" | "turn.event.record_batch")
                && payload.get("_nativeOwnerScope") == Some(&Value::Bool(true)))
            || (operation == "event.append_batch"
                && payload.get(tofu_contracts::headless_client_sqlite::EVENT_BATCH_SCOPE) == Some(&Value::Bool(true)));
        let execute = |session: &crate::session::Session<'_>| {
            if compaction {
                crate::native_manual_compaction::authorize(session, &operation, payload)?;
            }
            if let (Some(scope), Some(account)) = (account_read, billing_account) {
                if matches!(scope.access, AccountReadAccess::OwnAccount) {
                    crate::ops::identity::require_wallet_owner(session, account, scope.owner_user_id as i64)?;
                }
            }
            if matches!(operation.as_str(), "record.get" | "record.list" | "record.put" | "record.delete") {
                crate::ops::desktop_pairing::authorize(session, &operation, payload)?;
                crate::ops::core::records::authorize_working_facts(session, &operation, payload)?;
                crate::ops::core::records::authorize_tool_archive(session, &operation, payload)?;
                crate::ops::core::records::authorize_acceptance(session, &operation, payload)?;
            }
            if operation == "record.device_policy_commit" && payload.contains_key("owner_user_id") {
                crate::ops::desktop_pairing::authorize_device_policy(session, payload)?;
            }
            let result = if device_wait && operation == "credential.touch" {
                crate::ops::desktop_device_waits::observe(session, payload)?
            } else if device_wait {
                crate::ops::desktop_device_waits::execute(session, &operation, payload)?
            } else if account_proof_field == Some(OPERATOR_KEY_PROOF_FIELD) {
                crate::ops::identity::operator_key_mutation(session, &operation, payload)?
            } else if account_proof_field == Some(ADMIN_USER_KEY_MINT_PROOF_FIELD) {
                crate::ops::identity::tenant_user_key_mint(session, payload)?
            } else if account_proof_field == Some(password_session::PROOF_FIELD) {
                crate::ops::identity::mint_password_session(session, payload)?
            } else if account_proof_field == Some(ADMIN_USER_CREATE_PROOF_FIELD) {
                crate::ops::identity::admin_create_user(session, payload)?
            } else {
                (spec.handler)(session, payload)?
            };
            match spec.after {
                Some(after) => after(session, &operation, payload, result),
                None => Ok(result),
            }
        };
        if kind == "query" {
            return self.backend.query(&operation, execute, deadline);
        }
        let digest = hex::encode(Sha256::digest(json::canonical_json(&json!({
            "operation": operation,
            "payload": payload_value,
        }))));
        if kind == "maintenance" {
            if receipt_required {
                return Err(StorageError::protocol("Maintenance operations cannot require command receipts"));
            }
            return self.backend.command(
                &operation,
                &digest,
                None,
                &execute,
                deadline,
                false,
                spec.transaction_timeout_s,
            );
        }
        let priority = request.get("priority").filter(|value| json::truthy(value));
        if let Some(priority) = priority {
            if !matches!(priority.as_str(), Some("user" | "event" | "maintenance")) {
                return Err(StorageError::protocol("Invalid storage priority"));
            }
        }
        let command_id = match request.get("command_id") {
            Some(Value::String(id)) => Some(id.as_str()),
            _ => None,
        };
        if receipt_required && !matches!(request.get("command_id"), Some(Value::String(_))) {
            return Err(StorageError::protocol("A valid command_id is required"));
        }
        let captured_record_bytes = std::cell::Cell::new(None);
        let pipeline = self.backend.logical_outbox();
        let with_outbox = |session: &crate::session::Session<'_>| {
            if !pipeline.is_some_and(|pipeline| pipeline.capture_enabled()) {
                return execute(session);
            }
            session.begin_logical_capture();
            let response = execute(session);
            let mutations = session.finish_logical_capture();
            let response = response?;
            if mutations.iter().any(|mutation| mutation["rowcount"].as_u64().unwrap_or(0) > 0) {
                captured_record_bytes.set(pipeline.expect("enabled pipeline").capture(
                    session,
                    &operation,
                    request_id,
                    &digest,
                    command_id,
                    payload_value,
                    &response,
                    &mutations,
                )?);
            }
            Ok(response)
        };
        let result = self.backend.command(
            &operation,
            &digest,
            command_id,
            &with_outbox,
            deadline,
            receipt_required,
            spec.transaction_timeout_s,
        );
        if result.is_ok() {
            if let Some(pipeline) = pipeline {
                pipeline.notify(captured_record_bytes.get());
            }
        }
        result
    }

    fn resolve(&self, operation: &str, kind: &str) -> Result<ops::OperationSpec, StorageError> {
        if let Some(spec) = ops::registry().get(operation) {
            if spec.kind.as_str() != kind {
                return Err(StorageError::protocol("Storage operation kind mismatch"));
            }
            return Ok(*spec);
        }
        if let Some(spec) = ops::plugins::dynamic(operation, kind) {
            return Ok(spec);
        }
        if let Some(owner) = ops::native_only_operation(operation) {
            return Err(StorageError::new(
                "database_unsupported",
                format!("{operation} requires the native TofuDB authority ({owner})"),
            ));
        }
        if ops::catalog().iter().any(|(name, ..)| name == operation) {
            return Err(StorageError::new(
                "database_unsupported",
                format!("{operation} requires the native TofuDB authority"),
            ));
        }
        let _ = Kind::Query;
        Err(StorageError::protocol("Unknown storage operation"))
    }
}

#[cfg(test)]
mod admission_tests;
#[cfg(test)]
mod direct_wallet_tests;
