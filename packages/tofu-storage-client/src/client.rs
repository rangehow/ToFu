//! The application-facing storage.v2 client (`packages/tofu-storage-client/src`).
//!
//! RPCs borrow demand-created authenticated sessions from [`SessionPool`];
//! replay-safety classification, backoff and deadlines are the Python
//! client's, constant for constant (`docs/STORAGE.md`, "Client retry
//! contract"): reads replay freely, commands replay only with a pre-dispatch
//! proof or a classified availability failure under their unchanged command
//! identity, and a runtime-bound client waits transient failures out while
//! its supervised authority is alive, within the live-authority retry budget;
//! only another replay that would exceed that budget stops the call.
//!
//! The client is synchronous: every call runs on its caller's thread. An
//! async caller runs it on a dedicated thread per call, never a capped or
//! CPU-sized pool (`docs/RESOURCE_CONTROL.md`, "Hardware never limits work").

use std::borrow::Cow;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::cancel::Cancellation;
use crate::checkpoint::{now_seconds, CheckpointPort, CheckpointTransport};
use crate::contract::contract;
use crate::error::{from_wire, StorageError, StorageResult};
use crate::policy::{self, StorageServiceObservations};
use crate::pool::{Acquire, PoolSnapshot, SessionPool};
use crate::semantics::{
    application_notice, application_result, committed_result, request_payload,
    request_payload_bytes, validate_operation,
};
use crate::session::{Session, SessionTransport, TransportError, TransportResult, WireResponse};
use crate::timed_lock::TimedLock;

/// A successful call this slow is authority pressure no retry surfaced.
pub const SLOW_RPC_WARN: Duration = Duration::from_secs(2);

/// How a client opens one exclusive session (`open_session`).
///
/// The loopback framed connector is the default. The Python boundary installs
/// an in-process adapter connector for the supervisor-owned embedded engine so
/// both transports share this pool, replay loop and error taxonomy.
pub trait SessionConnector: Send + Sync {
    /// Open one authenticated session. `cancellation` is bound for the whole
    /// handshake so a caller can stop a cold connect.
    fn open(
        &self,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Box<dyn SessionTransport>>;
}

struct TcpConnector {
    host: String,
    port: u16,
    unix_socket: Option<std::path::PathBuf>,
    secret: Vec<u8>,
    owner_id: u64,
    tenant_id: Option<u64>,
}

impl SessionConnector for TcpConnector {
    fn open(
        &self,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Box<dyn SessionTransport>> {
        #[cfg(unix)]
        if let Some(ref sock) = self.unix_socket {
            if sock.exists() {
                if let Ok(session) = Session::connect_unix(
                    sock,
                    &self.secret,
                    self.owner_id,
                    self.tenant_id,
                    &[contract().storage_schema_version],
                    timeout,
                    cancellation,
                ) {
                    return Ok(Box::new(session) as Box<dyn SessionTransport>);
                }
            }
        }
        Session::connect(
            &self.host,
            self.port,
            &self.secret,
            self.owner_id,
            self.tenant_id,
            &[contract().storage_schema_version],
            timeout,
            cancellation,
        )
        .map(|session| Box::new(session) as Box<dyn SessionTransport>)
    }
}
/// Idle sockets retained when the daemon declares no connection budget.
const POOL_SIZE_LEAN_FALLBACK: usize = 4;
/// The socket outlives the wire deadline only by the answer's round trip.
const SOCKET_TIMEOUT_SLACK: Duration = Duration::from_secs(1);
/// Retire idle sessions well before any daemon build's idle reaping (30 s).
const SESSION_IDLE_CAP: Duration = Duration::from_secs(20);

/// Write-time redaction applied to every command payload before it is sent.
pub trait WriteRedactor: Send + Sync {
    /// `owner_user_id` is the client's authenticated owner, whose
    /// model-routing keys join the known set. Implementations return the
    /// payload by reference when nothing was redacted, so the common
    /// no-credential write performs no payload clone.
    fn redact<'a>(
        &self,
        payload: &'a Map<String, Value>,
        owner_user_id: u64,
    ) -> Cow<'a, Map<String, Value>>;
}

/// Observability and commit publication ports; every method defaults to a no-op.
pub trait StorageObserver: Send + Sync {
    /// One finished call: `outcome` is `success`, `error` or `cancelled`.
    /// `code` is the classified failure code (`""` on success) and
    /// `command_id` the receipt identity of a mutating call.
    #[allow(clippy::too_many_arguments)]
    fn rpc(
        &self,
        _kind: &str,
        _operation: &str,
        _elapsed: Duration,
        _outcome: &str,
        _code: &str,
        _command_id: Option<&str>,
        _attempts: u32,
    ) {
    }
    /// One scheduled replay.
    fn retry(&self, _retry: &RetryNotice<'_>) {}
    /// A slow wait the calling thread's owner presents (`observe_storage_wait`).
    fn slow_wait(&self, _error: &StorageError) {}
    /// Post-commit notices of one command, already mapped for observers.
    fn committed_events(&self, _events: &[Value]) {}
    /// One command committed (`publish_committed_operation`).
    fn committed_operation(&self, _operation: &str) {}
}

/// One scheduled replay of a classified transient failure.
pub struct RetryNotice<'a> {
    pub kind: &'a str,
    pub operation: &'a str,
    pub next_attempt: u32,
    /// `None` while the call waits on the runtime's liveness instead.
    pub attempt_cap: Option<u32>,
    pub pause: Duration,
    pub error: &'a StorageError,
    pub waited: Duration,
}

struct SilentObserver;
impl StorageObserver for SilentObserver {}

/// The selected runtime's liveness witness (`bind_runtime_recovery`).
pub trait RuntimeRecovery: Send + Sync {
    /// Wait out one pause, then answer the ready generation, or fail once the
    /// authority is proven down or the runtime is stopping.
    fn resolve(&self, pause: Duration) -> StorageResult<Arc<StorageV2Client>>;
}

/// The authenticated protocol of the already-selected authority.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StorageBackend {
    #[default]
    TofuDb,
    Sqlite,
    Postgres,
}

impl StorageBackend {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::TofuDb => "tofudb",
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
        }
    }

    /// Declarative capabilities derived once for this backend.
    pub fn capabilities(self) -> crate::semantics::StorageCapabilities {
        crate::semantics::StorageCapabilities::for_backend(self)
    }

    fn protocol(self) -> &'static str {
        self.capabilities().wire_protocol
    }
}

/// Construction parameters (`StorageV2Client.__init__`).
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub backend: StorageBackend,
    pub host: String,
    pub port: u16,
    pub secret: Vec<u8>,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
    /// Per-request I/O policy; floored at 50 ms.
    pub timeout: Duration,
    /// Attempt bound without a liveness witness; floored at 1.
    pub read_attempts: u32,
    pub session_pool_size: Option<usize>,
    /// Optional local `AF_UNIX` stream socket path; when present and reachable
    /// on Unix hosts, sessions prefer `AF_UNIX` over loopback TCP automatically.
    pub unix_socket: Option<std::path::PathBuf>,
}

impl ClientConfig {
    pub fn new(
        host: &str,
        port: u16,
        secret: &[u8],
        owner_id: u64,
        tenant_id: Option<u64>,
    ) -> Self {
        Self {
            backend: StorageBackend::TofuDb,
            host: host.to_owned(),
            port,
            secret: secret.to_vec(),
            owner_id,
            tenant_id,
            timeout: Duration::from_secs(5),
            read_attempts: 3,
            session_pool_size: None,
            unix_socket: None,
        }
    }

    pub fn capabilities(&self) -> crate::semantics::StorageCapabilities {
        self.backend.capabilities()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Query,
    Command,
    Maintenance,
    Metrics,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Query => "query",
            Kind::Command => "command",
            Kind::Maintenance => "maintenance",
            Kind::Metrics => "metrics",
        }
    }
}

/// A decode outcome after a complete exchange.
enum Decoded<T> {
    /// A classified failure answer; the session stays aligned.
    Failure(StorageError),
    /// The answer could not be decoded; the session is retired.
    Codec(String),
    Value(T),
}

fn pool_size_from_budget(budget: &Map<String, Value>) -> usize {
    budget
        .get("maximumConnections")
        .and_then(Value::as_u64)
        .filter(|value| *value >= 1)
        .map_or(POOL_SIZE_LEAN_FALLBACK, |value| (value / 2).max(1) as usize)
}

pub(crate) fn unix_ms_after(timeout: Duration) -> u64 {
    ((now_seconds() + timeout.as_secs_f64()) * 1000.0) as u64
}

fn jitter_fraction() -> f64 {
    (uuid::Uuid::new_v4().as_u128() >> 75) as f64 / (1u64 << 53) as f64
}

fn deadline_or(deadline: Option<Duration>, default: Duration) -> Duration {
    deadline
        .map(|deadline| deadline.max(Duration::from_millis(1)))
        .unwrap_or(default)
}

/// The pooled-path mapping of a transport failure (`_exchange_once`).
fn classify_transport(error: TransportError, operation: &str) -> StorageError {
    match error {
        TransportError::Wire {
            code,
            message,
            retryable,
        } => from_wire(Some(&code), Some(&message), retryable, operation),
        TransportError::ConnectionClosed => {
            let mut error = StorageError::retryable(
                "database_unavailable",
                "storage.v2 authority closed the connection",
                50,
            );
            error.connection_closed = true;
            error
        }
        TransportError::NotDispatched => StorageError::retryable(
            "database_unavailable",
            "storage.v2 transport closed before dispatch",
            25,
        )
        .not_dispatched(),
        TransportError::Protocol(detail) => StorageError::new(
            "database_protocol_error",
            format!("storage.v2 protocol violation: {detail}"),
        ),
        TransportError::Io => StorageError::retryable(
            "database_unavailable",
            "storage.v2 authority is unavailable",
            100,
        ),
        TransportError::Codec(detail) => StorageError::new(
            "database_protocol_error",
            format!("storage.v2 codec failure: {detail}"),
        ),
    }
}

/// The dedicated health lane's mapping (`_health_call`).
fn classify_health_transport(error: TransportError, operation: &str) -> StorageError {
    match error {
        TransportError::ConnectionClosed => StorageError::retryable(
            "database_unavailable",
            "storage.v2 authority closed the health connection",
            100,
        ),
        TransportError::Protocol(_) => StorageError::new(
            "database_protocol_error",
            "storage.v2 health protocol violation",
        ),
        other => classify_transport(other, operation),
    }
}

fn decode_response(response: WireResponse, operation: &str) -> Decoded<Value> {
    if response.status != 0 {
        return Decoded::Failure(from_wire(
            response.error_code.as_deref(),
            response.error_message.as_deref(),
            response.retryable,
            operation,
        ));
    }
    match response.json() {
        Ok(value) => Decoded::Value(value),
        Err(detail) => Decoded::Codec(detail),
    }
}

pub struct StorageV2Client {
    backend: StorageBackend,
    capabilities: crate::semantics::StorageCapabilities,
    source_config: Option<ClientConfig>,
    host: String,
    port: u16,
    owner_id: u64,
    tenant_id: Option<u64>,
    timeout: Duration,
    read_attempts: u32,
    connector: Arc<dyn SessionConnector>,
    pool: SessionPool,
    readiness_budget: Mutex<Map<String, Value>>,
    health_lane: TimedLock,
    health_session: Mutex<Option<Box<dyn SessionTransport>>>,
    recovery: RwLock<Option<Arc<dyn RuntimeRecovery>>>,
    redactor: RwLock<Option<Arc<dyn WriteRedactor>>>,
    observer: RwLock<Arc<dyn StorageObserver>>,
    service_observations: StorageServiceObservations,
    checkpoint: CheckpointPort,
    #[cfg(feature = "async")]
    mux: Option<Arc<crate::async_mux::AsyncMuxClient>>,
}

pub(crate) fn validate_config(config: &ClientConfig) -> StorageResult<()> {
    let invalid = |message: &str| StorageError::new("database_protocol_error", message);
    if !matches!(config.host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(invalid("storage.v2 is loopback-only"));
    }
    if !(32..=256).contains(&config.secret.len()) {
        return Err(invalid("storage.v2 secret must contain 32..256 bytes"));
    }
    if config.owner_id == 0 || config.tenant_id == Some(0) {
        return Err(invalid("storage.v2 owner/tenant IDs must be positive"));
    }
    Ok(())
}

impl StorageV2Client {
    pub fn new(config: ClientConfig) -> StorageResult<Self> {
        validate_config(&config)?;
        let capabilities = config.capabilities();
        let source_config = config.clone();
        let connector: Arc<dyn SessionConnector> = if capabilities.uses_sql_sidecar_transport {
            Arc::new(crate::sql_session::SqlConnector::new(&config)?)
        } else {
            Arc::new(TcpConnector {
                host: config.host.clone(),
                port: config.port,
                unix_socket: config.unix_socket.clone(),
                secret: config.secret.clone(),
                owner_id: config.owner_id,
                tenant_id: config.tenant_id,
            })
        };
        #[cfg(feature = "async")]
        let mux = capabilities.supports_async_mux.then(|| {
            crate::async_mux::AsyncMuxClient::new(crate::async_mux::AsyncMuxConfig {
                host: config.host.clone(),
                port: config.port,
                unix_socket: config.unix_socket.clone(),
                secret: config.secret.clone(),
                owner_id: config.owner_id,
                tenant_id: config.tenant_id,
            })
        });
        let mut client = Self::with_connector(config, connector);
        client.source_config = Some(source_config);
        #[cfg(feature = "async")]
        {
            client.mux = mux;
        }
        Ok(client)
    }

    /// A validated client whose sessions come from an installed connector.
    ///
    /// The configuration still supplies the authenticated scope, endpoint
    /// identity and call policy; only session creation differs.
    pub fn with_connector(config: ClientConfig, connector: Arc<dyn SessionConnector>) -> Self {
        let timeout = config.timeout.max(Duration::from_millis(50));
        let size = config
            .session_pool_size
            .unwrap_or(POOL_SIZE_LEAN_FALLBACK)
            .max(1);
        let capabilities = config.capabilities();
        Self {
            backend: config.backend,
            capabilities,
            source_config: None,
            host: config.host,
            port: config.port,
            owner_id: config.owner_id,
            tenant_id: config.tenant_id,
            timeout,
            read_attempts: config.read_attempts.max(1),
            connector,
            pool: SessionPool::new(size, SESSION_IDLE_CAP),
            readiness_budget: Mutex::new(Map::new()),
            health_lane: TimedLock::default(),
            health_session: Mutex::new(None),
            recovery: RwLock::new(None),
            redactor: RwLock::new(None),
            observer: RwLock::new(Arc::new(SilentObserver)),
            service_observations: StorageServiceObservations::new(),
            checkpoint: CheckpointPort::new(timeout),
            #[cfg(feature = "async")]
            mux: None,
        }
    }

    pub fn backend(&self) -> StorageBackend {
        self.backend
    }

    /// Declarative backend capabilities for this storage client.
    pub fn capabilities(&self) -> crate::semantics::StorageCapabilities {
        self.capabilities
    }

    /// Derive an owner-scoped client targeting the same authority with an
    /// explicit `owner_id`. Reuses `Arc::clone(self)` with zero overhead when
    /// `owner_id` already matches this client's bound owner.
    pub fn for_owner(self: &Arc<Self>, owner_id: u64) -> StorageResult<Arc<Self>> {
        if owner_id == 0 {
            return Err(StorageError::new(
                "database_protocol_error",
                "storage.v2 owner/tenant IDs must be positive",
            ));
        }
        if owner_id == self.owner_id {
            return Ok(Arc::clone(self));
        }
        let mut config = self.source_config.clone().ok_or_else(|| {
            StorageError::new(
                "database_unsupported",
                "Cannot derive secondary owner client from custom connector",
            )
        })?;
        config.owner_id = owner_id;
        let derived = Self::new(config)?;
        if let Some(redactor) = self
            .redactor
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            derived.set_write_redactor(redactor);
        }
        derived.set_observer(self.observer());
        if let Some(recovery) = self
            .recovery
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            derived.bind_runtime_recovery(recovery);
        }
        Ok(Arc::new(derived))
    }

    pub fn endpoint(&self) -> (&str, u16) {
        (&self.host, self.port)
    }

    pub fn owner_id(&self) -> u64 {
        self.owner_id
    }

    pub fn tenant_id(&self) -> Option<u64> {
        self.tenant_id
    }

    pub fn request_timeout(&self) -> Duration {
        self.timeout
    }

    /// Bind the selected runtime's liveness witness before publication.
    pub fn bind_runtime_recovery(&self, recovery: Arc<dyn RuntimeRecovery>) {
        *self.recovery.write().unwrap_or_else(|p| p.into_inner()) = Some(recovery);
    }

    /// Install the write-time redaction every `command()` payload passes.
    /// Production installs [`StorageV2Client::install_credential_redaction`].
    pub fn set_write_redactor(&self, redactor: Arc<dyn WriteRedactor>) {
        *self.redactor.write().unwrap_or_else(|p| p.into_inner()) = Some(redactor);
    }

    pub fn set_observer(&self, observer: Arc<dyn StorageObserver>) {
        *self.observer.write().unwrap_or_else(|p| p.into_inner()) = observer;
    }

    fn observer(&self) -> Arc<dyn StorageObserver> {
        self.observer
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn budget(&self) -> MutexGuard<'_, Map<String, Value>> {
        self.readiness_budget
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    /// Record the daemon's credential-free readiness `resourceBudget`.
    pub fn set_readiness_budget(&self, budget: Option<Map<String, Value>>) {
        let budget = budget.unwrap_or_default();
        let size = pool_size_from_budget(&budget);
        *self.budget() = budget;
        self.pool.resize(size);
    }

    pub fn readiness_budget(&self) -> Map<String, Value> {
        self.budget().clone()
    }

    /// Pool counters plus the idle-retention ceiling the budget allows.
    pub fn resource_snapshot(&self) -> (PoolSnapshot, usize) {
        (self.pool.snapshot(), pool_size_from_budget(&self.budget()))
    }

    /// How long one writer may ask the authority to take
    /// (`lib.storage.deadline_policy.storage_write_deadline`).
    pub fn storage_write_deadline(
        &self,
        operation: &str,
        kind: &str,
        floor_seconds: Option<f64>,
        ceiling_seconds: Option<f64>,
    ) -> f64 {
        policy::storage_write_deadline(
            &self.service_observations,
            operation,
            kind,
            floor_seconds,
            ceiling_seconds,
        )
    }

    /// The observed service time of one operation (`storage_service_estimate`).
    pub fn storage_service_estimate(&self, kind: &str, operation: &str) -> Option<f64> {
        self.service_observations.estimate(kind, operation)
    }

    /// Drop every recorded service sample (`reset_storage_service_observations`).
    pub fn reset_storage_service_observations(&self) {
        self.service_observations.reset();
    }

    pub fn resize_resource_capacity(&self, capacity: usize) -> Result<(), String> {
        let ceiling = pool_size_from_budget(&self.budget());
        if !(1..=ceiling).contains(&capacity) {
            return Err("storage capacity exceeds selected authority budget".to_owned());
        }
        self.pool.resize(capacity);
        Ok(())
    }

    /// Close every idle session and the health lane; in-flight sessions
    /// retire on release. Idempotent; a closed client answers classified errors.
    pub fn close(&self) {
        #[cfg(feature = "async")]
        if let Some(ref mux) = self.mux {
            mux.close();
        }
        self.pool.close();
        self.checkpoint.close();
        let session = self
            .health_session
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(mut session) = session {
            session.close();
        }
    }

    fn open_session(
        &self,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Box<dyn SessionTransport>> {
        self.connector.open(timeout, cancellation)
    }

    /// One pooled-session exchange: `transfer` owns the wire, `decode` its answer.
    fn exchange<T, R>(
        &self,
        operation: &str,
        timeout: Duration,
        cancellation: Option<&Cancellation>,
        transfer: impl FnOnce(&mut dyn SessionTransport) -> TransportResult<T>,
        decode: impl FnOnce(T) -> Decoded<R>,
    ) -> StorageResult<R> {
        let started_at = Instant::now();
        let stop_at = started_at + timeout;
        let (mut session, acquired_at) = match self.pool.acquire_at(
            started_at,
            timeout,
            cancellation,
            |remaining, cancellation| self.open_session(remaining, cancellation),
        )? {
            (Acquire::Session(session), acquired_at) => (session, acquired_at),
            (Acquire::Transport(error), _) => return Err(classify_transport(error, operation)),
        };
        let remaining = stop_at.saturating_duration_since(acquired_at);
        if remaining.is_zero() {
            self.pool.release(session, false);
            return Err(StorageError::retryable(
                "database_timeout",
                "storage.v2 request expired before dispatch",
                25,
            )
            .not_dispatched());
        }
        // When an idle session was acquired immediately without waiting,
        // `timeout + SOCKET_TIMEOUT_SLACK` stays exact across consecutive RPCs
        // of the same timeout so `Session::set_timeout` skips redundant
        // `SO_RCVTIMEO`/`SO_SNDTIMEO` syscalls while staying within the same
        // `stop_at + SOCKET_TIMEOUT_SLACK` bound.
        let socket_timeout = if timeout.saturating_sub(remaining) < SOCKET_TIMEOUT_SLACK {
            timeout + SOCKET_TIMEOUT_SLACK
        } else {
            remaining + SOCKET_TIMEOUT_SLACK
        };
        if session.set_timeout(socket_timeout).is_err() {
            self.pool.release(session, true);
            return Err(classify_transport(TransportError::Io, operation));
        }
        let outcome = {
            let _binding = cancellation
                .and_then(|cancel| session.interrupt_handle().map(|handle| cancel.bind(handle)));
            transfer(session.as_mut())
        };
        let cancelled = cancellation.is_some_and(Cancellation::is_cancelled);
        let answer = match outcome {
            Ok(answer) => answer,
            Err(error) => {
                self.pool.release(session, true);
                return Err(classify_transport(error, operation));
            }
        };
        match decode(answer) {
            Decoded::Value(value) => {
                self.pool.release(session, cancelled);
                Ok(value)
            }
            Decoded::Failure(error) => {
                self.pool.release(session, cancelled);
                Err(error)
            }
            Decoded::Codec(detail) => {
                self.pool.release(session, true);
                Err(StorageError::new(
                    "database_protocol_error",
                    format!("storage.v2 codec failure: {detail}"),
                ))
            }
        }
    }

    /// One pooled transport attempt; replay policy belongs to the caller.
    fn request_once(
        &self,
        operation: &str,
        body: &Map<String, Value>,
        timeout: Duration,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        self.exchange(
            operation,
            timeout,
            cancellation,
            |session| session.request(operation, body, command_id, deadline_unix_ms),
            |response| decode_response(response, operation),
        )
    }

    /// [`Self::request_once`] over an already-serialized payload object:
    /// framed transports send the bytes untouched, with no payload clone
    /// or re-serialization on the attempt path.
    fn request_once_bytes(
        &self,
        operation: &str,
        body_bytes: &[u8],
        timeout: Duration,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        self.exchange(
            operation,
            timeout,
            cancellation,
            |session| session.request_bytes(operation, body_bytes, command_id, deadline_unix_ms),
            |response| decode_response(response, operation),
        )
    }

    fn attempt(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        timeout: Duration,
        command_id: Option<&str>,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        let body_bytes = request_payload_bytes(operation, payload, self.owner_id)?;
        let deadline_unix_ms = unix_ms_after(timeout);
        self.request_once_bytes(
            operation,
            &body_bytes,
            timeout,
            command_id,
            deadline_unix_ms,
            cancellation,
        )
    }

    fn waits_while_alive(&self, kind: Kind) -> bool {
        matches!(kind, Kind::Query | Kind::Command)
            && self
                .recovery
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .is_some()
    }

    #[allow(clippy::too_many_arguments)]
    fn call(
        &self,
        kind: Kind,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
        command_id: Option<&str>,
        cancellation: Option<&Cancellation>,
        wait_override: Option<bool>,
    ) -> StorageResult<Value> {
        validate_operation(operation)?;
        let timeout = deadline_or(deadline, self.timeout);
        let read_replay_safe = matches!(kind, Kind::Query | Kind::Metrics);
        let attempts = if read_replay_safe || kind == Kind::Command {
            self.read_attempts
        } else {
            1
        };
        // tofu-db rejects any state-mutating op that lacks a command_id, and
        // maintenance-kind operations mutate. Only reads may omit it.
        let generated;
        let wire_command_id = if kind == Kind::Query {
            None
        } else {
            Some(match command_id {
                Some(command_id) => command_id,
                None => {
                    generated = format!("{operation}:{}", uuid::Uuid::new_v4().simple());
                    generated.as_str()
                }
            })
        };
        let observer = self.observer();
        let started = Instant::now();
        let mut active: Option<Arc<StorageV2Client>> = None;
        let mut waits_while_alive: Option<bool> = None;
        let mut attempt: u32 = 0;
        loop {
            let client = active.as_deref().unwrap_or(self);
            // Every replay gets the full wire deadline: no aggregate budget
            // shrinks it, so a retry after a slow attempt is never born expired.
            let error =
                match client.attempt(operation, payload, timeout, wire_command_id, cancellation) {
                    Ok(result) => {
                        let elapsed = started.elapsed();
                        observer.rpc(
                            kind.name(),
                            operation,
                            elapsed,
                            "success",
                            "",
                            wire_command_id,
                            attempt + 1,
                        );
                        self.service_observations.observe(
                            kind.name(),
                            operation,
                            elapsed.as_secs_f64(),
                        );
                        return Ok(result);
                    }
                    Err(error) => error,
                };
            if cancellation.is_some_and(Cancellation::is_cancelled) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "cancelled",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                return Err(error);
            }
            // `deadline_elapsed` arrives non-retryable because that single
            // wire flag also gates command replay, but both server variants
            // are replay-safe: admission rejects pre-dispatch, and an
            // execution deadline aborts the transaction pre-commit.
            let retry_classified = policy::transient_answer(&error.code, error.retryable);
            let busy_command = kind == Kind::Command && error.code == "database_busy";
            let command_replay_safe = kind == Kind::Command
                && policy::command_replay_safe(
                    &error.code,
                    error.request_not_dispatched,
                    error.connection_closed,
                );
            if !retry_classified || !(read_replay_safe || command_replay_safe) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                return Err(error);
            }
            let waits = *waits_while_alive.get_or_insert_with(|| {
                wait_override.unwrap_or(true) && self.waits_while_alive(kind)
            });
            let mut attempt_cap = None;
            if !waits {
                let cap = policy::attempt_cap(busy_command, attempts);
                attempt_cap = Some(cap);
                if attempt + 1 >= cap {
                    observer.rpc(
                        kind.name(),
                        operation,
                        started.elapsed(),
                        "error",
                        &error.code,
                        wire_command_id,
                        attempt + 1,
                    );
                    return Err(error);
                }
            }
            let delay = policy::replay_delay_seconds(
                attempt,
                busy_command,
                error.request_not_dispatched,
                error.retry_after_ms,
            );
            let pause = Duration::from_secs_f64(policy::jittered_pause(delay, jitter_fraction()));
            let waited = started.elapsed();
            if waits
                && !policy::live_authority_retry_fits(waited.as_secs_f64(), pause.as_secs_f64())
            {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                let last: String = error.message.chars().take(160).collect();
                let mut budget_error = StorageError::new(
                    "database_timeout",
                    format!(
                        "storage.v2 {} {} stopped after {:.1}s and {} attempt(s) because \
                         another replay would exceed its {:.0}s retry budget; last failure \
                         {}: {}. The authority is alive but has not completed this \
                         operation; retry the operation, or inspect storage health and logs.",
                        kind.name(),
                        operation,
                        waited.as_secs_f64(),
                        attempt + 1,
                        policy::LIVE_AUTHORITY_RETRY_BUDGET_SECONDS,
                        error.code,
                        last,
                    ),
                )
                .with_operation(operation);
                budget_error.retryable = true;
                budget_error.wire_code = "retry_budget_exhausted".to_owned();
                return Err(budget_error);
            }
            observer.retry(&RetryNotice {
                kind: kind.name(),
                operation,
                next_attempt: attempt + 2,
                attempt_cap,
                pause,
                error: &error,
                waited,
            });
            attempt += 1;
            if !waits {
                std::thread::sleep(pause);
                continue;
            }
            // A slow call's wait belongs to its thread's owner, which presents
            // it and may end it (Stop, shutdown).
            if waited >= SLOW_RPC_WARN {
                observer.slow_wait(&error);
            }
            let recovery = self
                .recovery
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(recovery) = recovery else {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt,
                );
                return Err(error);
            };
            // Transport loss does not prove whether a command committed;
            // replaying its unchanged receipt identity on the live generation
            // resolves the ambiguity.
            let candidate = match recovery.resolve(pause) {
                Ok(candidate) => candidate,
                Err(failure) => {
                    observer.rpc(
                        kind.name(),
                        operation,
                        started.elapsed(),
                        "error",
                        &failure.code,
                        wire_command_id,
                        attempt,
                    );
                    return Err(failure);
                }
            };
            if (candidate.owner_id, candidate.tenant_id) != (self.owner_id, self.tenant_id) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    "database_integrity",
                    wire_command_id,
                    attempt,
                );
                return Err(StorageError::new(
                    "database_integrity",
                    "Storage recovery changed the authenticated authority scope",
                ));
            }
            active = Some(candidate);
        }
    }

    pub fn query(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        self.query_with_wait(operation, payload, deadline, cancellation, true)
    }

    /// `query` with the caller's liveness-wait policy.
    ///
    /// `wait_while_alive = false` keeps the attempt bound even when the client
    /// has a runtime recovery witness: the Python boundary sets it for calls
    /// made on an asyncio event-loop thread, where parking on storage would
    /// stall the loop (`v2_client::_waits_while_alive`).
    pub fn query_with_wait(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
        cancellation: Option<&Cancellation>,
        wait_while_alive: bool,
    ) -> StorageResult<Value> {
        let result = self.call(
            Kind::Query,
            operation,
            payload,
            deadline,
            None,
            cancellation,
            Some(wait_while_alive),
        )?;
        application_result(operation, result)
    }

    /// Reads answered by one pipelined exchange on one pooled session.
    ///
    /// Element `i` is what `query(requests[i])` returns. A read answered with
    /// a classified transient failure, or left unanswered because the
    /// exchange failed, is read again through `query` and its replay policy.
    pub fn query_many(
        &self,
        requests: &[(String, Option<Map<String, Value>>)],
        deadline: Option<Duration>,
    ) -> Vec<StorageResult<Value>> {
        self.query_many_with_wait(requests, deadline, true)
    }

    /// Borrowed variant of [`Self::query_many`] that pipelines read requests
    /// without cloning operation strings or payload [`Map`]s.
    pub fn query_many_refs(
        &self,
        requests: &[(&str, Option<&Map<String, Value>>)],
        deadline: Option<Duration>,
    ) -> Vec<StorageResult<Value>> {
        self.query_many_refs_with_wait(requests, deadline, true)
    }

    /// `query_many` with the caller's liveness-wait policy for rereads.
    pub fn query_many_with_wait(
        &self,
        requests: &[(String, Option<Map<String, Value>>)],
        deadline: Option<Duration>,
        wait_while_alive: bool,
    ) -> Vec<StorageResult<Value>> {
        let refs: Vec<(&str, Option<&Map<String, Value>>)> = requests
            .iter()
            .map(|(operation, payload)| (operation.as_str(), payload.as_ref()))
            .collect();
        self.query_many_refs_with_wait(&refs, deadline, wait_while_alive)
    }

    /// Borrowed variant of [`Self::query_many_with_wait`] that pipelines read
    /// requests without cloning operation strings or payload [`Map`]s.
    pub fn query_many_refs_with_wait(
        &self,
        requests: &[(&str, Option<&Map<String, Value>>)],
        deadline: Option<Duration>,
        wait_while_alive: bool,
    ) -> Vec<StorageResult<Value>> {
        let mut outcomes: Vec<Option<StorageResult<Value>>> = Vec::with_capacity(requests.len());
        let mut first_invalid: Option<StorageError> = None;
        for (operation, _) in requests {
            if let Err(error) = validate_operation(operation) {
                if first_invalid.is_none() {
                    first_invalid = Some(error.clone());
                }
                outcomes.push(Some(Err(error)));
            } else {
                outcomes.push(None);
            }
        }
        if let Some(error) = first_invalid {
            // validate_operation raises before any exchange in Python.
            return requests.iter().map(|_| Err(error.clone())).collect();
        }
        let observer = self.observer();
        if requests.len() > 1 {
            let timeout = deadline_or(deadline, self.timeout);
            let started = Instant::now();
            let bodies: StorageResult<Vec<(String, Vec<u8>)>> = requests
                .iter()
                .map(|&(operation, payload)| {
                    request_payload_bytes(operation, payload, self.owner_id)
                        .map(|body| (operation.to_owned(), body))
                })
                .collect();
            let bodies = match bodies {
                Ok(bodies) => bodies,
                Err(error) => return requests.iter().map(|_| Err(error.clone())).collect(),
            };
            let deadline_unix_ms = unix_ms_after(timeout);
            let responses = self
                .exchange(
                    requests[0].0,
                    timeout,
                    None,
                    |session| session.request_many_bytes(&bodies, deadline_unix_ms),
                    Decoded::Value,
                )
                .unwrap_or_default();
            for (index, response) in responses.into_iter().enumerate() {
                let Some(response) = response else { continue };
                let operation = requests[index].0;
                let outcome = match decode_response(response, operation) {
                    Decoded::Value(value) => application_result(operation, value),
                    Decoded::Failure(error) => Err(error),
                    Decoded::Codec(detail) => Err(StorageError::new(
                        "database_protocol_error",
                        format!("storage.v2 codec failure: {detail}"),
                    )),
                };
                match outcome {
                    Ok(value) => {
                        let elapsed = started.elapsed();
                        observer.rpc("query", operation, elapsed, "success", "", None, 1);
                        self.service_observations.observe(
                            "query",
                            operation,
                            elapsed.as_secs_f64(),
                        );
                        outcomes[index] = Some(Ok(value));
                    }
                    Err(error) if policy::transient_answer(&error.code, error.retryable) => {}
                    Err(error) => {
                        observer.rpc(
                            "query",
                            operation,
                            started.elapsed(),
                            "error",
                            &error.code,
                            None,
                            1,
                        );
                        outcomes[index] = Some(Err(error));
                    }
                }
            }
        }
        outcomes
            .into_iter()
            .enumerate()
            .map(|(index, outcome)| {
                outcome.unwrap_or_else(|| {
                    let (operation, payload) = requests[index];
                    self.query_with_wait(operation, payload, deadline, None, wait_while_alive)
                })
            })
            .collect()
    }

    fn prepare_command_payload<'a>(
        &self,
        operation: &str,
        payload: Option<&'a Map<String, Value>>,
    ) -> StorageResult<Option<Cow<'a, Map<String, Value>>>> {
        let redactor = self
            .redactor
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let redacted = match (payload, redactor) {
            (Some(payload), Some(redactor)) => Some(redactor.redact(payload, self.owner_id)),
            (Some(_), None) => {
                return Err(StorageError::new(
                    "database_protocol_error",
                    "storage.v2 command refused: no write redactor is installed",
                ))
            }
            (None, _) => None,
        };
        // A borrowed redaction is the payload itself: unchanged by
        // construction, so the payload-equality guards below can skip the
        // deep comparison entirely.
        let redaction_unchanged = matches!(&redacted, Some(Cow::Borrowed(_)));
        if operation == "record.put"
            && payload.is_some_and(|payload| {
                payload.contains_key(tofu_contracts::coordinator_board::WRITE)
            })
            && !redaction_unchanged
            && payload != redacted.as_deref()
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Task board contains values requiring credential redaction",
            )
            .not_dispatched());
        }
        if operation == "artifact.create"
            && payload.is_some_and(|payload| {
                payload.get("source").and_then(Value::as_str) == Some("response_file")
            })
            && !redaction_unchanged
            && payload != redacted.as_deref()
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Response file contains values requiring credential redaction",
            )
            .not_dispatched());
        }
        if operation == "record.put"
            && payload.is_some_and(|payload| {
                use tofu_contracts::working_facts_records::{CONSUMERS, FACTS};
                matches!(
                    payload.get("namespace").and_then(Value::as_str),
                    Some(FACTS | CONSUMERS)
                )
            })
            && !redaction_unchanged
            && payload != redacted.as_deref()
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Working facts contain values requiring credential redaction",
            )
            .not_dispatched());
        }
        if operation == crate::contract::ENVIRONMENT_PUT
            && !redaction_unchanged
            && payload != redacted.as_deref()
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Environment checkpoints contain values requiring credential redaction",
            )
            .not_dispatched());
        }
        if matches!(
            operation,
            crate::contract::TRADING_PUT | crate::contract::TRADING_BATCH
        ) && !redaction_unchanged
            && payload != redacted.as_deref()
        {
            return Err(StorageError::new(
                "database_forbidden",
                "Trading records contain values requiring credential redaction",
            )
            .not_dispatched());
        }
        Ok(redacted)
    }

    /// One command; its payload passes the installed write redaction first.
    ///
    /// Python's `command()` always redacts. With no redactor installed a
    /// command that carries a payload is refused before anything is sent,
    /// rather than stored unredacted.
    pub fn command(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        command_id: Option<&str>,
        deadline: Option<Duration>,
    ) -> StorageResult<Value> {
        let redacted = self.prepare_command_payload(operation, payload)?;
        self.command_pre_redacted(operation, redacted.as_deref(), command_id, deadline)
    }

    /// One command whose payload the caller already redacted.
    ///
    /// The Python boundary applies `lib.tool_results.credential_redaction`
    /// before dispatch (the same place it always did) and then calls this
    /// entry; direct Rust callers use [`StorageV2Client::command`], which
    /// still refuses an unredacted payload. Both share the commit tail below.
    pub(crate) fn command_pre_redacted(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        command_id: Option<&str>,
        deadline: Option<Duration>,
    ) -> StorageResult<Value> {
        self.command_pre_redacted_with_wait(operation, payload, command_id, deadline, true)
    }

    /// `command_pre_redacted` with the caller's liveness-wait policy.
    pub(crate) fn command_pre_redacted_with_wait(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        command_id: Option<&str>,
        deadline: Option<Duration>,
        wait_while_alive: bool,
    ) -> StorageResult<Value> {
        let result = self.call(
            Kind::Command,
            operation,
            payload,
            deadline,
            command_id,
            None,
            Some(wait_while_alive),
        )?;
        self.finish_committed(operation, result)
    }

    fn finish_committed(&self, operation: &str, result: Value) -> StorageResult<Value> {
        let observer = self.observer();
        let committed = committed_result(result)?;
        if let Some(events) = committed.events {
            let mut notices = Vec::with_capacity(events.len());
            for event in events {
                let Value::Object(event) = event else {
                    unreachable!("checked envelope")
                };
                notices.push(application_notice(event, Some(self.owner_id))?);
            }
            observer.committed_events(&notices);
        }
        let value = application_result(operation, committed.value)?;
        observer.committed_operation(operation);
        Ok(value)
    }

    pub fn maintenance(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
    ) -> StorageResult<Value> {
        let deadline = Some(deadline.unwrap_or(Duration::from_secs(30)));
        self.call(
            Kind::Maintenance,
            operation,
            payload,
            deadline,
            None,
            None,
            None,
        )
    }

    /// Daemon metrics plus the readiness budget; never fails.
    pub fn metrics(&self, deadline: Option<Duration>) -> Value {
        let budget = self.readiness_budget();
        let deadline = Some(deadline.unwrap_or(Duration::from_secs(2)));
        let reported = self
            .call(
                Kind::Metrics,
                "system.metrics",
                Some(&Map::new()),
                deadline,
                None,
                None,
                None,
            )
            .ok();
        let mut metrics = match reported {
            Some(Value::Object(reported)) => reported,
            _ => Map::new(),
        };
        metrics.insert("backend".to_owned(), Value::from(self.backend.name()));
        metrics.insert("protocol".to_owned(), Value::from(self.backend.protocol()));
        if !budget.is_empty() && !metrics.contains_key("resourceBudget") {
            metrics.insert("resourceBudget".to_owned(), Value::Object(budget));
        }
        Value::Object(metrics)
    }

    /// Daemon-reported health on the dedicated lane, or the `conversation.count`
    /// round trip on binaries without `system.health`.
    pub fn health(&self, deadline: Option<Duration>) -> Value {
        let budget = self.readiness_budget();
        let deadline = Some(deadline.unwrap_or(Duration::from_secs(2)));
        let identity = |result: &mut Map<String, Value>, ready: bool| {
            result.insert("ready".to_owned(), Value::from(ready));
            result.insert("backend".to_owned(), Value::from(self.backend.name()));
            result.insert("protocol".to_owned(), Value::from(self.backend.protocol()));
            result.insert("owner_id".to_owned(), Value::from(self.owner_id));
            result.insert(
                "tenant_id".to_owned(),
                self.tenant_id.map(Value::from).unwrap_or(Value::Null),
            );
        };
        let mut result = Map::new();
        identity(&mut result, false);
        match self.health_call("system.health", deadline) {
            Err(error) if error.code != "unknown_operation" => {
                result.insert("probe_error".to_owned(), Value::from(error.code));
                if !budget.is_empty() {
                    result.insert("resourceBudget".to_owned(), Value::Object(budget));
                }
                return Value::Object(result);
            }
            Err(_) => {}
            Ok(Value::Object(reported)) => {
                let ready = reported.get("ready").is_some_and(python_truthy);
                for (key, value) in reported {
                    result.insert(key, value);
                }
                identity(&mut result, ready);
                if !budget.is_empty() && !result.contains_key("resourceBudget") {
                    result.insert("resourceBudget".to_owned(), Value::Object(budget));
                }
                return Value::Object(result);
            }
            Ok(_) => {}
        }
        match self.health_call("conversation.count", deadline) {
            Ok(_) => {
                result.insert("ready".to_owned(), Value::from(true));
            }
            Err(error) => {
                result.insert("ready".to_owned(), Value::from(false));
                result.insert("probe_error".to_owned(), Value::from(error.code));
            }
        }
        if !budget.is_empty() {
            result.insert("resourceBudget".to_owned(), Value::Object(budget));
        }
        Value::Object(result)
    }

    /// One bounded RPC on the dedicated health session, never the pool, and
    /// a single attempt: the supervisor's liveness cadence is the retry loop.
    fn health_call(&self, operation: &str, deadline: Option<Duration>) -> StorageResult<Value> {
        validate_operation(operation)?;
        let timeout = deadline_or(deadline, self.timeout);
        let deadline_unix_ms = unix_ms_after(timeout);
        let started = Instant::now();
        let lane_elapsed = || {
            StorageError::retryable(
                "database_timeout",
                "storage.v2 health lane deadline elapsed",
                25,
            )
            .not_dispatched()
        };
        let Some(_lane) = self.health_lane.acquire(timeout) else {
            return Err(lane_elapsed());
        };
        if self.pool.is_closed() {
            return Err(
                StorageError::new("database_unavailable", "storage.v2 client is closed")
                    .not_dispatched(),
            );
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(lane_elapsed());
        }
        let mut slot = self
            .health_session
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(session) = slot.as_mut() {
            if !session.probe_liveness() {
                session.close();
                *slot = None;
            }
        }
        if slot.is_none() {
            // Check reuse before dispatch. Opening a fresh socket still
            // spends the same probe deadline and sends one health RPC.
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(lane_elapsed());
            }
            match self.open_session(remaining, None) {
                Ok(session) => *slot = Some(session),
                Err(error) => return Err(classify_health_transport(error, operation)),
            }
        }
        let session = slot.as_mut().expect("health session");
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(StorageError::retryable(
                "database_timeout",
                "storage.v2 health request expired before dispatch",
                25,
            )
            .not_dispatched());
        }
        let outcome = session.set_timeout(remaining).and_then(|_| {
            let body = request_payload(operation, Some(&Map::new()), self.owner_id)
                .map_err(|error| TransportError::Codec(error.message))?;
            session.request(operation, &body, None, deadline_unix_ms)
        });
        let response = match outcome {
            Ok(response) => response,
            Err(error) => {
                slot.take();
                return Err(classify_health_transport(error, operation));
            }
        };
        match decode_response(response, operation) {
            Decoded::Value(value) => {
                self.observer().rpc(
                    "health",
                    operation,
                    started.elapsed(),
                    "success",
                    "",
                    None,
                    1,
                );
                Ok(value)
            }
            Decoded::Failure(error) => Err(error),
            Decoded::Codec(detail) => {
                slot.take();
                Err(StorageError::new(
                    "database_protocol_error",
                    format!("storage.v2 codec failure: {detail}"),
                ))
            }
        }
    }

    /// Wait for committed worker changes without a semantic database read.
    pub fn worker_watch(
        &self,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        self.commit_watch(
            &contract().worker_watch_operation,
            cursor,
            deadline_unix_ms,
            cancellation,
            false,
        )
    }

    /// Wait for committed conversation changes without a semantic database read.
    pub fn conversation_watch(
        &self,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        self.commit_watch(
            &contract().conversation_watch_operation,
            cursor,
            deadline_unix_ms,
            cancellation,
            false,
        )
    }

    /// Observe committed outcomes in one owned native Swarm run.
    pub fn swarm_result_watch(
        &self,
        conversation_id: &str,
        run_id: &str,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: &Cancellation,
    ) -> StorageResult<Value> {
        use tofu_contracts::swarm_result_watch::{Scope, FORMAT, OPERATION};

        let scope = Scope::new(self.owner_id, conversation_id, run_id).ok_or_else(|| {
            StorageError::new(
                "database_protocol_error",
                "Invalid native Swarm watch scope",
            )
        })?;
        let remaining = deadline_unix_ms as f64 / 1000.0 - now_seconds();
        if remaining <= 0.0 {
            return Err(StorageError::new(
                "database_timeout",
                "Swarm watch deadline elapsed",
            ));
        }
        let scope_value = serde_json::to_value(scope).map_err(|error| {
            StorageError::new(
                "database_protocol_error",
                format!("Failed to encode native Swarm watch scope: {error}"),
            )
        })?;
        let mut body = Map::with_capacity(2);
        body.insert("cursor".to_owned(), cursor);
        body.insert("scope".to_owned(), scope_value);
        let reply = self.request_once(
            OPERATION,
            &body,
            Duration::from_secs_f64(remaining),
            None,
            deadline_unix_ms,
            Some(cancellation),
        )?;
        if reply["format"] != FORMAT
            || !reply["cursor"].is_object()
            || !reply
                .get("results")
                .is_some_and(|result| result.is_null() || result.is_array())
        {
            return Err(StorageError::new(
                "database_protocol_error",
                "Invalid native Swarm watch receipt",
            ));
        }
        Ok(reply)
    }

    /// Wake the owned timer scan on a committed mutation. Only the cursor
    /// crosses this port; worker cancellation identifiers stay internal.
    pub fn timer_schedule_watch(
        &self,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: &Cancellation,
    ) -> StorageResult<Value> {
        self.commit_watch(
            &contract().worker_watch_operation,
            cursor,
            deadline_unix_ms,
            Some(cancellation),
            self.capabilities.uses_sidecar_timer_watch_flag,
        )
        .and_then(|reply| {
            reply["cursor"]
                .as_object()
                .cloned()
                .map(Value::Object)
                .ok_or_else(|| {
                    StorageError::new("database_protocol_error", "Timer watch returned no cursor")
                })
        })
    }

    fn commit_watch(
        &self,
        operation: &str,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
        sidecar_timer_schedule: bool,
    ) -> StorageResult<Value> {
        let remaining = deadline_unix_ms as f64 / 1000.0 - now_seconds();
        if remaining <= 0.0 {
            return Err(StorageError::new(
                "database_timeout",
                "Commit watch deadline elapsed",
            ));
        }
        let mut body = Map::new();
        body.insert("cursor".to_owned(), cursor);
        if sidecar_timer_schedule {
            body.insert("timer_schedule".to_owned(), Value::Bool(true));
        }
        self.request_once(
            operation,
            &body,
            Duration::from_secs_f64(remaining),
            None,
            deadline_unix_ms,
            cancellation,
        )
    }

    pub fn native_checkpoint_available(&self, user_id: u64) -> StorageResult<bool> {
        self.checkpoint.available(self, user_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn native_checkpoint_control(
        &self,
        operation: &str,
        payload: Map<String, Value>,
        user_id: u64,
        deadline_unix_ms: u64,
        response_bytes: u64,
    ) -> StorageResult<Value> {
        self.checkpoint.control(
            self,
            operation,
            payload,
            user_id,
            deadline_unix_ms,
            response_bytes,
        )
    }
}

#[cfg(feature = "async")]
impl StorageV2Client {
    /// True when this client has an active async multiplexed `storage.v2`
    /// transport (TofuDB); `false` for SQLite/Postgres or custom test connectors.
    pub fn has_async_mux(&self) -> bool {
        self.mux.is_some()
    }

    async fn request_once_bytes_async(
        &self,
        operation: &str,
        body_bytes: &[u8],
        timeout: Duration,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        let Some(ref mux) = self.mux else {
            return Err(StorageError::new(
                "database_protocol_error",
                "async mux transport is unavailable on this backend",
            ));
        };
        let wire = mux
            .request_bytes(
                operation,
                body_bytes,
                command_id,
                timeout,
                deadline_unix_ms,
                cancellation,
            )
            .await
            .map_err(|err| classify_transport(err, operation))?;
        match decode_response(wire, operation) {
            Decoded::Value(value) => Ok(value),
            Decoded::Failure(error) => Err(error),
            Decoded::Codec(detail) => Err(StorageError::new(
                "database_protocol_error",
                format!("storage.v2 codec failure: {detail}"),
            )),
        }
    }

    async fn attempt_async(
        &self,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        timeout: Duration,
        command_id: Option<&str>,
        cancellation: Option<&Cancellation>,
    ) -> StorageResult<Value> {
        let body_bytes = request_payload_bytes(operation, payload, self.owner_id)?;
        let deadline_unix_ms = unix_ms_after(timeout);
        self.request_once_bytes_async(
            operation,
            &body_bytes,
            timeout,
            command_id,
            deadline_unix_ms,
            cancellation,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn call_async(
        &self,
        kind: Kind,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
        command_id: Option<&str>,
        cancellation: Option<&Cancellation>,
        wait_override: Option<bool>,
    ) -> StorageResult<Value> {
        validate_operation(operation)?;
        let timeout = deadline_or(deadline, self.timeout);
        let read_replay_safe = matches!(kind, Kind::Query | Kind::Metrics);
        let attempts = if read_replay_safe || kind == Kind::Command {
            self.read_attempts
        } else {
            1
        };
        let generated;
        let wire_command_id = if kind == Kind::Query {
            None
        } else {
            Some(match command_id {
                Some(command_id) => command_id,
                None => {
                    generated = format!("{operation}:{}", uuid::Uuid::new_v4().simple());
                    generated.as_str()
                }
            })
        };
        let observer = self.observer();
        let started = Instant::now();
        let mut active: Option<Arc<StorageV2Client>> = None;
        let mut waits_while_alive: Option<bool> = None;
        let mut attempt: u32 = 0;
        loop {
            let client = active.as_deref().unwrap_or(self);
            let error = match client
                .attempt_async(operation, payload, timeout, wire_command_id, cancellation)
                .await
            {
                Ok(result) => {
                    let elapsed = started.elapsed();
                    observer.rpc(
                        kind.name(),
                        operation,
                        elapsed,
                        "success",
                        "",
                        wire_command_id,
                        attempt + 1,
                    );
                    self.service_observations.observe(
                        kind.name(),
                        operation,
                        elapsed.as_secs_f64(),
                    );
                    return Ok(result);
                }
                Err(error) => error,
            };
            if cancellation.is_some_and(Cancellation::is_cancelled) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "cancelled",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                return Err(error);
            }
            let retry_classified = policy::transient_answer(&error.code, error.retryable);
            let busy_command = kind == Kind::Command && error.code == "database_busy";
            let command_replay_safe = kind == Kind::Command
                && policy::command_replay_safe(
                    &error.code,
                    error.request_not_dispatched,
                    error.connection_closed,
                );
            if !retry_classified || !(read_replay_safe || command_replay_safe) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                return Err(error);
            }
            let waits = *waits_while_alive.get_or_insert_with(|| {
                wait_override.unwrap_or(true) && self.waits_while_alive(kind)
            });
            let mut attempt_cap = None;
            if !waits {
                let cap = policy::attempt_cap(busy_command, attempts);
                attempt_cap = Some(cap);
                if attempt + 1 >= cap {
                    observer.rpc(
                        kind.name(),
                        operation,
                        started.elapsed(),
                        "error",
                        &error.code,
                        wire_command_id,
                        attempt + 1,
                    );
                    return Err(error);
                }
            }
            let delay = policy::replay_delay_seconds(
                attempt,
                busy_command,
                error.request_not_dispatched,
                error.retry_after_ms,
            );
            let pause = Duration::from_secs_f64(policy::jittered_pause(delay, jitter_fraction()));
            let waited = started.elapsed();
            if waits
                && !policy::live_authority_retry_fits(waited.as_secs_f64(), pause.as_secs_f64())
            {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt + 1,
                );
                let last: String = error.message.chars().take(160).collect();
                let mut budget_error = StorageError::new(
                    "database_timeout",
                    format!(
                        "storage.v2 {} {} stopped after {:.1}s and {} attempt(s) because \
                         another replay would exceed its {:.0}s retry budget; last failure \
                         {}: {}. The authority is alive but has not completed this \
                         operation; retry the operation, or inspect storage health and logs.",
                        kind.name(),
                        operation,
                        waited.as_secs_f64(),
                        attempt + 1,
                        policy::LIVE_AUTHORITY_RETRY_BUDGET_SECONDS,
                        error.code,
                        last,
                    ),
                )
                .with_operation(operation);
                budget_error.retryable = true;
                budget_error.wire_code = "retry_budget_exhausted".to_owned();
                return Err(budget_error);
            }
            observer.retry(&RetryNotice {
                kind: kind.name(),
                operation,
                next_attempt: attempt + 2,
                attempt_cap,
                pause,
                error: &error,
                waited,
            });
            attempt += 1;
            if !waits {
                if let Some(cancel) = cancellation {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            observer.rpc(
                                kind.name(),
                                operation,
                                started.elapsed(),
                                "cancelled",
                                &error.code,
                                wire_command_id,
                                attempt,
                            );
                            return Err(error);
                        }
                        _ = tokio::time::sleep(pause) => {}
                    }
                } else {
                    tokio::time::sleep(pause).await;
                }
                continue;
            }
            if waited >= SLOW_RPC_WARN {
                observer.slow_wait(&error);
            }
            let recovery = self
                .recovery
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let Some(recovery) = recovery else {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    &error.code,
                    wire_command_id,
                    attempt,
                );
                return Err(error);
            };
            let resolved = tokio::task::spawn_blocking(move || recovery.resolve(pause)).await;
            let candidate = match resolved {
                Ok(Ok(candidate)) => candidate,
                Ok(Err(failure)) => {
                    observer.rpc(
                        kind.name(),
                        operation,
                        started.elapsed(),
                        "error",
                        &failure.code,
                        wire_command_id,
                        attempt,
                    );
                    return Err(failure);
                }
                Err(_) => {
                    return Err(StorageError::retryable(
                        "database_unavailable",
                        "storage recovery task panicked",
                        50,
                    ));
                }
            };
            if (candidate.owner_id, candidate.tenant_id) != (self.owner_id, self.tenant_id) {
                observer.rpc(
                    kind.name(),
                    operation,
                    started.elapsed(),
                    "error",
                    "database_integrity",
                    wire_command_id,
                    attempt,
                );
                return Err(StorageError::new(
                    "database_integrity",
                    "Storage recovery changed the authenticated authority scope",
                ));
            }
            active = Some(candidate);
        }
    }

    /// Async read over the multiplexed `storage.v2` transport (zero
    /// `spawn_blocking` on TofuDB; falls back cleanly on SQLite/Postgres or
    /// custom connectors).
    pub async fn query_async(
        self: &Arc<Self>,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        deadline: Option<Duration>,
        cancellation: Option<&Arc<Cancellation>>,
    ) -> StorageResult<Value> {
        if self.mux.is_some() {
            let result = self
                .call_async(
                    Kind::Query,
                    operation,
                    payload,
                    deadline,
                    None,
                    cancellation.map(Arc::as_ref),
                    Some(true),
                )
                .await?;
            return application_result(operation, result);
        }
        let client = Arc::clone(self);
        let operation = operation.to_owned();
        let payload = payload.cloned();
        let cancel = cancellation.cloned();
        tokio::task::spawn_blocking(move || {
            client.query(&operation, payload.as_ref(), deadline, cancel.as_deref())
        })
        .await
        .map_err(|_| {
            StorageError::retryable("database_unavailable", "storage query worker panicked", 50)
        })?
    }

    /// Async pipelined batch reads dispatched concurrently over one multiplexed
    /// `storage.v2` connection (single coalesced flush + server-side parallel
    /// execution, with independent per-element retry on transient failure).
    pub async fn query_many_async(
        self: &Arc<Self>,
        requests: &[(String, Option<Map<String, Value>>)],
        deadline: Option<Duration>,
    ) -> Vec<StorageResult<Value>> {
        let refs: Vec<(&str, Option<&Map<String, Value>>)> = requests
            .iter()
            .map(|(operation, payload)| (operation.as_str(), payload.as_ref()))
            .collect();
        self.query_many_refs_async(&refs, deadline).await
    }

    /// Borrowed variant of [`Self::query_many_async`] that serializes payloads
    /// directly from `&Map<String, Value>` with zero payload `Map` clones on
    /// the multiplexed async transport.
    pub async fn query_many_refs_async(
        self: &Arc<Self>,
        requests: &[(&str, Option<&Map<String, Value>>)],
        deadline: Option<Duration>,
    ) -> Vec<StorageResult<Value>> {
        let Some(ref mux) = self.mux else {
            let client = Arc::clone(self);
            let owned: Vec<(String, Option<Map<String, Value>>)> = requests
                .iter()
                .map(|&(op, payload)| (op.to_owned(), payload.cloned()))
                .collect();
            return tokio::task::spawn_blocking(move || client.query_many(&owned, deadline))
                .await
                .unwrap_or_else(|_| {
                    vec![Err(StorageError::retryable(
                        "database_unavailable",
                        "storage query_many worker panicked",
                        50,
                    ))]
                });
        };
        if requests.is_empty() {
            return Vec::new();
        }
        if requests.len() == 1 {
            let (op, payload) = requests[0];
            return vec![self.query_async(op, payload, deadline, None).await];
        }
        for &(operation, _) in requests {
            if let Err(error) = validate_operation(operation) {
                return requests.iter().map(|_| Err(error.clone())).collect();
            }
        }
        let bodies: StorageResult<Vec<(String, Vec<u8>)>> = requests
            .iter()
            .map(|&(operation, payload)| {
                request_payload_bytes(operation, payload, self.owner_id)
                    .map(|body| (operation.to_owned(), body))
            })
            .collect();
        let bodies = match bodies {
            Ok(bodies) => bodies,
            Err(error) => return requests.iter().map(|_| Err(error.clone())).collect(),
        };
        let observer = self.observer();
        let timeout = deadline_or(deadline, self.timeout);
        let started = Instant::now();
        let deadline_unix_ms = unix_ms_after(timeout);
        let batch_outcomes = mux
            .request_many_bytes(&bodies, timeout, deadline_unix_ms)
            .await
            .ok();

        let mut outcomes: Vec<Option<StorageResult<Value>>> =
            (0..requests.len()).map(|_| None).collect();
        if let Some(responses) = batch_outcomes {
            for (index, wire_res) in responses.into_iter().enumerate() {
                let operation = requests[index].0;
                let outcome = match wire_res {
                    Ok(response) => match decode_response(response, operation) {
                        Decoded::Value(value) => application_result(operation, value),
                        Decoded::Failure(error) => Err(error),
                        Decoded::Codec(detail) => Err(StorageError::new(
                            "database_protocol_error",
                            format!("storage.v2 codec failure: {detail}"),
                        )),
                    },
                    Err(err) => Err(classify_transport(err, operation)),
                };
                match outcome {
                    Ok(value) => {
                        let elapsed = started.elapsed();
                        observer.rpc("query", operation, elapsed, "success", "", None, 1);
                        self.service_observations.observe(
                            "query",
                            operation,
                            elapsed.as_secs_f64(),
                        );
                        outcomes[index] = Some(Ok(value));
                    }
                    Err(error) if policy::transient_answer(&error.code, error.retryable) => {}
                    Err(error) => {
                        observer.rpc(
                            "query",
                            operation,
                            started.elapsed(),
                            "error",
                            &error.code,
                            None,
                            1,
                        );
                        outcomes[index] = Some(Err(error));
                    }
                }
            }
        }
        let mut final_results = Vec::with_capacity(requests.len());
        for (index, outcome) in outcomes.into_iter().enumerate() {
            match outcome {
                Some(res) => final_results.push(res),
                None => {
                    let (operation, payload) = requests[index];
                    final_results.push(self.query_async(operation, payload, deadline, None).await);
                }
            }
        }
        final_results
    }

    /// Async mutating command with write-time redaction and replay policy over
    /// the multiplexed `storage.v2` transport.
    pub async fn command_async(
        self: &Arc<Self>,
        operation: &str,
        payload: Option<&Map<String, Value>>,
        command_id: Option<&str>,
        deadline: Option<Duration>,
    ) -> StorageResult<Value> {
        if self.mux.is_some() {
            let redacted = self.prepare_command_payload(operation, payload)?;
            let result = self
                .call_async(
                    Kind::Command,
                    operation,
                    redacted.as_deref(),
                    deadline,
                    command_id,
                    None,
                    Some(true),
                )
                .await?;
            return self.finish_committed(operation, result);
        }
        let client = Arc::clone(self);
        let operation = operation.to_owned();
        let payload = payload.cloned();
        let command_id = command_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            client.command(
                &operation,
                payload.as_ref(),
                command_id.as_deref(),
                deadline,
            )
        })
        .await
        .map_err(|_| {
            StorageError::retryable(
                "database_unavailable",
                "storage command worker panicked",
                50,
            )
        })?
    }

    /// Async long-poll commit watch for conversation updates without parking an
    /// OS thread or blocking sibling RPCs on the shared multiplexed socket.
    pub async fn conversation_watch_async(
        self: &Arc<Self>,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Arc<Cancellation>>,
    ) -> StorageResult<Value> {
        self.commit_watch_async(
            &contract().conversation_watch_operation,
            cursor,
            deadline_unix_ms,
            cancellation,
            false,
        )
        .await
    }

    /// Async long-poll commit watch for timer schedule updates without parking
    /// an OS thread.
    pub async fn timer_schedule_watch_async(
        self: &Arc<Self>,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: &Arc<Cancellation>,
    ) -> StorageResult<Value> {
        self.commit_watch_async(
            &contract().worker_watch_operation,
            cursor,
            deadline_unix_ms,
            Some(cancellation),
            self.capabilities.uses_sidecar_timer_watch_flag,
        )
        .await
        .and_then(|reply| {
            reply["cursor"]
                .as_object()
                .cloned()
                .map(Value::Object)
                .ok_or_else(|| {
                    StorageError::new("database_protocol_error", "Timer watch returned no cursor")
                })
        })
    }

    async fn commit_watch_async(
        self: &Arc<Self>,
        operation: &str,
        cursor: Value,
        deadline_unix_ms: u64,
        cancellation: Option<&Arc<Cancellation>>,
        sidecar_timer_schedule: bool,
    ) -> StorageResult<Value> {
        if self.mux.is_some() {
            let remaining = deadline_unix_ms as f64 / 1000.0 - now_seconds();
            if remaining <= 0.0 {
                return Err(StorageError::new(
                    "database_timeout",
                    "Commit watch deadline elapsed",
                ));
            }
            let mut body = Map::new();
            body.insert("cursor".to_owned(), cursor);
            if sidecar_timer_schedule {
                body.insert("timer_schedule".to_owned(), Value::Bool(true));
            }
            let body_bytes = serde_json::to_vec(&body).map_err(|err| {
                StorageError::new("database_protocol_error", format!("TypeError: {err}"))
            })?;
            return self
                .request_once_bytes_async(
                    operation,
                    &body_bytes,
                    Duration::from_secs_f64(remaining),
                    None,
                    deadline_unix_ms,
                    cancellation.map(Arc::as_ref),
                )
                .await;
        }
        let client = Arc::clone(self);
        let operation = operation.to_owned();
        let cancel = cancellation.cloned();
        tokio::task::spawn_blocking(move || {
            client.commit_watch(
                &operation,
                cursor,
                deadline_unix_ms,
                cancel.as_deref(),
                sidecar_timer_schedule,
            )
        })
        .await
        .map_err(|_| {
            StorageError::retryable(
                "database_unavailable",
                "storage commit_watch worker panicked",
                50,
            )
        })?
    }
}

impl CheckpointTransport for StorageV2Client {
    fn request_once(
        &self,
        operation: &str,
        payload: Map<String, Value>,
        _owner: u64,
        deadline_unix_ms: u64,
    ) -> StorageResult<Value> {
        let remaining = self
            .timeout
            .as_secs_f64()
            .min(deadline_unix_ms as f64 / 1000.0 - now_seconds());
        if remaining <= 0.0 {
            return Err(StorageError::new(
                "database_timeout",
                "checkpoint deadline elapsed before effects",
            ));
        }
        StorageV2Client::request_once(
            self,
            operation,
            &payload,
            Duration::from_secs_f64(remaining),
            None,
            deadline_unix_ms,
            None,
        )
    }

    fn check_scope(&self, owner: u64) -> StorageResult<()> {
        if owner != self.owner_id {
            return Err(StorageError::new(
                "database_forbidden",
                "native checkpoint owner differs",
            ));
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.pool.is_closed()
    }
}

impl Drop for StorageV2Client {
    fn drop(&mut self) {
        self.pool.close();
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_malformed_response_payload_is_a_session_retiring_codec_failure() {
        let response = WireResponse {
            status: 0,
            payload: b"not-json".to_vec(),
            error_code: None,
            error_message: None,
            retryable: false,
            payload_value: None,
        };
        match decode_response(response, "record.get") {
            Decoded::Codec(detail) => assert!(detail.contains("JSONDecodeError")),
            Decoded::Value(_) | Decoded::Failure(_) => panic!("malformed JSON was accepted"),
        }
    }

    #[test]
    fn non_cancelled_exchange_skips_interrupt_handle_acquisition() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingSession {
            interrupt_calls: Arc<AtomicUsize>,
        }

        impl SessionTransport for CountingSession {
            fn set_timeout(&mut self, _timeout: Duration) -> TransportResult<()> {
                Ok(())
            }
            fn request(
                &mut self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
                _deadline_unix_ms: u64,
            ) -> TransportResult<WireResponse> {
                Ok(WireResponse {
                    status: 0,
                    payload: br#"{"ok":true}"#.to_vec(),
                    error_code: None,
                    error_message: None,
                    retryable: false,
                    payload_value: None,
                })
            }
            fn request_many(
                &mut self,
                _requests: &[(String, Map<String, Value>)],
                _deadline_unix_ms: u64,
            ) -> TransportResult<Vec<Option<WireResponse>>> {
                Ok(Vec::new())
            }
            fn interrupt_handle(&mut self) -> Option<crate::cancel::InterruptSocket> {
                self.interrupt_calls.fetch_add(1, Ordering::SeqCst);
                None
            }
            fn probe_liveness(&mut self) -> bool {
                true
            }
            fn close(&mut self) {}
        }

        struct CountingConnector {
            interrupt_calls: Arc<AtomicUsize>,
        }

        impl SessionConnector for CountingConnector {
            fn open(
                &self,
                _timeout: Duration,
                _cancellation: Option<&Cancellation>,
            ) -> TransportResult<Box<dyn SessionTransport>> {
                Ok(Box::new(CountingSession {
                    interrupt_calls: Arc::clone(&self.interrupt_calls),
                }))
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let client = StorageV2Client::with_connector(
            ClientConfig::new("127.0.0.1", 1, b"01234567890123456789012345678901", 1, None),
            Arc::new(CountingConnector {
                interrupt_calls: Arc::clone(&calls),
            }),
        );

        let _ = client.query("record.get", None, None, None).unwrap();
        let _ = client.query("record.get", None, None, None).unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "non-cancelled RPC must not call interrupt_handle() (dup/close)"
        );

        let cancel = Cancellation::new();
        let _ = client
            .query("record.get", None, None, Some(&cancel))
            .unwrap();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "cancelled-capable RPC must still bind interrupt_handle()"
        );
    }

    #[test]
    fn query_many_refs_pipelines_borrowed_payloads_in_one_batch() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct BatchSession {
            batch_calls: Arc<AtomicUsize>,
        }

        impl SessionTransport for BatchSession {
            fn set_timeout(&mut self, _timeout: Duration) -> TransportResult<()> {
                Ok(())
            }
            fn request(
                &mut self,
                _operation: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
                _deadline_unix_ms: u64,
            ) -> TransportResult<WireResponse> {
                panic!("query_many_refs with >1 items must pipeline through request_many_bytes");
            }
            fn request_many(
                &mut self,
                _requests: &[(String, Map<String, Value>)],
                _deadline_unix_ms: u64,
            ) -> TransportResult<Vec<Option<WireResponse>>> {
                Ok(Vec::new())
            }
            fn request_many_bytes(
                &mut self,
                requests: &[(String, Vec<u8>)],
                _deadline_unix_ms: u64,
            ) -> TransportResult<Vec<Option<WireResponse>>> {
                self.batch_calls.fetch_add(1, Ordering::SeqCst);
                Ok(requests
                    .iter()
                    .map(|(_, bytes)| {
                        Some(WireResponse {
                            status: 0,
                            payload: bytes.clone(),
                            error_code: None,
                            error_message: None,
                            retryable: false,
                            payload_value: None,
                        })
                    })
                    .collect())
            }
            fn interrupt_handle(&mut self) -> Option<crate::cancel::InterruptSocket> {
                None
            }
            fn probe_liveness(&mut self) -> bool {
                true
            }
            fn close(&mut self) {}
        }

        struct BatchConnector {
            batch_calls: Arc<AtomicUsize>,
        }

        impl SessionConnector for BatchConnector {
            fn open(
                &self,
                _timeout: Duration,
                _cancellation: Option<&Cancellation>,
            ) -> TransportResult<Box<dyn SessionTransport>> {
                Ok(Box::new(BatchSession {
                    batch_calls: Arc::clone(&self.batch_calls),
                }))
            }
        }

        let batch_calls = Arc::new(AtomicUsize::new(0));
        let client = StorageV2Client::with_connector(
            ClientConfig::new("127.0.0.1", 1, b"01234567890123456789012345678901", 1, None),
            Arc::new(BatchConnector {
                batch_calls: Arc::clone(&batch_calls),
            }),
        );
        let p1 = Map::from_iter([("key".to_owned(), Value::from("k1"))]);
        let p2 = Map::from_iter([("key".to_owned(), Value::from("k2"))]);
        let results = client.query_many_refs(
            &[("record.get", Some(&p1)), ("record.get", Some(&p2))],
            None,
        );
        assert_eq!(batch_calls.load(Ordering::SeqCst), 1);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].as_ref().unwrap()["key"], "k1");
        assert_eq!(results[1].as_ref().unwrap()["key"], "k2");
    }
}
