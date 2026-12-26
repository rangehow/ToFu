//! Resident command-control TCP server, request validation, handler, and storage RPC metrics.

use super::*;
use serde::Serialize;

#[derive(Serialize)]
struct WireControlResponse<'a> {
    format: &'static str,
    #[serde(rename = "requestId")]
    request_id: &'a str,
    result: &'a Value,
    error: Option<&'a str>,
}

/// Exact bucket boundaries from `packages/tofu-core-utils/src/key_stats`.
pub const STORAGE_RPC_BUCKETS: [f64; 13] = [
    0.0005, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0,
];

#[derive(Default)]
struct HistogramSeries {
    bucket_counts: [u64; 13],
    sum: f64,
    count: u64,
}

/// Borrowable owned key so hot-path storage RPC metric updates avoid
/// allocating three `String`s when the `(kind, operation, outcome)` series
/// already exists.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RpcSeriesKey {
    kind: String,
    operation: String,
    outcome: String,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RpcSeriesKeyRef<'a>(&'a str, &'a str, &'a str);

trait RpcSeriesLookup {
    fn as_parts(&self) -> (&str, &str, &str);
}

impl RpcSeriesLookup for RpcSeriesKey {
    fn as_parts(&self) -> (&str, &str, &str) {
        (&self.kind, &self.operation, &self.outcome)
    }
}

impl RpcSeriesLookup for RpcSeriesKeyRef<'_> {
    fn as_parts(&self) -> (&str, &str, &str) {
        (self.0, self.1, self.2)
    }
}

impl<'a> std::borrow::Borrow<dyn RpcSeriesLookup + 'a> for RpcSeriesKey {
    fn borrow(&self) -> &(dyn RpcSeriesLookup + 'a) {
        self
    }
}

impl PartialEq for dyn RpcSeriesLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.as_parts() == other.as_parts()
    }
}

impl Eq for dyn RpcSeriesLookup + '_ {}

impl PartialOrd for dyn RpcSeriesLookup + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn RpcSeriesLookup + '_ {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_parts().cmp(&other.as_parts())
    }
}

/// Implements `tofu_storage_client::StorageObserver` and exports exact
/// `command_control_v1` `storage_rpc_metrics` cumulative histogram rows.
#[derive(Default)]
pub struct StorageRpcMetricsObserver {
    series: Mutex<BTreeMap<RpcSeriesKey, HistogramSeries>>,
}

impl StorageRpcMetricsObserver {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn snapshot(&self) -> Vec<Value> {
        let map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        map.iter()
            .map(|(key, stats)| {
                let mut cumulative = Vec::with_capacity(STORAGE_RPC_BUCKETS.len());
                let mut acc = 0u64;
                for c in stats.bucket_counts {
                    acc += c;
                    cumulative.push(acc);
                }
                let mut labels = Map::new();
                labels.insert("kind".into(), json!(key.kind));
                labels.insert("operation".into(), json!(key.operation));
                labels.insert("outcome".into(), json!(key.outcome));
                if key.outcome == "error" {
                    labels.insert("code".into(), json!("database_internal"));
                }
                json!({
                    "labels": Value::Object(labels),
                    "buckets": STORAGE_RPC_BUCKETS,
                    "counts": cumulative,
                    "sum": stats.sum,
                    "count": stats.count,
                })
            })
            .collect()
    }
}

impl StorageObserver for StorageRpcMetricsObserver {
    fn rpc(
        &self,
        kind: &str,
        operation: &str,
        elapsed: Duration,
        outcome: &str,
        _code: &str,
        _command_id: Option<&str>,
        _attempts: u32,
    ) {
        let seconds = elapsed.as_secs_f64();
        let norm_outcome = match outcome {
            "success" | "error" | "cancelled" => outcome,
            _ => "error",
        };
        let lookup = RpcSeriesKeyRef(kind, operation, norm_outcome);
        let mut map = self.series.lock().unwrap_or_else(|e| e.into_inner());
        let entry = if let Some(existing) = map.get_mut(&lookup as &dyn RpcSeriesLookup) {
            existing
        } else {
            map.entry(RpcSeriesKey {
                kind: kind.to_owned(),
                operation: operation.to_owned(),
                outcome: norm_outcome.to_owned(),
            })
            .or_default()
        };
        entry.sum += seconds;
        entry.count += 1;
        for (idx, &bound) in STORAGE_RPC_BUCKETS.iter().enumerate() {
            if seconds <= bound {
                entry.bucket_counts[idx] += 1;
                break;
            }
        }
    }
}

/// Authenticated, contract-validated `command_control_v1` request.
#[derive(Clone, PartialEq)]
pub struct ControlRequest {
    pub request_id: String,
    pub owner_id: u64,
    pub method: String,
    pub task_id: String,
    pub params: Map<String, Value>,
    pub deadline_unix_ms: u64,
}

impl fmt::Debug for ControlRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ControlRequest")
            .field("request_id", &self.request_id)
            .field("owner_id", &self.owner_id)
            .field("method", &self.method)
            .field("task_id", &self.task_id)
            .field("deadline_unix_ms", &self.deadline_unix_ms)
            .finish_non_exhaustive()
    }
}

/// Control execution port injected into [`CommandControlServer`].
pub trait ControlHandler: Send + Sync + 'static {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String>;

    fn handle_paper_build(
        &self,
        request: &ControlRequest,
        _cancel: &CancelToken,
    ) -> Result<Value, String> {
        self.handle(request, false)
    }
}

/// Optional source pin metadata for `retained_source_fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSourceFingerprint {
    pub source_sha256: String,
    pub source_files: u64,
}

pub type McpReconcileCallback = Arc<dyn Fn(u64, String, String) + Send + Sync>;

pub type ManualDetectCallback =
    Arc<dyn Fn(u64, &str, &str, &str, &str, &str) -> (Option<bool>, String) + Send + Sync>;

pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

pub type ShutdownCallback = Arc<dyn Fn(&str) + Send + Sync>;

pub type ChannelWakeCallback = Arc<dyn Fn() + Send + Sync>;

pub type GitHubAccountProbe = Arc<dyn Fn(u64, Value) -> Result<Value, String> + Send + Sync>;

struct OwnerChannelEntry {
    channel: String,
    wake: ChannelWakeCallback,
}

/// Full resident control handler wired to [`ActiveTurnRegistry`],
/// [`SwarmSessionRegistry`], [`PendingHumanGateRegistry`],
/// [`StorageRpcMetricsObserver`], and optional [`StorageV2Client`] / host hooks.
pub struct ResidentControlHandler {
    pub registry: Arc<ActiveTurnRegistry>,
    pub swarms: Arc<SwarmSessionRegistry>,
    pub human_gates: Arc<PendingHumanGateRegistry>,
    pub storage_metrics: Arc<StorageRpcMetricsObserver>,
    pub source_fingerprint: Option<RetainedSourceFingerprint>,
    pub hosted_channels: Mutex<Vec<String>>,
    owner_channels: Mutex<HashMap<u64, Vec<OwnerChannelEntry>>>,
    github_account_probe: OnceLock<GitHubAccountProbe>,
    device_policy_cache: Mutex<HashMap<u64, Value>>,
    pub device_policy_invalidations: AtomicUsize,
    #[cfg(test)]
    mcp_reconcile_log: Mutex<Vec<(u64, String, String)>>,
    mcp_reconcile_hook: Mutex<Option<McpReconcileCallback>>,
    mcp_catalog: OnceLock<Arc<super::super::tools::McpHostClient>>,
    manual_detect_hook: Mutex<Option<ManualDetectCallback>>,
    storage_client: OnceLock<Arc<StorageV2Client>>,
    data_root: OnceLock<std::path::PathBuf>,
    durable_job_kinds: OnceLock<Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>>,
    wake_hook: OnceLock<WakeCallback>,
    shutdown_hook: OnceLock<ShutdownCallback>,
    pub(super) endpoint: OnceLock<ControlEndpoint>,
    browser: OnceLock<Arc<tofu_browser::bridge::BrowserBridge>>,
    circuit_breaker: OnceLock<Arc<super::super::provider_wire::ProviderCircuitBreaker>>,
    pub(super) started_at_ms: u64,
    steer_seq: AtomicU64,
}

impl ResidentControlHandler {
    pub fn new(registry: Arc<ActiveTurnRegistry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            swarms: SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            storage_metrics: StorageRpcMetricsObserver::new(),
            source_fingerprint: None,
            hosted_channels: Mutex::new(Vec::new()),
            owner_channels: Mutex::new(HashMap::new()),
            github_account_probe: OnceLock::new(),
            device_policy_cache: Mutex::new(HashMap::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            #[cfg(test)]
            mcp_reconcile_log: Mutex::new(Vec::new()),
            mcp_reconcile_hook: Mutex::new(None),
            mcp_catalog: OnceLock::new(),
            manual_detect_hook: Mutex::new(None),
            storage_client: OnceLock::new(),
            data_root: OnceLock::new(),
            durable_job_kinds: OnceLock::new(),
            wake_hook: OnceLock::new(),
            shutdown_hook: OnceLock::new(),
            endpoint: OnceLock::new(),
            browser: OnceLock::new(),
            circuit_breaker: OnceLock::new(),
            started_at_ms: now_unix_ms(),
            steer_seq: AtomicU64::new(1),
        })
    }

    pub fn with_source_fingerprint(
        registry: Arc<ActiveTurnRegistry>,
        fingerprint: RetainedSourceFingerprint,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            swarms: SwarmSessionRegistry::new(),
            human_gates: PendingHumanGateRegistry::new(),
            storage_metrics: StorageRpcMetricsObserver::new(),
            source_fingerprint: Some(fingerprint),
            hosted_channels: Mutex::new(Vec::new()),
            owner_channels: Mutex::new(HashMap::new()),
            github_account_probe: OnceLock::new(),
            device_policy_cache: Mutex::new(HashMap::new()),
            device_policy_invalidations: AtomicUsize::new(0),
            #[cfg(test)]
            mcp_reconcile_log: Mutex::new(Vec::new()),
            mcp_reconcile_hook: Mutex::new(None),
            mcp_catalog: OnceLock::new(),
            manual_detect_hook: Mutex::new(None),
            storage_client: OnceLock::new(),
            data_root: OnceLock::new(),
            durable_job_kinds: OnceLock::new(),
            wake_hook: OnceLock::new(),
            shutdown_hook: OnceLock::new(),
            endpoint: OnceLock::new(),
            browser: OnceLock::new(),
            circuit_breaker: OnceLock::new(),
            started_at_ms: now_unix_ms(),
            steer_seq: AtomicU64::new(1),
        })
    }

    fn bind_once<T>(slot: &OnceLock<T>, name: &'static str, value: T) -> bool {
        if slot.set(value).is_err() {
            eprintln!("resident: ignoring duplicate {name} binding");
            return false;
        }
        true
    }

    /// Bind the listening loopback endpoint after `CommandControlServer::start`
    /// so `health` RPCs report exact `serviceId`, `host`, and `port`.
    pub fn bind_endpoint(&self, endpoint: ControlEndpoint) {
        Self::bind_once(&self.endpoint, "endpoint", endpoint);
    }

    /// Bind the authoritative `StorageV2Client` for storage-backed RPCs (`wake`,
    /// `manual_detect`, metrics observer).
    pub fn bind_browser(&self, browser: Arc<tofu_browser::bridge::BrowserBridge>) {
        Self::bind_once(&self.browser, "browser", browser);
    }

    pub fn bind_github_account_probe(&self, probe: GitHubAccountProbe) {
        Self::bind_once(&self.github_account_probe, "github_account_probe", probe);
    }

    pub fn bind_storage_client(&self, client: Arc<StorageV2Client>) {
        if Self::bind_once(&self.storage_client, "storage_client", Arc::clone(&client)) {
            client.set_observer(Arc::clone(&self.storage_metrics) as Arc<dyn StorageObserver>);
        }
    }

    /// Bind the resident data root so owner-scoped stop operations can also
    /// signal and suppress persisted background command records on disk.
    pub fn bind_data_root(&self, root: std::path::PathBuf) {
        Self::bind_once(&self.data_root, "data_root", root);
    }

    /// Bind a live durable-job-kind resolver so a boot-time capability probe
    /// that ran before the authority was ready cannot pin the advertised kinds.
    pub(in crate::engine) fn bind_durable_job_kinds_source(
        &self,
        source: Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>,
    ) {
        Self::bind_once(&self.durable_job_kinds, "durable_job_kinds", source);
    }

    /// Bind a wake callback invoked by the resident `wake` RPC to unblock `worker_watch`.
    pub fn bind_wake_hook(&self, hook: WakeCallback) {
        Self::bind_once(&self.wake_hook, "wake_hook", hook);
    }

    /// Bind a shutdown callback invoked by the resident `shutdown` RPC to trigger clean drain.
    pub fn bind_shutdown_hook(&self, hook: ShutdownCallback) {
        Self::bind_once(&self.shutdown_hook, "shutdown_hook", hook);
    }

    pub fn bind_mcp_catalog(&self, client: Arc<super::super::tools::McpHostClient>) {
        Self::bind_once(&self.mcp_catalog, "mcp_catalog", client);
    }

    /// Bind the shared process-wide [`ProviderCircuitBreaker`] (and its unified
    /// [`SupplyHealthAuthority`]) for live `supply_health_ingest` / `supply_health_snapshot` RPCs.
    pub fn bind_circuit_breaker(
        &self,
        circuit_breaker: Arc<super::super::provider_wire::ProviderCircuitBreaker>,
    ) {
        Self::bind_once(&self.circuit_breaker, "circuit_breaker", circuit_breaker);
    }

    /// Bind an async MCP reconciliation worker callback (invoked on a fresh
    /// thread so `mcp_reconcile` acknowledges queueing immediately).
    pub fn set_mcp_reconcile_hook(&self, hook: McpReconcileCallback) {
        *self
            .mcp_reconcile_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Bind a primary scheduler `manual_detect` callback.
    pub fn set_manual_detect_hook(&self, hook: ManualDetectCallback) {
        *self
            .manual_detect_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(hook);
    }

    /// Register a live owner-scoped channel executor for `channel_outbox_state` / `channel_outbox_wake`.
    pub fn register_channel_executor(
        &self,
        owner_user_id: u64,
        channel: impl Into<String>,
        wake: ChannelWakeCallback,
    ) {
        self.owner_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(owner_user_id)
            .or_default()
            .push(OwnerChannelEntry {
                channel: channel.into(),
                wake,
            });
    }

    /// Trigger all registered owner-scoped channel outbox executors.
    pub fn wake_channel_outbox_for_owner(&self, owner_user_id: u64) -> bool {
        let wakes: Vec<ChannelWakeCallback> = {
            let map = self
                .owner_channels
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.get(&owner_user_id)
                .map(|list| list.iter().map(|e| Arc::clone(&e.wake)).collect())
                .unwrap_or_default()
        };
        if !wakes.is_empty() {
            for wake in wakes {
                wake();
            }
            return true;
        }
        !self
            .hosted_channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// Populate per-owner cached device policy (evicted synchronously by `device_policy_reconcile`).
    pub fn cache_device_policy(&self, owner_user_id: u64, policy: Value) {
        self.device_policy_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner_user_id, policy);
    }

    pub fn cached_device_policy(&self, owner_user_id: u64) -> Option<Value> {
        self.device_policy_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner_user_id)
            .cloned()
    }

    #[cfg(test)]
    pub fn recorded_mcp_reconciles(&self) -> Vec<(u64, String, String)> {
        self.mcp_reconcile_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Fail-closed in-process loader/reloader for `<config_dir>/model_catalog_overlay.json`
/// used by `tofu-engine serve` both on boot and upon `catalog_overlay_reload` RPCs.
///
/// Returns `(applied_ok, active_catalog_version)`. On invalid or tampered files,
/// leaves the currently active overlay/built-in intact (fail-closed) and returns `false`.
pub fn reload_persisted_catalog_overlay_from_config_dir(
    config_dir: &std::path::Path,
) -> (bool, Option<String>) {
    let trusted = match tofu_core_utils::catalog_bundle::load_trusted_catalog_keys(None) {
        Ok(keys) => keys,
        Err(err) => {
            eprintln!("tofu-engine: failed to load trusted catalog public keys: {err}");
            let current = tofu_model_routing::catalog_overlay::active_catalog_overlay()
                .map(|o| o.catalog_version.clone());
            return (false, current);
        }
    };
    match tofu_core_utils::catalog_bundle::load_and_verify_persisted_overlay(config_dir, &trusted) {
        Ok(Some((verified, _meta))) => {
            match tofu_model_routing::catalog_overlay::install_catalog_overlay(
                &verified.raw_value,
                &verified.catalog_version,
                &verified.published_at,
                &verified.verified_key_id,
            ) {
                Ok(_) => {
                    if let Some(pricing_tables) = verified.raw_value.get("pricing_tables") {
                        tofu_core_utils::pricing::install_pricing_overlay(
                            &verified.catalog_version,
                            pricing_tables,
                        );
                    }
                    (true, Some(verified.catalog_version))
                }
                Err(err) => {
                    eprintln!(
                        "tofu-engine: verified catalog overlay {} failed activation: {}",
                        verified.catalog_version, err.message
                    );
                    let current = tofu_model_routing::catalog_overlay::active_catalog_overlay()
                        .map(|o| o.catalog_version.clone());
                    (false, current)
                }
            }
        }
        Ok(None) => {
            tofu_model_routing::catalog_overlay::clear_catalog_overlay();
            tofu_core_utils::pricing::clear_pricing_overlay();
            (true, None)
        }
        Err(err) => {
            eprintln!("tofu-engine: persisted catalog overlay rejected (fail-closed): {err}");
            let current = tofu_model_routing::catalog_overlay::active_catalog_overlay()
                .map(|o| o.catalog_version.clone());
            (false, current)
        }
    }
}

fn emit_turn_control(
    _registry: &ActiveTurnRegistry,
    request: &ControlRequest,
    method: &str,
    reason_kind: &str,
    note: &str,
    actor: crate::engine::cancel_cause::CancelActor,
) {
    let trace = crate::engine::cancel_cause::TurnControlRecord::new(
        request.owner_id,
        method,
        request.task_id.clone(),
        actor,
        reason_kind,
        note,
    );
    eprintln!("tofu-engine serve: {}", trace.log_line());
    let _ = trace.record();
}

fn control_frame_cancel_reason(
    registry: &ActiveTurnRegistry,
    request: &ControlRequest,
    method: &str,
    raw_reason: Option<&str>,
) -> String {
    use crate::engine::abort::{abort_cause, AbortInitiator};
    use crate::engine::cancel_cause::{control_cause_and_note, CancelRecord};
    let actor = registry.cancel_actor_for_task(
        request.owner_id,
        &request.task_id,
        &format!("command_control:{method}"),
    );
    let raw = raw_reason.map(str::trim).filter(|s| !s.is_empty());
    if let Some(raw) = raw {
        let lookup = abort_cause(raw);
        if !lookup.unregistered && lookup.cause.initiator != AbortInitiator::Person {
            emit_turn_control(registry, request, method, raw, "", actor);
            return raw.to_owned();
        }
    }
    let (kind, note) = control_cause_and_note(raw);
    let record = CancelRecord::new(kind, actor.clone(), note.clone());
    emit_turn_control(registry, request, method, kind, &note, actor);
    record.encode()
}

impl ControlHandler for ResidentControlHandler {
    fn handle(&self, request: &ControlRequest, closing: bool) -> Result<Value, String> {
        let draining = closing || self.registry.is_quiescing();
        if matches!(
            request.method.as_str(),
            "swarm_status" | "swarm_agent_stop" | "swarm_abort"
        ) {
            if let Some(tenant) = request.params.get("tenantId") {
                let storage = self.storage_client.get().ok_or("control_unavailable")?;
                if tenant.as_u64() != storage.tenant_id() {
                    return Err("control_refused".into());
                }
            }
        }
        match request.method.as_str() {
            "health" => {
                let (service_id, host, port) = match self.endpoint.get() {
                    Some(ep) => (ep.service_id.as_str(), ep.host.as_str(), ep.port),
                    None => ("", "127.0.0.1", 0),
                };
                let storage_scope = self
                    .storage_client
                    .get()
                    .filter(|client| !draining && client.owner_id() == request.owner_id);
                let durable_jobs = storage_scope.zip(self.durable_job_kinds.get()).map(|(client, kinds)| {
                    let (host, port) = client.endpoint();
                    json!({"storageEndpoint":[host,port],"storageTenantId":client.tenant_id(),"kinds":kinds()})
                });
                let requester = request
                    .params
                    .get("requesterPid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok())
                    .and_then(|pid| self.registry.restart_requester(pid));
                let active_turns = self.registry.active_count_excluding(requester.as_ref());
                Ok(json!({
                    "state": if draining { "closing" } else { "ready" },
                    "durableJobs": durable_jobs,
                    "serviceId": service_id,
                    "host": host,
                    "port": port,
                    "pid": std::process::id(),
                    "activeTurns": active_turns,
                    "restartRequester": requester.map(|requester| requester.to_json()),
                    "startedAtMs": self.started_at_ms,
                    "implementation": "rust",
                }))
            }
            "active_turns" => Ok(json!({
                "turns": self.registry.list_owned(request.owner_id),
            })),
            "list_active_tasks" => {
                let include_settled = request
                    .params
                    .get("includeSettled")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let tasks = self
                    .registry
                    .list_tasks_owned(request.owner_id, include_settled);
                let active_count = tasks.iter().filter(|t| t["active"] == true).count();
                let settled_count = tasks.len().saturating_sub(active_count);
                Ok(json!({
                    "tasks": tasks,
                    "activeCount": active_count,
                    "settledCount": settled_count,
                }))
            }
            "remove_settled_task" => Ok(self
                .registry
                .remove_settled_task_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "scheduled_compaction_hint" => {
                let tenant = request.params["tenantId"]
                    .as_str()
                    .ok_or("control_refused")?;
                let conversation = request.params["conversationId"]
                    .as_str()
                    .ok_or("control_refused")?;
                let marker = request.params["requestId"]
                    .as_str()
                    .ok_or("control_refused")?;
                let Some(client) = self
                    .storage_client
                    .get()
                    .filter(|client| !draining && client.owner_id() == request.owner_id)
                else {
                    return Ok(Value::Null);
                };
                Ok(self
                    .registry
                    .attach_scheduled_compaction(
                        request.owner_id,
                        tenant,
                        conversation,
                        marker,
                        |identity, worker, revision| {
                            super::super::serve::verify_scheduled_compaction_hint(
                                client, identity, worker, tenant, marker, revision,
                            )
                        },
                    )
                    .map_or(
                        Value::Null,
                        |attempt| json!({"requestId": marker, "attemptId": attempt}),
                    ))
            }
            "wake" => {
                let mut dispatched_attempt_id = Value::Null;
                if let Some(attempt_id) = request
                    .params
                    .get("attemptId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let Some(client) = self.storage_client.get() else {
                        return Err("control_unavailable".to_owned());
                    };
                    if client.owner_id() != request.owner_id {
                        return Err("control_refused".to_owned());
                    }
                    let cmd_id = super::super::process_recovery::bounded_receipt_command_id(
                        "ctrl-wake",
                        request.owner_id,
                        format!("ctrl-wake:{}:{attempt_id}", request.request_id),
                        &[&request.request_id, attempt_id],
                    );
                    let dispatch = dispatch_attempt_worker(
                        client,
                        request.owner_id,
                        attempt_id,
                        now_unix_ms(),
                        &cmd_id,
                    )
                    .map_err(|_| "control_failed".to_owned())?;
                    let expected_task = format!("conversation-attempt:{attempt_id}");
                    if dispatch["attempt"]["attemptId"] != attempt_id
                        || dispatch["attempt"]["taskId"] != expected_task
                        || dispatch["job"]["taskId"] != expected_task
                    {
                        return Err("control_failed".into());
                    }
                    dispatched_attempt_id = json!(attempt_id);
                }
                if let Some(hook) = self.wake_hook.get() {
                    hook();
                }
                Ok(json!({
                    "woken": true,
                    "dispatchedAttemptId": dispatched_attempt_id,
                }))
            }
            "shutdown" => {
                let reason = request
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("control_shutdown");
                let active = self.registry.active_count();
                if let Some(hook) = self.shutdown_hook.get() {
                    hook(reason);
                } else {
                    self.registry.cancel_all(reason);
                    self.swarms.cancel_all(reason);
                }
                Ok(json!({
                    "draining": true,
                    "activeTurns": active,
                }))
            }
            "abort" => {
                let raw_reason = request
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .or(Some("user_abort"));
                let reason =
                    control_frame_cancel_reason(&self.registry, request, "abort", raw_reason);
                Ok(self
                    .registry
                    .abort_owned(request.owner_id, &request.task_id, &reason)
                    .unwrap_or(Value::Null))
            }
            "abort_conversation_background_commands" => {
                let conv_id = request
                    .params
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                let mut stopped = self
                    .registry
                    .terminate_conversation_background_commands(request.owner_id, conv_id);
                #[cfg(target_os = "linux")]
                if let (Some(data_root), Some(storage)) =
                    (self.data_root.get(), self.storage_client.get())
                {
                    if storage.owner_id() == request.owner_id {
                        stopped = stopped.saturating_add(
                            super::super::tools::command_background_records::stop_conversation_records(
                                data_root, storage, conv_id,
                            ),
                        );
                    }
                }
                Ok(json!({
                    "stopped": stopped,
                }))
            }
            "steer" => {
                let text = request
                    .params
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                let command_id = request
                    .params
                    .get("commandId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        format!(
                            "ctrl-{}-{}",
                            std::process::id(),
                            self.steer_seq.fetch_add(1, Ordering::Relaxed)
                        )
                    });
                let block_id = format!("{STEER_BLOCK_PREFIX}{command_id}");
                let author = match request
                    .params
                    .get("author")
                    .filter(|value| value.is_object())
                    .cloned()
                {
                    Some(author) => author,
                    None => {
                        let mut fallback = json!({"actor": "virtual_user", "text": text});
                        tofu_contracts::turn_steer::normalize_steer_author(&mut fallback, text);
                        fallback
                    }
                };
                let actor = self.registry.cancel_actor_for_task(
                    request.owner_id,
                    &request.task_id,
                    "command_control:steer",
                );
                emit_turn_control(&self.registry, request, "steer", "steer", "", actor);
                let mut record = json!({
                    "blockId": block_id,
                    "commandId": command_id,
                    "count": 1,
                    "previews": [{"text": py_prefix(text, INJECTION_PREVIEW_CHARS)}],
                    "author": author,
                    "deliveryState": "pending",
                });
                if let Some(images) = request
                    .params
                    .get("images")
                    .filter(|value| value.is_array())
                {
                    record["images"] = images.clone();
                }
                match self
                    .registry
                    .enqueue_steer(request.owner_id, &request.task_id, record)
                {
                    Ok(pending) => Ok(json!({
                        "steered": true,
                        "pending": pending,
                        "blockId": block_id,
                        "commandId": command_id,
                    })),
                    Err(_) => Ok(Value::Null),
                }
            }
            "task_view" => Ok(self
                .registry
                .task_view_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "task_abort" => {
                let reason = control_frame_cancel_reason(
                    &self.registry,
                    request,
                    "task_abort",
                    Some("user_abort"),
                );
                Ok(self
                    .registry
                    .abort_owned(request.owner_id, &request.task_id, &reason)
                    .unwrap_or(Value::Null))
            }
            "interrupt" => {
                let reason = control_frame_cancel_reason(
                    &self.registry,
                    request,
                    "interrupt",
                    Some("user_abort"),
                );
                Ok(self
                    .registry
                    .interrupt_owned(request.owner_id, &request.task_id, &reason)
                    .unwrap_or(Value::Null))
            }
            "background" => {
                let round = request
                    .params
                    .get("round_num")
                    .and_then(Value::as_u64)
                    .and_then(|round| u32::try_from(round).ok())
                    .ok_or_else(|| "control_refused".to_owned())?;
                let tool_call_id = request
                    .params
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                Ok(self
                    .registry
                    .background_owned(
                        request.owner_id,
                        &request.task_id,
                        round,
                        tool_call_id,
                        request.deadline_unix_ms,
                    )
                    .unwrap_or(Value::Null))
            }
            "swarm_abort" => Ok(self
                .swarms
                .abort_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "swarm_agent_stop" => {
                let agent_id = request
                    .params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "control_refused".to_owned())?;
                Ok(self
                    .swarms
                    .stop_agent_owned(request.owner_id, &request.task_id, agent_id)
                    .unwrap_or(Value::Null))
            }
            "swarm_status" => Ok(self
                .swarms
                .status_owned(request.owner_id, &request.task_id)
                .unwrap_or(Value::Null)),
            "browser_poll" | "browser_status" => {
                use tofu_browser::bridge::BridgePort;
                let browser = self.browser.get().ok_or("browser_bridge_unavailable")?;
                let result = if request.method == "browser_poll" {
                    browser.poll(request.owner_id, &Value::Object(request.params.clone()))
                } else {
                    browser.status(request.owner_id)
                };
                result.map_err(|error| error.code().to_owned())
            }
            "browser_cookie_presence" => {
                use tofu_browser::bridge::{BridgePort, CookiePresenceRequest};
                let browser = self.browser.get().ok_or("browser_bridge_unavailable")?;
                let params = CookiePresenceRequest::from_wire(&request.params)
                    .ok_or("invalid_browser_poll")?;
                let presence = browser
                    .clone()
                    .cookie_presence(request.owner_id, params)
                    .map_err(|error| error.code().to_owned())?;
                Ok(presence.to_wire())
            }
            "client_tool_result" => Ok(
                if self.registry.resolve_client_tool(
                    request.owner_id,
                    &request.task_id,
                    &request.params,
                ) {
                    json!({"resolved": true})
                } else {
                    Value::Null
                },
            ),
            "stdin_response" => {
                let line = request.params.get("input").and_then(Value::as_str);
                Ok(
                    if self.registry.respond_to_command_stdin(
                        request.owner_id,
                        &request.task_id,
                        line,
                    ) {
                        json!({"resolved": true})
                    } else {
                        Value::Null
                    },
                )
            }
            "guidance_answer" => {
                let response = request
                    .params
                    .get("response")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if let Some(command) = request.params.get("liveCommand") {
                    let command: LiveGuidanceCommand =
                        serde_json::from_value(command.clone()).map_err(|_| "invalid_request")?;
                    return self
                        .human_gates
                        .answer_attended(request.owner_id, &request.task_id, response, &command)
                        .map(|answer| answer.unwrap_or(Value::Null))
                        .map_err(|error| error.code);
                }
                if let Some(res) = self
                    .human_gates
                    .answer_owned(request.owner_id, &request.task_id, response)
                    .map_err(|error| error.code)?
                {
                    return Ok(res);
                }
                Ok(self
                    .registry
                    .resolve_guidance_owned(request.owner_id, &request.task_id, response)
                    .unwrap_or(Value::Null))
            }
            "background_activity" => Ok(json!({
                "swarms": self.swarms.list_active_owned(request.owner_id),
                "backgroundCommands": self.registry.list_background_commands_owned(request.owner_id),
            })),
            "storage_rpc_metrics" => Ok(json!({
                "histograms": self.storage_metrics.snapshot(),
            })),
            "mcp_catalog_snapshot"
            | "mcp_connect_configured"
            | "mcp_disconnect_configured"
            | "mcp_replace_tool_filter"
            | "mcp_remove_configured" => {
                let storage = self.storage_client.get().ok_or("control_unavailable")?;
                let tenant = request.params.get("tenantId").and_then(Value::as_u64);
                if closing
                    || request.owner_id != storage.owner_id()
                    || tenant != storage.tenant_id()
                {
                    return Err("control_unavailable".to_owned());
                }
                let max_budget =
                    Duration::from_millis(ACKNOWLEDGEMENT_MS) + reply_work_budget(&request.method);
                let budget =
                    Duration::from_millis(request.deadline_unix_ms.saturating_sub(now_unix_ms()))
                        .min(max_budget);
                if budget.is_zero() {
                    return Err("control_unavailable".to_owned());
                }
                let mcp = self.mcp_catalog.get().ok_or("control_unavailable")?;
                let name = request.params.get("server").and_then(Value::as_str);
                let result = match request.method.as_str() {
                    "mcp_connect_configured" => {
                        mcp.connect_configured(request.owner_id, name, budget)
                    }
                    "mcp_disconnect_configured" => {
                        mcp.disconnect_configured(request.owner_id, name, budget)
                    }
                    "mcp_remove_configured" => mcp.remove_saved_server(
                        request.owner_id,
                        name.ok_or("invalid_request")?,
                        budget,
                    ),
                    "mcp_replace_tool_filter" => {
                        let name = name.ok_or("invalid_request")?;
                        let tools: Vec<String> =
                            serde_json::from_value(request.params["disabled_tools"].clone())
                                .map_err(|_| "invalid_request")?;
                        mcp.replace_tool_filter(request.owner_id, name, &tools, budget)
                    }
                    _ => match request.params.get("view").and_then(Value::as_str) {
                        Some("settings") => mcp.settings_snapshot(request.owner_id, budget),
                        view => mcp.live_catalog_snapshot(
                            request.owner_id,
                            budget,
                            view == Some("management"),
                        ),
                    },
                };
                result.map_err(|_| "control_unavailable".to_owned())
            }
            "mcp_reconcile" => {
                if draining {
                    return Ok(json!({"scheduled": false}));
                }
                let server = request
                    .params
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let action = request
                    .params
                    .get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                #[cfg(test)]
                self.mcp_reconcile_log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((request.owner_id, server.clone(), action.clone()));
                let hook = self
                    .mcp_reconcile_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = hook {
                    let owner = request.owner_id;
                    thread::spawn(move || cb(owner, server, action));
                }
                Ok(json!({
                    "scheduled": true,
                }))
            }
            "device_policy_reconcile" => {
                self.device_policy_cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&request.owner_id);
                self.device_policy_invalidations
                    .fetch_add(1, Ordering::SeqCst);
                Ok(json!({
                    "applied": true,
                }))
            }
            "catalog_overlay_reload" => {
                let Some(root) = self.data_root.get() else {
                    return Ok(json!({
                        "reloaded": false,
                        "catalog_version": Value::Null,
                    }));
                };
                let config_dir = if root.join("config").is_dir() {
                    root.join("config")
                } else {
                    root.clone()
                };
                let (reloaded, version) =
                    reload_persisted_catalog_overlay_from_config_dir(&config_dir);
                Ok(json!({
                    "reloaded": reloaded,
                    "catalog_version": version,
                }))
            }
            "supply_health_ingest" => {
                let Some(cb) = self.circuit_breaker.get() else {
                    return Ok(json!({ "applied": 0, "bound": false }));
                };
                let tenant = request
                    .params
                    .get("tenantId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let raw_obs = request
                    .params
                    .get("observation")
                    .cloned()
                    .ok_or("control_refused")?;
                let obs: tofu_model_routing::resilience::SupplyObservation =
                    serde_json::from_value(raw_obs).map_err(|_| "control_refused")?;
                let applied = cb.ingest_observation(tenant, request.owner_id, obs);
                Ok(json!({ "applied": applied, "bound": true }))
            }
            "supply_health_snapshot" => {
                let Some(cb) = self.circuit_breaker.get() else {
                    return Ok(json!({ "records": [], "bound": false }));
                };
                let tenant = request
                    .params
                    .get("tenantId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let rev = request
                    .params
                    .get("routingRevision")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let records =
                    cb.authority()
                        .export_snapshot(tenant, request.owner_id, rev, cb.now_ms());
                Ok(json!({ "records": records, "bound": true }))
            }
            "channel_github_account_probe" => {
                let probe = self
                    .github_account_probe
                    .get()
                    .ok_or("control_unavailable")?;
                probe(request.owner_id, Value::Object(request.params.clone()))
            }
            "channel_outbox_wake" => {
                let woken = self.wake_channel_outbox_for_owner(request.owner_id);
                Ok(json!({"woken": woken}))
            }
            "channel_outbox_state" => {
                let mut channels: Vec<String> = {
                    let map = self
                        .owner_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    map.get(&request.owner_id)
                        .map(|list| list.iter().map(|e| e.channel.clone()).collect())
                        .unwrap_or_default()
                };
                channels.extend(
                    self.hosted_channels
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .cloned(),
                );
                channels.sort();
                channels.dedup();
                Ok(json!({"channels": channels}))
            }
            "retained_source_fingerprint" => match &self.source_fingerprint {
                Some(pin) => Ok(json!({
                    "sourceSha256": pin.source_sha256,
                    "sourceFiles": pin.source_files,
                })),
                None => Err("control_unavailable".into()),
            },
            "manual_detect" => {
                let conv_id = request.params["conversation_id"].as_str().unwrap_or("");
                let turn_id = request.params["turn_id"].as_str().unwrap_or("");
                let attempt_id = request.params["attempt_id"].as_str().unwrap_or("");
                let schedule_id = request.params["schedule_id"].as_str().unwrap_or("");
                let hook = self
                    .manual_detect_hook
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = hook {
                    let (success, result) = cb(
                        request.owner_id,
                        &request.task_id,
                        conv_id,
                        turn_id,
                        attempt_id,
                        schedule_id,
                    );
                    let bounded = py_prefix(&result, MANUAL_DETECT_RESULT_MAX);
                    return Ok(json!({
                        "success": success,
                        "result": bounded,
                    }));
                }
                if let Some(client) = self.storage_client.get() {
                    if client.owner_id() != request.owner_id {
                        return Ok(json!({
                            "success": Value::Null,
                            "result": "manual_detect refused: owner mismatch",
                        }));
                    }
                    match read_attempt(client, request.owner_id, attempt_id, false) {
                        Ok(att)
                            if att.get("conversationId").and_then(Value::as_str)
                                == Some(conv_id)
                                && att.get("turnId").and_then(Value::as_str) == Some(turn_id) =>
                        {
                            return Ok(json!({
                                "success": Value::Null,
                                "result": format!(
                                    "manual_detect validated attempt {attempt_id} for schedule {schedule_id}; scheduler runner not attached"
                                ),
                            }));
                        }
                        _ => {
                            return Ok(json!({
                                "success": Value::Null,
                                "result": "manual_detect refused: attempt identity does not match",
                            }));
                        }
                    }
                }
                Ok(json!({
                    "success": Value::Null,
                    "result": "manual_detect requires primary scheduler binding",
                }))
            }
            "paper_build" => {
                if closing {
                    return Err("control_unavailable".into());
                }
                self.handle_paper_build(request, &CancelToken::new())
            }
            _ => Err("control_refused".into()),
        }
    }

    fn handle_paper_build(
        &self,
        request: &ControlRequest,
        cancel: &CancelToken,
    ) -> Result<Value, String> {
        let storage = self.storage_client.get().ok_or("control_unavailable")?;
        if storage.owner_id() != request.owner_id {
            return Err("control_refused".into());
        }
        let mcp = self.mcp_catalog.get().ok_or("control_unavailable")?;
        let get = |field: &str| request.params[field].as_str().ok_or("control_refused");
        let viewer = get("viewer_task_id")?;
        crate::engine::tools::paper_build::run_for_owner(
            mcp,
            storage,
            request.owner_id,
            get("conversation_id")?,
            viewer,
            get("project_id")?,
            get("mcp_server")?,
            get("main_file")?,
            cancel,
            Some(viewer),
        )
        .map_err(|error| {
            if error.code() == Some(tofu_contracts::paper_build_viewer::CANCELLED_CODE) {
                tofu_contracts::paper_build_viewer::CANCELLED_CODE.to_owned()
            } else {
                format!("paper_build: {error}")
            }
        })
    }
}

fn valid_control_tenant(tenant: Option<&Value>) -> bool {
    tenant.is_some_and(|tenant| tenant.is_null() || tenant.as_u64().is_some_and(|id| id > 0))
}

fn is_valid_params(method: &str, task_id: &str, params: &Map<String, Value>) -> bool {
    match method {
        "manual_detect" => {
            task_id.chars().count() <= MANUAL_DETECT_TASK_ID_MAX
                && params.len() == MANUAL_DETECT_FIELDS.len()
                && MANUAL_DETECT_FIELDS.iter().all(|key| {
                    params.get(*key).and_then(Value::as_str).is_some_and(|v| {
                        !v.is_empty() && v.chars().count() <= MANUAL_DETECT_PARAM_ID_MAX
                    })
                })
        }
        "background" => {
            params.len() == 2
                && params
                    .get("round_num")
                    .and_then(Value::as_u64)
                    .is_some_and(|r| r >= 1)
                && params
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        }
        "swarm_status" | "swarm_abort" => {
            params.is_empty() || (params.len() == 1 && valid_control_tenant(params.get("tenantId")))
        }
        "swarm_agent_stop" => {
            (params.len() == 1 || params.len() == 2 && valid_control_tenant(params.get("tenantId")))
                && params
                    .get("agent_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty())
        }
        "browser_status" => params.is_empty(),
        "browser_cookie_presence" => {
            tofu_browser::bridge::CookiePresenceRequest::from_wire(params).is_some()
        }
        "browser_poll" => true,
        "client_tool_result" => client_tool_handoff::valid_callback(task_id, params),
        "stdin_response" => {
            task_id.chars().count() <= 256
                && params.len() == 1
                && params.get("input").is_some_and(|input| {
                    input.is_null()
                        || input.as_str().is_some_and(|text| {
                            text.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                        })
                })
        }
        "guidance_answer" => {
            (params.len() == 1
                || (params.len() == 2
                    && params.get("liveCommand").is_some_and(|value| {
                        serde_json::from_value::<LiveGuidanceCommand>(value.clone())
                            .is_ok_and(|command| command.is_valid())
                    })))
                && params
                    .get("response")
                    .and_then(Value::as_str)
                    .is_some_and(|r| {
                        !r.trim().is_empty() && r.chars().count() <= MAX_HUMAN_GATE_RESPONSE_LENGTH
                    })
        }
        "mcp_catalog_snapshot"
        | "mcp_connect_configured"
        | "mcp_disconnect_configured"
        | "mcp_replace_tool_filter"
        | "mcp_remove_configured" => {
            let tenant_valid = params
                .get("tenantId")
                .is_some_and(|tenant| tenant.is_null() || tenant.as_u64().is_some_and(|id| id > 0));
            tenant_valid
                && if method == "mcp_catalog_snapshot" {
                    params.len() == 1
                        || (params.len() == 2
                            && matches!(
                                params.get("view").and_then(Value::as_str),
                                Some("management" | "settings")
                            ))
                } else if method == "mcp_replace_tool_filter" {
                    params.len() == 3
                        && params
                            .get("server")
                            .and_then(Value::as_str)
                            .is_some_and(|name| !name.trim().is_empty())
                        && params
                            .get("disabled_tools")
                            .and_then(Value::as_array)
                            .is_some_and(|tools| {
                                tools.iter().all(|tool| {
                                    tool.as_str().is_some_and(|name| !name.trim().is_empty())
                                })
                            })
                } else {
                    (method != "mcp_remove_configured" && params.len() == 1)
                        || (params.len() == 2
                            && params
                                .get("server")
                                .and_then(Value::as_str)
                                .is_some_and(|name| !name.is_empty() && name.trim() == name))
                }
        }
        "mcp_reconcile" => {
            params.len() == 2
                && params
                    .get("server")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && params
                    .get("action")
                    .and_then(Value::as_str)
                    .is_some_and(|a| matches!(a, "connect" | "disconnect" | "tools"))
        }
        "channel_github_account_probe" => {
            params.len() == 2
                && params.get("plan").is_some_and(Value::is_object)
                && params
                    .get("token")
                    .and_then(Value::as_str)
                    .is_some_and(|token| {
                        !token.is_empty()
                            && token.chars().count() <= 255
                            && !token.contains(char::is_whitespace)
                    })
        }
        "list_active_tasks" => {
            params.is_empty()
                || (params.len() == 1
                    && params.get("includeSettled").is_some_and(Value::is_boolean))
        }
        "health" => {
            params.is_empty()
                || (params.len() == 1
                    && params.get("requesterPid").is_some_and(|pid| {
                        pid.as_u64()
                            .and_then(|pid| u32::try_from(pid).ok())
                            .is_some_and(|pid| pid > 1)
                    }))
        }
        "abort" | "shutdown" => {
            params.is_empty()
                || (params.len() == 1
                    && params
                        .get("reason")
                        .and_then(Value::as_str)
                        .is_some_and(|r| !r.is_empty() && r.chars().count() <= 128))
        }
        "abort_conversation_background_commands" => {
            params
                .keys()
                .all(|key| matches!(key.as_str(), "conversationId" | "reason"))
                && params
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                && params.get("reason").is_none_or(|v| {
                    v.as_str()
                        .is_some_and(|r| !r.is_empty() && r.chars().count() <= 128)
                })
        }
        "wake" => {
            params.is_empty()
                || (params.len() == 1
                    && params
                        .get("attemptId")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.is_empty() && id.chars().count() <= 128))
        }
        "scheduled_compaction_hint" => {
            params.len() == 3
                && params
                    .get("tenantId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.len() <= 128)
                && params
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                && params
                    .get("requestId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id.len() <= 128)
        }
        "steer" => {
            params
                .keys()
                .all(|key| matches!(key.as_str(), "text" | "commandId" | "author" | "images"))
                && params.get("text").and_then(Value::as_str).is_some_and(|t| {
                    !t.trim().is_empty() && t.chars().count() <= MAX_STEER_TEXT_CHARS
                })
                && params.get("commandId").is_none_or(|v| {
                    v.as_str()
                        .is_some_and(|id| !id.is_empty() && id.chars().count() <= 256)
                })
                && params
                    .get("author")
                    .is_none_or(|v| v.is_null() || v.is_object())
                && params
                    .get("images")
                    .is_none_or(|v| v.is_null() || v.is_array())
        }
        "paper_build" => {
            params.len() == 5
                && params
                    .get("viewer_task_id")
                    .and_then(Value::as_str)
                    .is_some_and(tofu_contracts::paper_build_viewer::valid_task_id)
                && params
                    .get("project_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| {
                        id.len() == 24 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
                && params
                    .get("mcp_server")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.trim().is_empty() && name.chars().count() <= 160)
                && params
                    .get("main_file")
                    .and_then(Value::as_str)
                    .is_some_and(|main| !main.trim().is_empty() && main.chars().count() <= 512)
                && params
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| !id.is_empty() && id.chars().count() <= 160)
        }
        "supply_health_ingest" => {
            params
                .keys()
                .all(|key| matches!(key.as_str(), "tenantId" | "observation"))
                && params
                    .get("tenantId")
                    .is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= 128))
                && params.get("observation").is_some_and(Value::is_object)
        }
        "supply_health_snapshot" => {
            params
                .keys()
                .all(|key| matches!(key.as_str(), "tenantId" | "routingRevision"))
                && params
                    .get("tenantId")
                    .is_none_or(|v| v.as_str().is_some_and(|s| s.len() <= 128))
                && params
                    .get("routingRevision")
                    .is_none_or(|v| v.as_u64().is_some())
        }
        _ => params.is_empty(),
    }
}

/// Strictly validate a parsed JSON frame against `contracts/command_control_v1.json`
/// plus the resident `tofu-engine serve` control extensions (`health`, `active_turns`,
/// `steer`, `abort`).
pub fn validate_request(
    raw: &Value,
    expected_service_id: &str,
    expected_token: &str,
) -> Result<ControlRequest, &'static str> {
    let obj = raw.as_object().ok_or("control_refused")?;
    if obj.len() != REQUEST_FIELDS.len()
        || !REQUEST_FIELDS.iter().all(|field| obj.contains_key(*field))
    {
        return Err("control_refused");
    }
    if obj.get("format").and_then(Value::as_str) != Some(FORMAT) {
        return Err("control_refused");
    }
    let service_id = obj
        .get("serviceId")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    let token = obj
        .get("token")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    if service_id != expected_service_id
        || !constant_time_eq(token.as_bytes(), expected_token.as_bytes())
    {
        return Err("control_refused");
    }
    let request_id = obj
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or("control_refused")?;
    let owner_id = obj
        .get("ownerId")
        .and_then(Value::as_u64)
        .filter(|&id| id > 0)
        .ok_or("control_refused")?;
    let method = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| {
            METHODS.contains(m)
                || RESIDENT_OWNER_METHODS.contains(m)
                || RESIDENT_TASK_METHODS.contains(m)
        })
        .ok_or("control_refused")?;
    let task_id = obj
        .get("taskId")
        .and_then(Value::as_str)
        .ok_or("control_refused")?;
    let is_owner_method =
        OWNER_METHODS.contains(&method) || RESIDENT_OWNER_METHODS.contains(&method);
    if task_id.is_empty() != is_owner_method {
        return Err("control_refused");
    }
    let deadline_unix_ms = obj
        .get("deadlineUnixMs")
        .and_then(Value::as_u64)
        .ok_or("control_refused")?;
    let params = obj
        .get("params")
        .and_then(Value::as_object)
        .ok_or("control_refused")?;
    if !is_valid_params(method, task_id, params) {
        return Err("control_refused");
    }
    Ok(ControlRequest {
        request_id: request_id.to_owned(),
        owner_id,
        method: method.to_owned(),
        task_id: task_id.to_owned(),
        params: params.clone(),
        deadline_unix_ms,
    })
}

pub(super) fn encode_frame_serializable<T: Serialize>(value: &T) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&[0u8; 4]);
    serde_json::to_writer(&mut out, value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let payload_len = out.len() - 4;
    let len = u32::try_from(payload_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "control frame exceeds u32"))?;
    out[..4].copy_from_slice(&len.to_be_bytes());
    Ok(out)
}

pub(super) fn encode_frame(value: &Value) -> io::Result<Vec<u8>> {
    encode_frame_serializable(value)
}

pub(super) fn read_frame(stream: &mut TcpStream) -> io::Result<Value> {
    let mut header = [0u8; 4];
    stream.read_exact(&mut header)?;
    let len = u32::from_be_bytes(header) as usize;
    if len == 0 || len > MAX_CONTROL_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid control frame length {len}"),
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

struct WorkerPoolState {
    pending: VecDeque<TcpStream>,
    idle_workers: usize,
    closing: bool,
}

struct ServerShared {
    service_id: String,
    token: String,
    closing: AtomicBool,
    closing_cancel: CancelToken,
    active_connections: AtomicUsize,
    pool: Mutex<WorkerPoolState>,
    pool_wake: Condvar,
    registry: Option<Arc<ActiveTurnRegistry>>,
    started_at_ms: u64,
}

/// Loopback-only `command_control_v1` control server.
/// Keeps the strict one-connection-per-request wire contract (`contracts/command_control_v1.json`)
/// with an uncapped demand-driven worker executor (no pool cap, no queue wait)
/// that reuses idle worker threads across sequential connections and joins every
/// worker cleanly before `close()` returns.
pub struct CommandControlServer {
    pub(super) endpoint: ControlEndpoint,
    shared: Arc<ServerShared>,
    acceptor: Option<JoinHandle<Vec<JoinHandle<()>>>>,
}

impl CommandControlServer {
    /// Start a loopback-only control server with a fresh 256-bit random bearer token.
    pub fn start(
        service_id: impl Into<String>,
        handler: Arc<dyn ControlHandler>,
        registry: Option<Arc<ActiveTurnRegistry>>,
    ) -> io::Result<Self> {
        let token = generate_bearer_token()?;
        Self::start_with_token(service_id, token, handler, registry)
    }

    /// Start a loopback-only control server with an explicit bearer token.
    pub fn start_with_token(
        service_id: impl Into<String>,
        token: impl Into<String>,
        handler: Arc<dyn ControlHandler>,
        registry: Option<Arc<ActiveTurnRegistry>>,
    ) -> io::Result<Self> {
        let service_id = service_id.into();
        let token = token.into();
        if service_id.is_empty() || token.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "service_id and bearer token must be non-empty",
            ));
        }
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let local_addr = listener.local_addr()?;
        debug_assert!(local_addr.ip().is_loopback());

        let endpoint = ControlEndpoint {
            format: FORMAT.to_owned(),
            service_id: service_id.clone(),
            token: token.clone(),
            host: "127.0.0.1".to_owned(),
            port: local_addr.port(),
        };
        let shared = Arc::new(ServerShared {
            service_id,
            token,
            closing: AtomicBool::new(false),
            closing_cancel: CancelToken::new(),
            active_connections: AtomicUsize::new(0),
            pool: Mutex::new(WorkerPoolState {
                pending: VecDeque::new(),
                idle_workers: 0,
                closing: false,
            }),
            pool_wake: Condvar::new(),
            registry,
            started_at_ms: now_unix_ms(),
        });

        let accept_shared = Arc::clone(&shared);
        let acceptor = thread::spawn(move || {
            let mut workers: Vec<JoinHandle<()>> = Vec::new();
            for incoming in listener.incoming() {
                if accept_shared.closing.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    if accept_shared.closing.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                };
                if accept_shared.closing.load(Ordering::SeqCst) {
                    // Best-effort teardown: server is closing, drop the late peer connection.
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                let need_spawn = {
                    let mut pool = accept_shared.pool.lock().unwrap_or_else(|e| e.into_inner());
                    if pool.closing {
                        let _ = stream.shutdown(Shutdown::Both);
                        break;
                    }
                    pool.pending.push_back(stream);
                    if pool.pending.len() <= pool.idle_workers {
                        accept_shared.pool_wake.notify_one();
                        false
                    } else {
                        true
                    }
                };
                if need_spawn {
                    let worker_shared = Arc::clone(&accept_shared);
                    let worker_handler = Arc::clone(&handler);
                    workers.push(thread::spawn(move || {
                        run_control_worker(worker_shared, worker_handler);
                    }));
                }
            }
            workers
        });

        Ok(Self {
            endpoint,
            shared,
            acceptor: Some(acceptor),
        })
    }

    pub fn endpoint(&self) -> &ControlEndpoint {
        &self.endpoint
    }

    pub fn active_connections(&self) -> usize {
        self.shared.active_connections.load(Ordering::SeqCst)
    }

    pub fn health(&self) -> ResidentHealth {
        ResidentHealth {
            state: if self.shared.closing.load(Ordering::SeqCst) {
                "closing"
            } else {
                "ready"
            },
            service_id: self.endpoint.service_id.clone(),
            host: self.endpoint.host.clone(),
            port: self.endpoint.port,
            active_turns: self
                .shared
                .registry
                .as_ref()
                .map_or(0, |reg| reg.active_count()),
            active_connections: self.active_connections(),
            started_at_ms: self.shared.started_at_ms,
        }
    }

    /// Withdraw admission, wake the accept loop, and join every entered control
    /// callback thread before returning.
    pub fn close(mut self) {
        self.shutdown_and_join();
    }

    fn shutdown_and_join(&mut self) {
        self.shared.closing.store(true, Ordering::SeqCst);
        self.shared.closing_cancel.cancel("control_server_closing");
        {
            let mut pool = self.shared.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.closing = true;
            self.shared.pool_wake.notify_all();
        }
        // Best-effort loopback wakeup connect to unblock `listener.incoming()`.
        let addr = SocketAddr::from(([127, 0, 0, 1], self.endpoint.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        let handles = if let Some(acceptor) = self.acceptor.take() {
            match acceptor.join() {
                Ok(workers) => workers,
                Err(_) => {
                    eprintln!("resident: control server acceptor thread panicked");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        // Wake idle workers again in case a worker was spawned right before acceptor exited.
        {
            let mut pool = self.shared.pool.lock().unwrap_or_else(|e| e.into_inner());
            pool.closing = true;
            self.shared.pool_wake.notify_all();
        }
        for handle in handles {
            if handle.join().is_err() {
                eprintln!("resident: control connection worker panicked during shutdown");
            }
        }
    }
}

fn run_control_worker(shared: Arc<ServerShared>, handler: Arc<dyn ControlHandler>) {
    loop {
        let stream = {
            let mut pool = shared.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(stream) = pool.pending.pop_front() {
                stream
            } else if pool.closing {
                return;
            } else {
                pool.idle_workers += 1;
                pool = shared
                    .pool_wake
                    .wait_while(pool, |state| state.pending.is_empty() && !state.closing)
                    .unwrap_or_else(|e| e.into_inner());
                pool.idle_workers -= 1;
                if let Some(stream) = pool.pending.pop_front() {
                    stream
                } else {
                    return;
                }
            }
        };
        shared.active_connections.fetch_add(1, Ordering::SeqCst);
        serve_connection(stream, &shared, handler.as_ref());
        shared.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Drop for CommandControlServer {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn run_paper_control(
    stream: &TcpStream,
    request: &ControlRequest,
    handler: &dyn ControlHandler,
    shutdown_cancel: &CancelToken,
) -> Result<Value, String> {
    let mut peer = stream.try_clone().map_err(|_| "control_unavailable")?;
    peer.set_read_timeout(Some(Duration::from_millis(ACKNOWLEDGEMENT_MS)))
        .map_err(|_| "control_unavailable")?;
    let cancel = CancelToken::new();
    let linked_cancel = cancel.clone();
    let _shutdown_link = shutdown_cancel.on_cancel(move || {
        linked_cancel.cancel("control_server_closing");
    });
    if shutdown_cancel.is_cancelled() {
        cancel.cancel("control_server_closing");
    }
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || {
                let mut byte = [0];
                loop {
                    if cancel.is_cancelled() || shutdown_cancel.is_cancelled() {
                        break;
                    }
                    match peer.read(&mut byte) {
                        Ok(0) => {
                            cancel.cancel("paper viewer released the request");
                            break;
                        }
                        Ok(_) => {
                            cancel.cancel("paper viewer released the request");
                            break;
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted
                                    | io::ErrorKind::WouldBlock
                                    | io::ErrorKind::TimedOut
                            ) =>
                        {
                            continue;
                        }
                        Err(_) => {
                            cancel.cancel("paper viewer released the request");
                            break;
                        }
                    }
                }
            })
            .map_err(|_| "control_unavailable")?;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            handler.handle_paper_build(request, &cancel)
        }));
        cancel.cancel("paper_build_finished");
        // Best-effort half-close to wake the scoped reader monitoring peer disconnect.
        let _ = stream.shutdown(Shutdown::Read);
        result.unwrap_or_else(|_| Err("control_failed".into()))
    })
}

fn serve_connection(mut stream: TcpStream, shared: &ServerShared, handler: &dyn ControlHandler) {
    let ack_timeout = Duration::from_millis(ACKNOWLEDGEMENT_MS);
    if let Err(err) = stream.set_read_timeout(Some(ack_timeout)) {
        eprintln!("resident: failed setting control connection read timeout: {err}");
    }
    if let Err(err) = stream.set_write_timeout(Some(ack_timeout)) {
        eprintln!("resident: failed setting control connection write timeout: {err}");
    }
    // Best-effort TCP_NODELAY latency hint for small loopback control frames.
    let _ = stream.set_nodelay(true);

    let mut request_id = String::new();
    let (result, error): (Value, Option<String>) = match read_frame(&mut stream) {
        Err(_) => (Value::Null, Some("control_refused".to_owned())),
        Ok(raw) => {
            if let Some(id) = raw.get("requestId").and_then(Value::as_str) {
                request_id = id.to_owned();
            }
            match validate_request(&raw, &shared.service_id, &shared.token) {
                Err(code) => (Value::Null, Some(code.to_owned())),
                Ok(req) => {
                    let closing = shared.closing.load(Ordering::SeqCst);
                    let allowed_while_closing = matches!(
                        req.method.as_str(),
                        "health"
                            | "active_turns"
                            | "list_active_tasks"
                            | "task_view"
                            | "task_abort"
                            | "abort"
                            | "interrupt"
                            | "swarm_status"
                            | "swarm_abort"
                            | "mcp_reconcile"
                    );
                    if (closing && !allowed_while_closing) || req.deadline_unix_ms <= now_unix_ms()
                    {
                        (Value::Null, Some("control_unavailable".to_owned()))
                    } else {
                        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if req.method == "paper_build" {
                                run_paper_control(&stream, &req, handler, &shared.closing_cancel)
                            } else {
                                handler.handle(&req, closing)
                            }
                        })) {
                            Ok(Ok(value)) => (value, None),
                            Ok(Err(code)) if code == "invalid_request" => {
                                (Value::Null, Some("control_refused".to_owned()))
                            }
                            Ok(Err(code))
                                if matches!(
                                    code.as_str(),
                                    "control_refused"
                                        | "control_unavailable"
                                        | "control_failed"
                                        | "invalid_browser_poll"
                                        | "browser_upgrade_required"
                                        | "browser_bridge_unavailable"
                                ) || (req.method == "paper_build"
                                    && code
                                        == tofu_contracts::paper_build_viewer::CANCELLED_CODE) =>
                            {
                                (Value::Null, Some(code))
                            }
                            Ok(Err(code))
                                if req.method == "guidance_answer"
                                    && matches!(
                                        code.as_str(),
                                        "database_not_found"
                                            | "database_invalid_payload"
                                            | "database_forbidden"
                                            | "database_conflict"
                                            | "turn_projection_stale"
                                    ) =>
                            {
                                (Value::Null, Some(code))
                            }
                            Ok(Err(_)) | Err(_) => (Value::Null, Some("control_failed".to_owned())),
                        }
                    }
                }
            }
        }
    };

    let response = WireControlResponse {
        format: FORMAT,
        request_id: &request_id,
        result: &result,
        error: error.as_deref(),
    };
    match encode_frame_serializable(&response) {
        Ok(encoded) => {
            if let Err(err) = stream.write_all(&encoded) {
                if !matches!(
                    err.kind(),
                    io::ErrorKind::BrokenPipe
                        | io::ErrorKind::ConnectionReset
                        | io::ErrorKind::ConnectionAborted
                ) {
                    eprintln!("resident: failed writing control response frame: {err}");
                }
            }
        }
        Err(err) => {
            eprintln!("resident: failed encoding control response frame: {err}");
        }
    }
    // Best-effort socket teardown after sending the control response.
    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
#[path = "control_server_tests.rs"]
mod unit_tests;
